//! Owns every host's data source and applies configuration reloads
//! without restarting anything that did not change.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use parking_lot::RwLock;
use tokio::sync::mpsc;

use flanager_proto::SubscriptionMode;
use flanager_proto::client::Target;
use flanager_proto::config::{ClientConfig, HostEntry};
use flanager_proto::find::Finder;

use crate::model::{ConnState, HostCommand, HostHandle, HostState};
use crate::net::RemoteTask;
use crate::repaint::Repainter;

const RELOAD_CHECK_EVERY: Duration = Duration::from_secs(2);

pub struct Fleet {
    pub hosts: Vec<HostHandle>,
    pub config: ClientConfig,
    /// Config problems to show in the UI (parse errors on reload, warnings).
    pub config_messages: Vec<String>,
    rt: tokio::runtime::Runtime,
    repaint: Repainter,
    subscribed: Option<String>,
    tls_mtimes: Option<[Option<SystemTime>; 3]>,
    local_id: String,
    local_hostname: String,
    watch_path: Option<PathBuf>,
    watch_mtime: Option<SystemTime>,
    last_check: Instant,
}

/// What the `[tls]` files provide: credentials, and the means to find hosts.
#[derive(Clone)]
struct ClientTls {
    config: Arc<flanager_proto::tokio_rustls::rustls::ClientConfig>,
    finder: Arc<Finder>,
}

fn tls_for(cfg: &ClientConfig) -> Result<ClientTls, String> {
    let paths = cfg
        .tls
        .as_ref()
        .ok_or("no [tls] section in flanager.toml")?;
    let load = || {
        Ok(ClientTls {
            config: flanager_proto::tls::client_config(paths)?,
            finder: Arc::new(Finder::new(&paths.ca_cert, Finder::default_memory())?),
        })
    };
    load().map_err(|e: flanager_proto::tls::TlsError| e.to_string())
}

fn mtime(p: &PathBuf) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

