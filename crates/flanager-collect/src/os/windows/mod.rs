//! Windows native provider.
//!
//! Layers on the `sysinfo` baseline:
//! - disks: PDH `PhysicalDisk(*)` throughput, IOPS and busy time;
//! - network: `GetIfTable2` interface list, link state and NIC totals;
//! - memory: commit charge and system cache from `GetPerformanceInfo`;
//! - processes: the whole table from one `NtQuerySystemInformation` call per
//!   sample (replacing sysinfo's per-process refresh), owners resolved per
//!   SID, and WSL/VM execution context for `vmmemWSL`/`vmmem`/`vmwp`;
//! - Docker containers from the shared [`crate::docker::DockerMonitor`];
//! - GPUs, for every vendor alike: load, memory and per-process use from the
//!   WDDM PDH counters, temperature and power from the graphics kernel, with
//!   load no native host process owns reported as unattributed. They are read
//!   on [`crate::device::DeviceThread`]s. No vendor library is loaded in this
//!   process: NVML, for CUDA load and NVIDIA power limits, runs in a helper;
//! - OS version from the registry (`Windows 11 Pro 24H2 (build 26100.4061)`).
//!
//! CPU telemetry is optional via PawnIO.

mod cards;
mod disk;
mod gpu;
mod kmt;
mod net;
mod pdh;
pub(crate) mod procs;
#[cfg(target_arch = "x86_64")]
pub(crate) mod ryzen;
mod sleep;
mod sys;

use std::collections::HashSet;
use std::time::Instant;

use flanager_proto::types::*;

use crate::CollectorConfig;
use crate::device::{ANSWER_WAIT, DeviceThread, FIRST_WAIT, HOLD};
use crate::docker::DockerMonitor;
use crate::gpu::{host_gpu_memory, unattributed_util, unattributed_vram};
use cards::{Reading, Tier};
use disk::DiskPdh;
use net::NetState;
use sleep::Access;
use sys::SidNames;

pub(crate) use procs::terminate as terminate_process;

pub(crate) fn graphics_card_present() -> bool {
    !gpu::enum_adapters().is_empty()
}

/// Unattributed GPU load at or above this (percent) gets a note when a WSL or
/// VM worker is running.
const NOTE_VIRT_THRESHOLD: f32 = 1.0;
/// Without a WSL/VM worker, only larger gaps are reported; small ones come
/// from the device and per-process counters sampling different windows.
const NOTE_OTHER_THRESHOLD: f32 = 10.0;

pub(crate) struct OsProvider {
    docker: Option<DockerMonitor>,
    disk: Option<DiskPdh>,
    #[cfg(target_arch = "x86_64")]
    ryzen: Option<ryzen::Monitor>,
    net: NetState,
    net_ok: bool,
    gpu_reader: DeviceThread<Tier, Reading>,
    /// The latest answer of `gpu_reader`, and when it came.
    gpus: Reading,
    gpus_at: Instant,
    gpu_names_changed: bool,
    sids: SidNames,
    procs: procs::ProcTable,
}

impl OsProvider {
    pub fn new(cfg: &CollectorConfig) -> Self {
        let mut net = NetState::default();
        let net_ok = net.refresh();
        let mut provider = Self {
            docker: DockerMonitor::start(&cfg.docker),
            disk: DiskPdh::new(),
            #[cfg(target_arch = "x86_64")]
            ryzen: ryzen::Monitor::start(),
            net,
            net_ok,
            gpu_reader: DeviceThread::new("flanager-gpu", cards::open),
            gpus: Reading::default(),
            gpus_at: Instant::now(),
            gpu_names_changed: false,
            sids: SidNames::default(),
            procs: procs::ProcTable::default(),
        };
        provider.read_gpus(Tier::Summary, FIRST_WAIT);
        provider
    }

