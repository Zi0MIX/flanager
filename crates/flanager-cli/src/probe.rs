//! `flanager probe`: connect to one agent and print what it sends.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::Args;

use flanager_proto::client::{ConnectError, Target};
use flanager_proto::config::{ClientConfig, normalize_endpoint};
use flanager_proto::find::Finder;
use flanager_proto::tls::{TlsPaths, client_config};
use flanager_proto::{ClientMsg, HostSummary, ServerMsg, SubscriptionMode, fmt};

use crate::{EXIT_CONFIG, EXIT_RUNTIME, EXIT_TLS, Failure};

#[derive(Args, Debug)]
pub struct ProbeArgs {
    /// Host ID (must match the agent certificate SAN). The host is looked for
    /// on the network and at its flanager.toml endpoints.
    #[arg(long)]
    pub host: String,
    #[command(flatten)]
    pub access: Access,
    /// Stream full detail frames instead of summaries.
    #[arg(long)]
    pub detail: bool,
    /// Inspect waits and references for this PID once, then exit.
    #[arg(long, conflicts_with = "count")]
    pub inspect_pid: Option<u32>,
    /// Detail interval in milliseconds (250..5000).
    #[arg(long, default_value_t = 1000)]
    pub interval_ms: u32,
    /// Stop after this many frames.
    #[arg(long)]
    pub count: Option<u32>,
}

/// How to reach an agent and prove who is asking.
#[derive(Args, Debug)]
pub struct Access {
    /// Use only these addresses, in priority order, e.g. 192.0.2.15:9420.
    #[arg(long)]
    pub endpoint: Vec<String>,
    /// CA certificate (overrides flanager.toml [tls]).
    #[arg(long, requires_all = ["cert", "key"])]
    pub ca: Option<PathBuf>,
    /// Client certificate.
    #[arg(long, requires_all = ["ca", "key"])]
    pub cert: Option<PathBuf>,
    /// Client private key.
    #[arg(long, requires_all = ["ca", "cert"])]
    pub key: Option<PathBuf>,
}

/// `println!` for text that contains strings from the agent (host names,
/// process names, notes): control characters are replaced so that a
/// process on a monitored host cannot send escape sequences to the terminal.
macro_rules! say {
    ($($arg:tt)*) => {
        println!("{}", printable(&format!($($arg)*)))
    };
}

pub(crate) fn printable(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '\u{fffd}' } else { c })
        .collect()
}

impl Access {
    pub fn given(&self) -> bool {
        !self.endpoint.is_empty() || self.ca.is_some()
    }

    pub fn target(
        &self,
        config: Option<PathBuf>,
        host: &str,
        client: &str,
    ) -> Result<Target, Failure> {
        let cfg = match config {
            Some(p) => Some(ClientConfig::load(&p).map_err(|e| (EXIT_CONFIG, e.to_string()))?),
            None => match flanager_proto::config::default_path() {
                Some(p) if p.exists() => {
                    Some(ClientConfig::load(&p).map_err(|e| (EXIT_CONFIG, e.to_string()))?)
                }
                _ => None,
            },
        };
        let tls = match (&self.ca, &self.cert, &self.key) {
        (Some(ca), Some(cert), Some(key)) => TlsPaths {
            ca_cert: ca.clone(),
            cert: cert.clone(),
            key: key.clone(),
        },
        _ => cfg.as_ref().and_then(|c| c.tls.clone()).ok_or((
            EXIT_CONFIG,
            "no client certificates: pass --ca/--cert/--key or add a [tls] section to flanager.toml".to_string(),
        ))?,
    };
        let endpoints: Vec<String> = if !self.endpoint.is_empty() {
            self.endpoint
                .iter()
                .map(|e| normalize_endpoint(e))
                .collect()
        } else {
            cfg.as_ref()
                .and_then(|c| c.hosts.iter().find(|h| h.id == host))
                .map(|h| h.endpoints.clone())
                .unwrap_or_default()
        };
        flanager_proto::tls::validate_host_id(host).map_err(|e| (EXIT_CONFIG, e))?;
        let client_tls = client_config(&tls).map_err(|e| (EXIT_TLS, e.to_string()))?;
        let finder = if self.endpoint.is_empty() {
            let finder = Finder::new(&tls.ca_cert, Finder::default_memory());
            Some(Arc::new(finder.map_err(|e| (EXIT_TLS, e.to_string()))?))
        } else {
            None
        };
        Ok(Target {
            host_id: host.to_string(),
            endpoints,
            tls: client_tls,
            client_name: format!("{client}/{}", env!("CARGO_PKG_VERSION")),
            finder,
        })
    }
}