impl Fleet {
    pub fn new(
        config: ClientConfig,
        watch_path: Option<PathBuf>,
        repaint: Repainter,
    ) -> std::io::Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("flanager-net")
            .enable_all()
            .build()?;
        let (local_id, local_hostname) = crate::local::local_host_id();
        let watch_mtime = watch_path.as_ref().and_then(mtime);
        let mut fleet = Self {
            hosts: Vec::new(),
            config_messages: config.warnings.clone(),
            config: ClientConfig::default(),
            rt,
            repaint,
            subscribed: None,
            tls_mtimes: None,
            local_id,
            local_hostname,
            watch_path,
            watch_mtime,
            last_check: Instant::now(),
        };
        fleet.apply(config);
        Ok(fleet)
    }

    /// Whether a configured host is this machine (it is then shown in-process).
    fn is_this_machine(&self, h: &HostEntry) -> bool {
        h.id == self.local_id
    }

    fn local_entry(&self, cfg: &ClientConfig) -> HostEntry {
        let configured = cfg.hosts.iter().find(|h| self.is_this_machine(h));
        HostEntry {
            id: configured
                .map(|h| h.id.clone())
                .unwrap_or_else(|| self.local_id.clone()),
            display: cfg
                .ui
                .local_display_name
                .clone()
                .or_else(|| configured.map(|h| h.display.clone()))
                .unwrap_or_else(|| self.local_hostname.clone()),
            tags: configured.map(|h| h.tags.clone()).unwrap_or_default(),
            endpoints: vec![],
            linked_guests: configured
                .map(|h| h.linked_guests.clone())
                .unwrap_or_default(),
        }
    }

    /// Desired host entries in display order: local first, then config order.
    fn desired(&self, cfg: &ClientConfig) -> Vec<(HostEntry, bool)> {
        let mut out = Vec::new();
        if cfg.ui.show_local_host {
            out.push((self.local_entry(cfg), true));
        }
        for h in &cfg.hosts {
            if cfg.ui.show_local_host && self.is_this_machine(h) {
                continue;
            }
            out.push((h.clone(), false));
        }
        infer_guests(&mut out);
        out
    }

    /// Detail for the selected host, Overview for every other (and for all
    /// hosts while the fleet table is shown).
    pub fn sync_subscription(&mut self, want: Option<&str>) {
        if want == self.subscribed.as_deref() {
            return;
        }
        let interval = self.config.ui.refresh_detail_ms;
        if let Some(old) = &self.subscribed
            && let Some(i) = self.find(old)
        {
            self.hosts[i].send(HostCommand::Subscribe {
                mode: SubscriptionMode::Overview,
                interval_ms: interval,
            });
        }
        if let Some(new) = want
            && let Some(i) = self.find(new)
        {
            self.hosts[i].send(HostCommand::Subscribe {
                mode: SubscriptionMode::Detail,
                interval_ms: interval,
            });
        }
        self.subscribed = want.map(str::to_owned);
    }

    /// Bring running hosts in line with `cfg`.
    pub fn apply(&mut self, cfg: ClientConfig) {
        let history_secs = cfg.ui.history_window_secs as usize;
        // Check the three credential files only on configuration reload,
        // including rotations where the paths themselves did not change.
        let mtimes = cfg
            .tls
            .as_ref()
            .map(|t| [mtime(&t.ca_cert), mtime(&t.cert), mtime(&t.key)]);
        let tls_changed = self.tls_mtimes != mtimes
            || cfg.tls.as_ref().map(|t| (&t.ca_cert, &t.cert, &t.key))
                != self
                    .config
                    .tls
                    .as_ref()
                    .map(|t| (&t.ca_cert, &t.cert, &t.key));
        self.tls_mtimes = mtimes;
        let tls = tls_for(&cfg);
        let desired = self.desired(&cfg);

        let mut old: Vec<HostHandle> = std::mem::take(&mut self.hosts);
        let mut next = Vec::with_capacity(desired.len());
        for (entry, is_local) in desired {
            let pos = old.iter().position(|h| {
                let s = h.state.read();
                s.entry.id == entry.id && s.is_local == is_local
            });
            if let Some(pos) = pos {
                let handle = old.remove(pos);
                let restart = {
                    let s = handle.state.read();
                    !is_local
                        && (s.entry.endpoints != entry.endpoints
                            || tls_changed
                            || s.tls_blocked != tls.is_err()
                            || (tls.is_ok() && matches!(s.conn, ConnState::AuthFailed { .. })))
                };
                if restart {
                    handle.send(HostCommand::Shutdown);
                    next.push(self.spawn(entry, is_local, history_secs, &tls));
                } else {
                    {
                        let mut s = handle.state.write();
                        s.entry = entry;
                        s.resize_history(history_secs);
                    }
                    next.push(handle);
                }
            } else {
                next.push(self.spawn(entry, is_local, history_secs, &tls));
            }
        }
        for gone in old {
            gone.send(HostCommand::Shutdown);
        }
        self.hosts = next;
        self.config = cfg;
        // A replaced task starts in Overview. Reapply the selected host's
        // subscription, including any change to the requested interval.
        let selected = self.subscribed.take();
        self.sync_subscription(selected.as_deref().filter(|id| self.find(id).is_some()));
        self.repaint.request();
    }

    fn spawn(
        &self,
        entry: HostEntry,
        is_local: bool,
        history_secs: usize,
        tls: &Result<ClientTls, String>,
    ) -> HostHandle {
        let id = entry.id.clone();
        let endpoints = entry.endpoints.clone();
        let state = Arc::new(RwLock::new(HostState::new(entry, is_local, history_secs)));
        let (tx, rx) = mpsc::unbounded_channel();
        let local_thread = if is_local {
            Some(crate::local::spawn(state.clone(), rx, self.repaint.clone()))
        } else if let Ok(tls) = tls {
            let task = RemoteTask {
                state: state.clone(),
                target: Target {
                    host_id: id.clone(),
                    endpoints,
                    tls: tls.config.clone(),
                    client_name: format!(
                        "flanager/{} on {}",
                        env!("CARGO_PKG_VERSION"),
                        self.local_hostname
                    ),
                    finder: Some(tls.finder.clone()),
                },
                repaint: self.repaint.clone(),
            };
            self.rt.spawn(task.run(rx));
            None
        } else {
            let message = tls.as_ref().err().cloned().unwrap_or_default();
            let mut s = state.write();
            s.tls_blocked = true;
            s.conn = ConnState::AuthFailed {
                message: message.clone(),
            };
            s.last_error = Some(message);
            None
        };
        HostHandle {
            id,
            state,
            tx,
            local_thread,
        }
    }

    /// Cheap mtime poll; reloads the host list when flanager.toml changes.
    /// Returns true when a reload happened.
    pub fn poll_reload(&mut self) -> bool {
        if self.last_check.elapsed() < RELOAD_CHECK_EVERY {
            return false;
        }
        self.last_check = Instant::now();
        let Some(path) = self.watch_path.clone() else {
            return false;
        };
        let m = mtime(&path);
        if m == self.watch_mtime {
            return false;
        }
        self.watch_mtime = m;
        if m.is_none() {
            return false; // deleted / mid-save: keep the current hosts
        }
        match ClientConfig::load(&path) {
            Ok(cfg) => {
                tracing::info!("reloaded {}", path.display());
                self.config_messages = cfg.warnings.clone();
                self.apply(cfg);
                true
            }
            Err(e) => {
                self.config_messages = vec![format!("not reloaded: {e}")];
                self.repaint.request();
                false
            }
        }
    }

    pub fn runtime(&self) -> tokio::runtime::Handle {
        self.rt.handle().clone()
    }

    /// For a separate connection to one agent, next to the monitoring one.
    pub fn agent_target(&self, id: &str) -> Result<Target, String> {
        let i = self.find(id).ok_or("The host is no longer configured")?;
        let endpoints = self.hosts[i].state.read().entry.endpoints.clone();
        let tls = tls_for(&self.config)?;
        Ok(Target {
            host_id: id.to_owned(),
            endpoints,
            tls: tls.config,
            finder: Some(tls.finder),
            client_name: format!(
                "flanager-update/{} on {}",
                env!("CARGO_PKG_VERSION"),
                self.local_hostname
            ),
        })
    }

    pub fn find(&self, id: &str) -> Option<usize> {
        self.hosts.iter().position(|h| h.id == id)
    }

    pub fn shutdown(&mut self) {
        for h in &self.hosts {
            h.send(HostCommand::Shutdown);
        }
    }
}

