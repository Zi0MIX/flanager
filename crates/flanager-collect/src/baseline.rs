//! Portable `sysinfo` baseline, refined by the OS provider.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use sysinfo::{
    CpuRefreshKind, MemoryRefreshKind, Networks, ProcessRefreshKind, ProcessStatus,
    ProcessesToUpdate, System, UpdateKind, Users,
};

use crate::mounts::MountWatcher;
use crate::os::OsProvider;
use crate::util::{Clock, MAX_CMDLINE, is_virtual_interface, rate, truncate_utf8};
use crate::{Collector, CollectorConfig, now_unix_ms};
use flanager_proto::types::*;

/// Process data older than this is refreshed twice (with a short pause) so
/// the first detail frame after idle carries real CPU percentages.
const PROC_STALE_AFTER: Duration = Duration::from_secs(3);
const PROC_PRIME_DELAY: Duration = Duration::from_millis(300);
const USERS_REFRESH_EVERY: Duration = Duration::from_secs(60);
/// sysinfo keeps each process's /proc stat file open between refreshes, up
/// to half the hard descriptor limit (often 262144). Past this many it
/// reopens them instead, so a busy host does not cost the agent thousands of
/// descriptors.
#[cfg(target_os = "linux")]
const MAX_CACHED_PROC_FILES: usize = 256;

pub struct SystemCollector {
    sys: System,
    /// `None` when the OS provider supplies network data itself.
    networks: Option<Networks>,
    mounts: MountWatcher,
    /// Account list for the sysinfo process path, loaded on first use.
    users: Option<(Users, Instant)>,
    clock: Clock,
    proc_clock: Clock,
    last_proc_refresh: Option<Instant>,
    /// Cleared once the OS provider declines to supply the process table.
    native_procs: bool,
    /// Rows in the last process table, reported while it is fresh.
    proc_count: u32,
    net_rates: HashMap<String, (u64, u64)>,
    info: HostStaticInfo,
    os: OsProvider,
}

impl SystemCollector {
    pub fn new(cfg: CollectorConfig) -> Self {
        #[cfg(target_os = "linux")]
        sysinfo::set_open_files_limit(MAX_CACHED_PROC_FILES);
        let mut sys = System::new();
        sys.refresh_cpu_specifics(CpuRefreshKind::nothing().with_cpu_usage().with_frequency());
        sys.refresh_memory_specifics(MemoryRefreshKind::everything());
        let mut os = OsProvider::new(&cfg);
        let networks = (!os.native_network()).then(Networks::new_with_refreshed_list);

        let cpu_model = sys
            .cpus()
            .first()
            .map(|c| c.brand().trim().to_string())
            .unwrap_or_default();
        let mut info = HostStaticInfo {
            host_id: cfg.host_id.clone(),
            hostname: System::host_name().unwrap_or_else(|| cfg.host_id.clone()),
            os_kind: if cfg!(windows) {
                OsKind::Windows
            } else {
                OsKind::Linux
            },
            os_version: System::long_os_version().unwrap_or_else(|| "unknown".into()),
            kernel_version: System::kernel_version().unwrap_or_else(|| "unknown".into()),
            cpu_model,
            physical_cores: System::physical_core_count().unwrap_or(0) as u16,
            logical_cores: sys.cpus().len() as u16,
            total_mem_bytes: sys.total_memory(),
            total_swap_bytes: sys.total_swap(),
            gpu_names: Vec::new(),
            agent_version: env!("CARGO_PKG_VERSION").to_string(),
            update: None,
            addresses: vec![],
            restart: None,
        };
        os.refine_static(&mut info);

        Self {
            sys,
            networks,
            mounts: MountWatcher::start(),
            users: None,
            clock: Clock::new(),
            proc_clock: Clock::new(),
            last_proc_refresh: None,
            native_procs: true,
            proc_count: 0,
            net_rates: HashMap::new(),
            info,
            os,
        }
    }