pub fn run(config: Option<PathBuf>, args: ProbeArgs) -> Result<(), Failure> {
    let target = args.access.target(config, &args.host, "flanager-probe")?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| (EXIT_RUNTIME, e.to_string()))?;
    rt.block_on(async move {
        let mut conn = target
            .connect()
            .await
            .map_err(|e| {
                let code = match &e {
                    ConnectError::Auth { .. }
                    | ConnectError::OtherHost { .. }
                    | ConnectError::Tls(_) => EXIT_TLS,
                    _ => EXIT_RUNTIME,
                };
                (code, e.to_string())
            })?;
        let i = &conn.host_info;
        say!(
            "connected to {} via {}: {} | {} | kernel {} | {} ({}C/{}T) | {} RAM | agent {} | actions {}",
            i.host_id,
            conn.endpoint,
            i.hostname,
            i.os_version,
            i.kernel_version,
            i.cpu_model,
            i.physical_cores,
            i.logical_cores,
            fmt::bytes(i.total_mem_bytes),
            i.agent_version,
            if conn.allow_actions { "enabled" } else { "disabled" },
        );
        if !i.gpu_names.is_empty() {
            say!("GPUs: {}", i.gpu_names.join(", "));
        }
        let net = |e: flanager_proto::codec::CodecError| (EXIT_RUNTIME, format!("connection lost: {e}"));
        conn.send(&ClientMsg::RequestHistory { max_samples: 1800 }).await.map_err(net)?;
        if args.inspect_pid.is_some() && !conn.host_info.supports_inspection() {
            return Err((
            EXIT_RUNTIME,
            "Inspection requires agent 0.1 or newer".into(),
        ));
        }
        let mut inspecting = false;
        let mode = if args.detail || args.inspect_pid.is_some() { SubscriptionMode::Detail } else { SubscriptionMode::Overview };
        let mut frames = 0u32;
        let mut ping = tokio::time::interval(Duration::from_secs(10));
        ping.tick().await;
        let mut ping_seq = 0u64;
        loop {
            let msg = tokio::select! {
                m = conn.recv() => m.map_err(net)?,
                _ = ping.tick() => {
                    ping_seq += 1;
                    conn.send(&ClientMsg::Ping(ping_seq)).await.map_err(net)?;
                    continue;
                }
            };
            match msg {
                ServerMsg::History { samples } => {
                    let span = match (samples.first(), samples.last()) {
                        (Some(a), Some(b)) => (b.timestamp_unix_ms.saturating_sub(a.timestamp_unix_ms)) / 1000,
                        _ => 0,
                    };
                    say!("history: {} samples covering {}", samples.len(), fmt::duration(span));
                    conn.send(&ClientMsg::SetSubscription { mode, interval_ms: args.interval_ms })
                        .await
                        .map_err(net)?;
                }
                ServerMsg::Summary(s) => {
                    say!("{}", summary_line(&s, conn.host_info.total_mem_bytes));
                    frames += 1;
                }
                ServerMsg::Detail(d) => {
                    if let Some(pid) = args.inspect_pid {
                        if !inspecting {
                            let p = d.processes.iter().find(|p| p.pid == pid)
                                .ok_or_else(|| (EXIT_RUNTIME, format!("PID {pid} is not in the live list")))?;
                            say!("Inspecting {} ({pid})", p.name);
                            conn.send(&ClientMsg::InspectProcess { pid, start_time_unix: p.start_time_unix }).await.map_err(net)?;
                            inspecting = true;
                        }
                        continue;
                    }
                    say!("{}", summary_line(&d.summary, conn.host_info.total_mem_bytes));
                    say!(
                        "  {} procs, {} containers, {} disks, {} mounts, {} nics, {} gpus, {} sensors",
                        d.processes.len(),
                        d.containers.len(),
                        d.disks.len(),
                        d.mounts.len(),
                        d.networks.len(),
                        d.gpus.len(),
                        d.sensors.len()
                    );
                    if let Some(stats) = &d.ryzen {
                        if let Some(id) = d.summary.ryzen_sample_id {
                            say!("  Ryzen sample: {id}");
                        }
                        say!("  Ryzen: {}", serde_json::to_string(stats).unwrap_or_default());
                        if let Some(extra) = &d.pawnio {
                            say!("  PawnIO: {}", serde_json::to_string(extra).unwrap_or_default());
                        }
                    }
                    if let Some(stats) = &d.linux_cpu {
                        say!("  Linux CPU: {}",serde_json::to_string(stats).unwrap_or_default());
                    }
                    for g in &d.gpus {
                        say!(
                            "  gpu {}: util {} vram {}/{} unattributed {} temp {} power {}",
                            g.name,
                            g.util_pct.map(fmt::pct).unwrap_or("-".into()),
                            g.vram_used_bytes.map(fmt::bytes).unwrap_or("-".into()),
                            g.vram_total_bytes.map(fmt::bytes).unwrap_or("-".into()),
                            g.unattributed_util_pct.map(fmt::pct).unwrap_or("-".into()),
                            g.temp_c.map(|t| format!("{t:.0}°C")).unwrap_or("-".into()),
                            g.power_watts.map(|w| format!("{w:.0} W")).unwrap_or("-".into()),
                        );
                        let x = g.extra;
                        if !x.is_empty() {
                            say!(
                                "    fan {} {} core {} mem {} limit {}",
                                x.fan_pct.map(fmt::pct).unwrap_or("-".into()),
                                x.fan_rpm.map(|v| format!("{v} rpm")).unwrap_or("-".into()),
                                x.core_mhz.map(|v| format!("{v:.0} MHz")).unwrap_or("-".into()),
                                x.mem_mhz.map(|v| format!("{v:.0} MHz")).unwrap_or("-".into()),
                                x.power_limit_watts.map(|w| format!("{w:.0} W")).unwrap_or("-".into()),
                            );
                        }
                        let e = x.engines;
                        if !e.is_empty() {
                            let engines: Vec<String> = [
                                ("3d", e.render),
                                ("compute", e.compute),
                                ("copy", e.copy),
                                ("decode", e.decode),
                                ("encode", e.encode),
                                ("video", e.video),
                                ("processing", e.processing),
                            ]
                            .into_iter()
                            .filter_map(|(name, pct)| Some(format!("{name} {}", fmt::pct(pct?))))
                            .collect();
                            say!("    engines: {}", engines.join(" "));
                        }
                    }
                    let mut procs = d.processes.clone();
                    procs.sort_by(|a, b| b.cpu_pct.total_cmp(&a.cpu_pct));
                    for p in procs.iter().take(5) {
                        say!(
                            "  {:>7} {:<20} {:<18} cpu {:>6} gpu {:>5} rss {}",
                            p.pid,
                            truncate(&p.name, 20),
                            truncate(&p.context.badge(), 18),
                            fmt::pct(p.cpu_pct),
                            p.gpu_pct.map(fmt::pct).unwrap_or("-".into()),
                            fmt::bytes(p.mem_rss_bytes)
                        );
                    }
                    for n in &d.notes {
                        say!("  note: {n}");
                    }
                    frames += 1;
                }
                ServerMsg::Error { code, message } => {
                    return Err((EXIT_RUNTIME, format!("agent error {code}: {message}")));
                }
                ServerMsg::ProcessInspection(result) if inspecting => {
                    let report = result.map_err(|e| (EXIT_RUNTIME, printable(&e)))?;
                    say!("{} relationships", report.related.len());
                    for r in report.related {
                        say!("  {} ({}) {}: {}", r.name, r.pid, if r.reference_only { "reference only" } else { "dependency" }, r.evidence);
                    }
                    for note in report.notes { say!("  note: {note}"); }
                    return Ok(());
                }
                ServerMsg::ProcessInspection(_) | ServerMsg::Pong(_) | ServerMsg::Welcome { .. } | ServerMsg::Update(_) | ServerMsg::ActionResult { .. } => {}
            }
            if args.count.is_some_and(|c| frames >= c) {
                return Ok(());
            }
        }
    })
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(n.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

fn summary_line(s: &HostSummary, total_mem: u64) -> String {
    format!(
        "cpu {:>5}  mem {}/{}  gpu {:>5}  vram {}  temp {:>5}  disk r {} w {}  net rx {} tx {}  load {}  procs {}  containers {}  up {}",
        fmt::pct(s.cpu_total_pct),
        fmt::bytes_short(s.mem_used_bytes),
        fmt::bytes_short(total_mem),
        s.gpu_load()
            .map(|l| fmt::pct(l.total_pct))
            .unwrap_or("-".into()),
        s.gpu_vram_used_bytes
            .zip(s.gpu_vram_total_bytes)
            .map(|(u, t)| format!("{}/{}", fmt::bytes_short(u), fmt::bytes_short(t)))
            .unwrap_or("-".into()),
        s.cpu_temp_c
            .map(|t| format!("{t:.0}°C"))
            .unwrap_or("-".into()),
        fmt::rate(s.disk_read_bps),
        fmt::rate(s.disk_write_bps),
        fmt::rate(s.net_rx_bps),
        fmt::rate(s.net_tx_bps),
        s.load_avg_1m
            .map(|l| format!("{l:.2}"))
            .unwrap_or("-".into()),
        s.process_count,
        s.container_running
            .map(|c| c.to_string())
            .unwrap_or("-".into()),
        fmt::duration(s.uptime_secs),
    )
}

#[cfg(test)]
mod printable_tests {
    #[test]
    fn strips_control_characters() {
        assert_eq!(
            super::printable("esc\x1b[31mred\nline\u{9b}x"),
            "esc\u{fffd}[31mred\u{fffd}line\u{fffd}x"
        );
    }
}