pub fn guest_kind(tags: &[String], id: &str) -> Option<&'static str> {
    if tags.iter().any(|t| t == "wsl") || id == "wsl" || id.ends_with("-wsl") {
        Some("WSL")
    } else if tags
        .iter()
        .any(|t| matches!(t.as_str(), "docker" | "container"))
    {
        Some("Docker")
    } else if tags.iter().any(|t| matches!(t.as_str(), "vm" | "kvm")) {
        Some("VM")
    } else {
        None
    }
}

/// A guest explicitly linked in the inventory takes precedence over a
/// forwarded endpoint. Don't infer parentage from an untagged machine or
/// a shared public IP. Loopback refers to the UI machine.
fn infer_guests(entries: &mut [(HostEntry, bool)]) {
    let Some(local) = entries.iter().position(|(_, local)| *local) else {
        return;
    };
    for i in 0..entries.len() {
        let (guest, is_local) = &entries[i];
        if *is_local
            || guest_kind(&guest.tags, &guest.id).is_none()
            || entries
                .iter()
                .any(|(h, _)| h.linked_guests.contains(&guest.id))
        {
            continue;
        }
        let loopback = guest.endpoints.first().is_some_and(|ep| {
            ep.parse::<std::net::SocketAddr>()
                .is_ok_and(|s| s.ip().is_loopback())
                || ep
                    .split_once(':')
                    .is_some_and(|(h, _)| h.eq_ignore_ascii_case("localhost"))
        });
        if loopback {
            let id = guest.id.clone();
            entries[local].0.linked_guests.push(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reload_recovers_credentials_at_unchanged_paths() {
        use flanager_proto::{keygen, tls::TlsPaths};
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_owned();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut cfg = ClientConfig::default();
        cfg.ui.show_local_host = false;
        cfg.tls = Some(TlsPaths {
            ca_cert: dir.join("ca.crt"),
            cert: dir.join("client.crt"),
            key: dir.join("client.key"),
        });
        cfg.hosts.push(HostEntry {
            id: "srv".into(),
            display: "Server".into(),
            tags: vec![],
            endpoints: vec![listener.local_addr().unwrap().to_string()],
            linked_guests: vec![],
        });
        let mut fleet = Fleet::new(cfg.clone(), None, Repainter::new(Default::default())).unwrap();
        assert!(fleet.hosts[0].state.read().tls_blocked);
        keygen::init_ca(&dir, false).unwrap();
        keygen::issue_node(&dir, "desk", &dir, "client", keygen::Role::Client, false).unwrap();
        fleet.apply(cfg);
        assert!(!fleet.hosts[0].state.read().tls_blocked);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match listener.accept() {
                Ok(_) => break,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(e) => panic!("no connection after TLS repair: {e}"),
            }
        }
        fleet.shutdown();
    }

    #[test]
    fn reload_keeps_distinct_remote_and_reapplies_detail() {
        let mut cfg = ClientConfig::default();
        cfg.ui.show_local_host = false;
        let mut fleet = Fleet::new(cfg.clone(), None, Repainter::new(Default::default())).unwrap();
        fleet.local_id = "desk".into();
        fleet.local_hostname = "Desk".into();
        cfg.hosts.push(HostEntry {
            id: "remote".into(),
            display: "Desk".into(),
            tags: vec![],
            endpoints: vec!["localhost:9420".into()],
            linked_guests: vec![],
        });
        cfg.ui.show_local_host = true;
        let entries = fleet.desired(&cfg);
        assert_eq!(entries.len(), 2);
        assert!(entries[0].1 && !entries[1].1);
        assert_eq!(entries[0].0.id, "desk");
        cfg.ui.show_local_host = false;
        fleet.apply(cfg.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        fleet.hosts[0].tx = tx;
        fleet.sync_subscription(Some("remote"));
        assert!(matches!(
            rx.try_recv(),
            Ok(HostCommand::Subscribe {
                mode: SubscriptionMode::Detail,
                ..
            })
        ));
        cfg.ui.refresh_detail_ms = 250;
        fleet.apply(cfg);
        assert!(matches!(
            rx.try_recv(),
            Ok(HostCommand::Subscribe {
                mode: SubscriptionMode::Detail,
                interval_ms: 250
            })
        ));
        fleet.sync_subscription(None);
        assert!(matches!(
            rx.try_recv(),
            Ok(HostCommand::Subscribe {
                mode: SubscriptionMode::Overview,
                ..
            })
        ));
    }

    #[test]
    fn loopback_guest_detection_respects_explicit_ownership() {
        let entry = |id: &str, tag: &str| HostEntry {
            id: id.into(),
            display: id.into(),
            tags: vec![tag.into()],
            endpoints: vec!["127.0.0.1:9421".into()],
            linked_guests: vec![],
        };
        let mut entries = vec![
            (entry("workstation", "windows"), true),
            (entry("distro", "wsl"), false),
            (entry("web", "docker"), false),
            (entry("lab", "vm"), false),
            (entry("other", "linux"), false),
        ];
        entries[4].0.linked_guests.push("lab".into());
        infer_guests(&mut entries);
        assert_eq!(entries[0].0.linked_guests, ["distro", "web"]);
    }
}