    fn procs_fresh(&self) -> bool {
        self.last_proc_refresh
            .is_some_and(|t| t.elapsed() < PROC_STALE_AFTER)
    }

    /// `detail_follows`: the provider's `detail` is called next and fills in
    /// the GPU figures, so that no device is asked twice.
    fn sample_common(&mut self, detail_follows: bool) -> (HostSummary, Option<f64>) {
        let elapsed = self.clock.tick();
        self.sys
            .refresh_cpu_specifics(CpuRefreshKind::nothing().with_cpu_usage());
        self.sys
            .refresh_memory_specifics(MemoryRefreshKind::everything());
        let mut rx_total = 0u64;
        let mut tx_total = 0u64;
        self.net_rates.clear();
        if let Some(networks) = self.networks.as_mut() {
            networks.refresh(true);
        }
        for (name, data) in self.networks.iter().flat_map(|n| n.list()) {
            let (rx, tx) = match elapsed {
                Some(secs) => (rate(data.received(), secs), rate(data.transmitted(), secs)),
                None => (0, 0),
            };
            self.net_rates.insert(name.clone(), (rx, tx));
            if !is_virtual_interface(name) {
                rx_total += rx;
                tx_total += tx;
            }
        }

        let load = load_average();
        let mut summary = HostSummary {
            timestamp_unix_ms: now_unix_ms(),
            uptime_secs: System::uptime(),
            cpu_total_pct: self.sys.global_cpu_usage().clamp(0.0, 100.0),
            mem_used_bytes: self.sys.used_memory(),
            swap_used_bytes: self.sys.used_swap(),
            gpu_max_pct: None,
            gpu_total: None,
            gpu_vram_used_bytes: None,
            gpu_vram_total_bytes: None,
            cpu_temp_c: None,
            ryzen_sample_id: None,
            disk_read_bps: 0,
            disk_write_bps: 0,
            net_rx_bps: rx_total,
            net_tx_bps: tx_total,
            load_avg_1m: load.map(|l| l[0]),
            process_count: if self.procs_fresh() {
                self.proc_count
            } else {
                0
            },
            container_running: None,
        };
        if self.os.refresh_gpus() {
            self.os.refine_static(&mut self.info);
        }
        let fresh = self.procs_fresh();
        self.os
            .summary(&mut summary, elapsed, fresh, detail_follows);
        (summary, elapsed)
    }

    /// The process table, from the OS provider when it supplies one, else
    /// from sysinfo. Either source needs two readings for CPU%, so a stale
    /// table is primed first.
    fn sample_processes(&mut self) -> Vec<ProcessRow> {
        let prime = !self.procs_fresh();
        if self.native_procs {
            if prime && self.os.native_processes().is_some() {
                std::thread::sleep(PROC_PRIME_DELAY);
            }
            if let Some(rows) = self.os.native_processes() {
                self.last_proc_refresh = Some(Instant::now());
                return rows;
            }
            tracing::debug!("native process table unavailable; using sysinfo");
            self.native_procs = false;
        }
        // A native-to-sysinfo switch leaves sysinfo unprimed.
        if prime || self.proc_clock.since_last().is_none() {
            self.refresh_sysinfo_processes();
            self.proc_clock.tick();
            std::thread::sleep(PROC_PRIME_DELAY);
        }
        self.refresh_sysinfo_processes();
        let proc_elapsed = self.proc_clock.tick();
        self.sysinfo_process_rows(proc_elapsed)
    }

    fn refresh_sysinfo_processes(&mut self) {
        let kind = ProcessRefreshKind::nothing()
            .with_cpu()
            .with_memory()
            .with_disk_usage()
            .with_cmd(UpdateKind::OnlyIfNotSet)
            .with_exe(UpdateKind::OnlyIfNotSet)
            .with_user(UpdateKind::OnlyIfNotSet)
            // Listing every thread as a task costs ~1% of a core at 1 Hz; the
            // OS providers read thread counts more cheaply.
            .without_tasks();
        self.sys
            .refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
        self.last_proc_refresh = Some(Instant::now());
    }