    /// Bring `gpus` up to date. Without an answer it stays as it is, and
    /// after [`HOLD`] the cards remain without readings. Only ask once per
    /// sample: a card that is left alone while idle is open for one request.
    fn read_gpus(&mut self, tier: Tier, wait: std::time::Duration) {
        match self.gpu_reader.ask(tier, wait) {
            Some(new) => {
                let names = |r: &Reading| -> Vec<String> {
                    r.cards.iter().map(|c| c.name.clone()).collect()
                };
                self.gpu_names_changed |= names(&new) != names(&self.gpus);
                self.gpus = new;
                self.gpus_at = Instant::now();
            }
            None => {
                let since = self.gpus_at;
                for c in &mut self.gpus.cards {
                    c.frozen.get_or_insert(since);
                }
                if since.elapsed() >= HOLD {
                    self.gpus.cards.iter_mut().for_each(cards::Card::clear);
                    self.gpus.pdh = Default::default();
                }
            }
        }
    }

    /// Whether the GPU list changed since the last call.
    pub fn refresh_gpus(&mut self) -> bool {
        std::mem::take(&mut self.gpu_names_changed)
    }

    pub fn refine_static(&mut self, info: &mut HostStaticInfo) {
        if let Some(v) = sys::os_version() {
            info.os_version = v.display;
            if let Some(k) = v.kernel {
                info.kernel_version = k;
            }
        }
        info.gpu_names = self.gpus.cards.iter().map(|c| c.name.clone()).collect();
    }

    /// The `GetIfTable2` reader replaces sysinfo's network refresh, which
    /// costs ~10 ms per sample and drops adapters that share an interface
    /// GUID with a filter-driver row (Ethernet and Tailscale on some hosts).
    pub fn native_network(&self) -> bool {
        self.net_ok
    }

    /// The native table replaces sysinfo's process refresh, which opens
    /// every process on every sample.
    pub fn native_processes(&mut self) -> Option<Vec<ProcessRow>> {
        self.procs.sample(&mut self.sids)
    }

    pub fn summary(
        &mut self,
        s: &mut HostSummary,
        _elapsed: Option<f64>,
        procs_fresh: bool,
        detail_follows: bool,
    ) {
        #[cfg(target_arch = "x86_64")]
        if let Some(monitor) = &mut self.ryzen {
            monitor.summary(s);
        }
        if let Some(disk) = self.disk.as_mut() {
            disk.refresh();
            if let Some((r, w)) = disk.total {
                s.disk_read_bps = r;
                s.disk_write_bps = w;
            }
        }

        self.net_ok = self.net.refresh();
        if self.net_ok {
            let (rx, tx) = self.net.totals();
            s.net_rx_bps = rx;
            s.net_tx_bps = tx;
        }

        if !procs_fresh && let Some(pi) = sys::perf_info() {
            s.process_count = pi.process_count;
        }

        if !detail_follows {
            self.read_gpus(Tier::Summary, ANSWER_WAIT);
            let cards = &self.gpus.cards;
            s.set_gpu_load(cards.iter().map(|c| c.util_pct));
            (s.gpu_vram_used_bytes, s.gpu_vram_total_bytes) = gpu_memory(cards);
        }

        if let Some(d) = &self.docker {
            s.container_running = d.running_count();
        }
    }

    pub fn detail(&mut self, d: &mut HostDetail, _elapsed: Option<f64>) {
        // Execution context before anything that depends on "native host".
        for p in d.processes.iter_mut() {
            if p.context == ProcessContext::Host
                && let Some(ctx) = sys::context_for(&p.name)
            {
                p.context = ctx;
            }
        }
        let unknown_owner = d.processes.iter().filter(|p| p.user.is_none()).count();

        if let Some(pi) = sys::perf_info() {
            d.memory.committed_bytes = Some(pi.committed_bytes);
            d.memory.commit_limit_bytes = Some(pi.commit_limit_bytes);
            d.memory.cached_bytes = Some(pi.cache_bytes);
        }

        if let Some(disk) = &self.disk {
            d.disks = disk.disks.clone();
        }
        if self.net_ok {
            d.networks = self.net.list();
        }

        self.gpu_detail(d);
        #[cfg(target_arch = "x86_64")]
        if let Some(monitor) = &self.ryzen {
            monitor.fill(d);
        }

        // Docker Desktop runs containers inside its WSL VM, so their processes
        // are not host processes and get no provenance mapping here.
        if let Some(docker) = &self.docker {
            docker.mark_detail_active();
            d.containers = docker.containers();
        }

        if unknown_owner > 0 {
            d.notes.push(format!(
                "Owner unknown for {unknown_owner} processes the agent cannot open (protected processes, and system services unless the agent runs elevated or as a service)"
            ));
        }
    }