    fn sysinfo_process_rows(&mut self, proc_elapsed: Option<f64>) -> Vec<ProcessRow> {
        let (users, refreshed) = self
            .users
            .get_or_insert_with(|| (Users::new_with_refreshed_list(), Instant::now()));
        if refreshed.elapsed() > USERS_REFRESH_EVERY {
            users.refresh();
            *refreshed = Instant::now();
        }
        let users = &*users;
        self.sys
            .processes()
            .values()
            .filter(|p| p.thread_kind().is_none())
            .map(|p| {
                let usage = p.disk_usage();
                let (rd, wr) = match proc_elapsed {
                    Some(secs) => (
                        Some(rate(usage.read_bytes, secs)),
                        Some(rate(usage.written_bytes, secs)),
                    ),
                    None => (None, None),
                };
                let cmdline = p
                    .cmd()
                    .iter()
                    .map(|a| a.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(" ");
                ProcessRow {
                    pid: p.pid().as_u32(),
                    ppid: p.parent().map(|pp| pp.as_u32()),
                    start_time_unix: p.start_time(),
                    name: p.name().to_string_lossy().into_owned(),
                    context: ProcessContext::Host,
                    user: p
                        .user_id()
                        .and_then(|uid| users.get_user_by_id(uid))
                        .map(|u| u.name().to_string()),
                    state: map_status(p.status()),
                    cpu_pct: p.cpu_usage().max(0.0),
                    gpu_pct: None,
                    gpu_vram_bytes: None,
                    mem_rss_bytes: p.memory(),
                    disk_read_bps: rd,
                    disk_write_bps: wr,
                    threads: p.tasks().map(|t| t.len() as u32),
                    cmdline: truncate_utf8(cmdline, MAX_CMDLINE),
                }
            })
            .collect()
    }
}

/// 1/5/15-minute load averages; `None` on Windows, which has none. sysinfo
/// emulates them there with a background PDH query started on first use, so
/// it is not called at all.
fn load_average() -> Option<[f32; 3]> {
    if cfg!(windows) {
        return None;
    }
    let l = System::load_average();
    Some([l.one as f32, l.five as f32, l.fifteen as f32])
}

fn map_status(s: ProcessStatus) -> ProcState {
    match s {
        ProcessStatus::Run => ProcState::Running,
        ProcessStatus::Sleep | ProcessStatus::Idle | ProcessStatus::Parked => ProcState::Sleeping,
        ProcessStatus::UninterruptibleDiskSleep => ProcState::DiskSleep,
        ProcessStatus::Zombie | ProcessStatus::Dead => ProcState::Zombie,
        ProcessStatus::Stop | ProcessStatus::Tracing => ProcState::Stopped,
        _ => ProcState::Other,
    }
}

impl Collector for SystemCollector {
    fn static_info(&self) -> HostStaticInfo {
        self.info.clone()
    }

    fn sample_summary(&mut self) -> HostSummary {
        self.sample_common(false).0
    }