    fn gpu_detail(&mut self, d: &mut HostDetail) {
        let host_pids: HashSet<u32> = d
            .processes
            .iter()
            .filter(|p| p.context == ProcessContext::Host)
            .map(|p| p.pid)
            .collect();
        self.read_gpus(Tier::Detail, ANSWER_WAIT);
        let Reading { cards, pdh } = &self.gpus;

        // PDH sums over native host processes on one adapter.
        let host_util_on = |luid: u64| -> Vec<f32> {
            pdh.proc_util
                .iter()
                .filter(|(pid, _)| host_pids.contains(pid))
                .filter_map(|(_, list)| list.iter().find(|(l, _)| *l == luid).map(|(_, u)| *u))
                .collect()
        };
        let host_vram_on = |luid: u64| -> Option<Vec<Option<u64>>> {
            pdh.has_proc_vram.then(|| {
                pdh.proc_vram
                    .iter()
                    .filter(|(pid, _)| host_pids.contains(pid))
                    .filter_map(|(_, list)| {
                        list.iter().find(|(l, _)| *l == luid).map(|(_, b)| Some(*b))
                    })
                    .collect()
            })
        };

        let gpus: Vec<GpuStats> = cards
            .iter()
            .map(|c| {
                // There is nothing to compare frozen readings with.
                let live = c.frozen.is_none() && !c.users_unknown;
                GpuStats {
                    name: c.name.clone(),
                    util_pct: c.util_pct,
                    vram_used_bytes: c.vram_used,
                    vram_total_bytes: c.vram_total,
                    temp_c: c.temp_c,
                    power_watts: c.power_watts,
                    extra: GpuExtra {
                        // NVML's, for a card Windows does not list.
                        engines: if c.engines.is_empty() {
                            c.extra.engines
                        } else {
                            c.engines
                        },
                        ..c.extra
                    },
                    unattributed_util_pct: unattributed_util(
                        c.util_pct.filter(|_| live),
                        Some(host_util_on(c.luid)),
                    ),
                    unattributed_vram_bytes: unattributed_vram(
                        c.vram_used.filter(|_| live),
                        host_vram_on(c.luid),
                    ),
                }
            })
            .collect();

        for p in d.processes.iter_mut() {
            p.gpu_pct = pdh
                .proc_util
                .get(&p.pid)
                .and_then(|l| l.iter().map(|(_, u)| *u).reduce(f32::max));
            p.gpu_vram_bytes = pdh
                .proc_vram
                .get(&p.pid)
                .map(|l| l.iter().map(|(_, b)| *b).sum());
        }

        d.summary.set_gpu_load(gpus.iter().map(|g| g.util_pct));
        (
            d.summary.gpu_vram_used_bytes,
            d.summary.gpu_vram_total_bytes,
        ) = gpu_memory(cards);
        d.notes.extend(cards.iter().filter_map(|c| {
            let sensors = c
                .sensors_silent
                .map(|t| (format!("{} temperature and power", c.name), t));
            let (what, since) = c.frozen.map(|t| (c.name.clone(), t)).or(sensors)?;
            Some(crate::gpu::silent_note(&what, since))
        }));
        let answering = cards.iter().filter(|c| c.frozen.is_none());
        d.notes.extend(answering.filter_map(|c| match c.access {
            Access::Open => None,
            Access::Down => Some(crate::gpu::asleep_note(&c.name)),
            Access::Resting if c.cuda_unknown => None,
            Access::Resting => Some(format!(
                "{} is idle; it is checked once a minute, so that it can power down. Its temperature and power are up to a minute old.",
                c.name
            )),
            Access::Unsure => Some(format!(
                "{}: Windows does not tell whether it is powered down, so it is left alone; load from CUDA programs may be missing.",
                c.name
            )),
        }));
        let unknown = cards
            .iter()
            .filter(|c| c.cuda_unknown && c.frozen.is_none() && c.access != Access::Unsure);
        d.notes.extend(unknown.map(|c| {
            format!(
                "{}: NVIDIA's library is not answering, so load from CUDA programs may be missing.",
                c.name
            )
        }));
        d.notes.extend(gpu_notes(&gpus, &d.processes));
        d.gpus = gpus;
    }
}

/// Host-level GPU memory `(used, total)`.
fn gpu_memory(cards: &[cards::Card]) -> (Option<u64>, Option<u64>) {
    let mem = |integrated: bool| {
        cards
            .iter()
            .filter(move |c| c.integrated == integrated)
            .map(|c| (c.vram_used, c.vram_total))
    };
    host_gpu_memory(mem(false), mem(true))
}

/// Notes about GPU load no native host process owns.
fn gpu_notes(gpus: &[GpuStats], procs: &[ProcessRow]) -> Vec<String> {
    let wsl = procs.iter().any(|p| p.context.kind() == ContextKind::Wsl);
    let vm = procs.iter().any(|p| p.context.kind() == ContextKind::Vm);
    let mut notes = Vec::new();
    for g in gpus {
        let Some(u) = g.unattributed_util_pct else {
            continue;
        };
        let cause = if wsl {
            Some("likely WSL2 workload (vmmemWSL running)")
        } else if vm {
            Some("likely VM workload (vmmem/vmwp running)")
        } else {
            None
        };
        match cause {
            Some(c) if u >= NOTE_VIRT_THRESHOLD => notes.push(format!(
                "{}: {u:.0}% GPU load not owned by a host process: {c}",
                g.name
            )),
            None if u >= NOTE_OTHER_THRESHOLD => notes.push(format!(
                "{}: {u:.0}% GPU load not owned by any visible host process (unattributed)",
                g.name
            )),
            _ => {}
        }
    }
    notes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc_row(pid: u32, name: &str, context: ProcessContext) -> ProcessRow {
        ProcessRow {
            pid,
            ppid: None,
            start_time_unix: 0,
            name: name.into(),
            context,
            user: None,
            state: ProcState::Running,
            cpu_pct: 0.0,
            gpu_pct: None,
            gpu_vram_bytes: None,
            mem_rss_bytes: 0,
            disk_read_bps: None,
            disk_write_bps: None,
            threads: None,
            cmdline: String::new(),
        }
    }

    #[test]
    fn notes_name_wsl_when_present() {
        let gpu = GpuStats {
            name: "GPU".into(),
            unattributed_util_pct: Some(93.0),
            ..Default::default()
        };
        let procs = [
            proc_row(1, "explorer.exe", ProcessContext::Host),
            proc_row(2, "vmmemWSL", ProcessContext::Wsl { distro: None }),
        ];
        let notes = gpu_notes(std::slice::from_ref(&gpu), &procs);
        assert_eq!(notes.len(), 1);
        assert!(
            notes[0].contains("93%") && notes[0].contains("WSL2"),
            "{notes:?}"
        );

        // Without a WSL/VM worker, small gaps are sampling noise.
        let quiet = GpuStats {
            unattributed_util_pct: Some(4.0),
            ..gpu.clone()
        };
        assert!(gpu_notes(&[quiet], &procs[..1]).is_empty());
        assert_eq!(gpu_notes(&[gpu], &procs[..1]).len(), 1);
    }

    #[test]
    fn live_provider() {
        let cfg = CollectorConfig {
            host_id: "t".into(),
            docker: crate::DockerEndpoint::Disabled,
        };
        let mut p = OsProvider::new(&cfg);
        let mut info = HostStaticInfo {
            host_id: "t".into(),
            hostname: "t".into(),
            os_kind: OsKind::Windows,
            os_version: String::new(),
            kernel_version: String::new(),
            cpu_model: String::new(),
            physical_cores: 0,
            logical_cores: 0,
            total_mem_bytes: 0,
            total_swap_bytes: 0,
            gpu_names: Vec::new(),
            agent_version: String::new(),
            update: None,
            addresses: vec![],
            restart: None,
        };
        p.refine_static(&mut info);
        assert!(info.os_version.starts_with("Windows"));
        let mut s = HostSummary::default();
        p.summary(&mut s, None, false, false);
        assert!(s.process_count > 0);
    }
}