    fn sample_detail(&mut self) -> HostDetail {
        // CPU counters first: refreshing processes also reads them, and
        // sysinfo skips a second read within 200 ms, which would leave the
        // per-core figures without a delta (always 0).
        let (mut summary, elapsed) = self.sample_common(true);
        let processes = self.sample_processes();
        self.proc_count = processes.len() as u32;
        summary.process_count = self.proc_count;

        self.sys
            .refresh_cpu_specifics(CpuRefreshKind::nothing().with_frequency());
        let cpus = self.sys.cpus();
        let cpu_per_core_pct = cpus
            .iter()
            .map(|c| c.cpu_usage().clamp(0.0, 100.0))
            .collect();
        let max_freq = cpus.iter().map(|c| c.frequency()).max().unwrap_or(0);

        let mounts = self.mounts.latest();

        let mut networks: Vec<NetStats> = self
            .networks
            .iter()
            .flat_map(|n| n.list())
            .map(|(name, data)| {
                let (rx, tx) = self.net_rates.get(name).copied().unwrap_or((0, 0));
                let ipv4: Vec<String> = data
                    .ip_networks()
                    .iter()
                    .filter(|n| n.addr.is_ipv4())
                    .map(|n| n.addr.to_string())
                    .collect();
                NetStats {
                    name: name.clone(),
                    link_up: !ipv4.is_empty() || rx > 0 || tx > 0,
                    ipv4,
                    rx_bps: rx,
                    tx_bps: tx,
                }
            })
            .collect();
        networks.sort_by(|a, b| a.name.cmp(&b.name));

        let memory = MemoryDetail {
            total_bytes: self.sys.total_memory(),
            used_bytes: self.sys.used_memory(),
            available_bytes: self.sys.available_memory(),
            cached_bytes: None,
            committed_bytes: None,
            commit_limit_bytes: None,
            swap_total_bytes: self.sys.total_swap(),
            swap_used_bytes: self.sys.used_swap(),
        };

        let mut detail = HostDetail {
            summary,
            cpu_per_core_pct,
            cpu_freq_mhz: (max_freq > 0).then_some(max_freq as u32),
            load_avg: load_average(),
            memory,
            gpus: Vec::new(),
            disks: Vec::new(),
            mounts,
            networks,
            sensors: Vec::new(),
            processes,
            containers: Vec::new(),
            notes: Vec::new(),
            ryzen: None,
            pawnio: None,
            linux_cpu: None,
            local_sensor_service: false,
        };
        self.os.detail(&mut detail, elapsed);
        #[cfg(target_os = "linux")]
        self.os.cpu_detail(&mut detail, cpus);
        detail
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DockerEndpoint;

    fn collector() -> SystemCollector {
        SystemCollector::new(CollectorConfig {
            host_id: "test-host".into(),
            docker: DockerEndpoint::Disabled,
        })
    }

    #[test]
    fn per_core_cpu_moves_with_load() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let spin = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    std::hint::spin_loop();
                }
            })
        };
        let mut c = collector();
        let _ = c.sample_detail();
        std::thread::sleep(Duration::from_millis(600));
        let d = c.sample_detail();
        stop.store(true, Ordering::Relaxed);
        spin.join().unwrap();
        let busiest = d.cpu_per_core_pct.iter().copied().fold(0.0f32, f32::max);
        assert!(busiest > 20.0, "per-core CPU {:?}", d.cpu_per_core_pct);
    }

    #[test]
    fn static_info_is_populated() {
        let c = collector();
        let info = c.static_info();
        assert_eq!(info.host_id, "test-host");
        assert!(info.logical_cores > 0);
        assert!(info.total_mem_bytes > 0);
        assert!(!info.cpu_model.is_empty());
    }

    #[test]
    fn summary_then_detail() {
        let mut c = collector();
        let s1 = c.sample_summary();
        assert!(s1.mem_used_bytes > 0);
        std::thread::sleep(Duration::from_millis(200));
        let d = c.sample_detail();
        assert!(!d.processes.is_empty());
        assert_eq!(d.summary.process_count as usize, d.processes.len());
        assert_eq!(
            d.cpu_per_core_pct.len(),
            c.static_info().logical_cores as usize
        );
        let me = std::process::id();
        let row = d
            .processes
            .iter()
            .find(|p| p.pid == me)
            .expect("own process listed");
        assert!(row.start_time_unix > 0);
        assert!(row.mem_rss_bytes > 0);
        // A summary right after a detail sample sees fresh process data.
        let s2 = c.sample_summary();
        assert!(s2.process_count > 0);
    }
}
