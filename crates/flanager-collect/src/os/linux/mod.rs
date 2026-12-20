//! Linux-native provider: `/proc` and `/sys` readers layered on the sysinfo
//! baseline.
//!
//! - `disks`: whole-device I/O from `/proc/diskstats`.
//! - `hwmon`: temperature sensors, CPU package temperature, drive temps.
//! - `procs`: per-process provenance (cgroup -> container), I/O visibility
//!   and thread counts, cached per `(pid, start_time)`.
//! - `gpu`: DRM sysfs devices (AMD/Intel/other) and per-process `fdinfo`.
//! - Docker containers come from the shared [`crate::docker::DockerMonitor`].

pub(crate) mod cpu;
mod disks;
mod gpu;
mod hwmon;
pub(crate) mod inspect;
mod power;
mod procs;

use std::collections::HashMap;
use std::path::Path;

use crate::CollectorConfig;
use crate::docker::DockerMonitor;
use crate::gpu::nvml::Nvml;
use crate::gpu::vram_totals;
use flanager_proto::types::*;

pub(crate) struct OsProvider {
    docker: Option<DockerMonitor>,
    disks: disks::DiskTracker,
    hwmon: hwmon::Hwmon,
    cpu: cpu::Cpu,
    gpus: gpu::DrmGpus,
    nvml: Option<Nvml>,
    /// Runtime PM of each NVML device (index order), see [`power`].
    nvml_pm: Vec<Option<power::RuntimePm>>,
    /// Last background utilization reading per NVML device.
    nvml_util: Vec<Option<f32>>,
    /// Last background `(used, total)` VRAM reading per NVML device.
    nvml_vram: Vec<Option<(u64, u64)>>,
    procs: procs::ProcCache,
    pid_counter: procs::PidCounter,
}

impl OsProvider {
    pub fn new(cfg: &CollectorConfig) -> Self {
        let nvml = Nvml::try_load();
        let nvml_pm: Vec<Option<power::RuntimePm>> = nvml
            .as_ref()
            .map(|n| {
                n.bus_ids()
                    .into_iter()
                    .map(|b| power::RuntimePm::probe(&pci_sysfs_dir(b.as_deref()?)?))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            docker: DockerMonitor::start(&cfg.docker),
            disks: disks::DiskTracker::default(),
            hwmon: hwmon::Hwmon::default(),
            cpu: cpu::Cpu::default(),
            gpus: gpu::DrmGpus::discover(),
            nvml_util: vec![None; nvml_pm.len()],
            nvml_vram: vec![None; nvml_pm.len()],
            nvml_pm,
            nvml,
            procs: procs::ProcCache::default(),
            pid_counter: procs::PidCounter::default(),
        }
    }

    pub fn refine_static(&mut self, info: &mut HostStaticInfo) {
        if let Some(pretty) = os_release_pretty_name() {
            info.os_version = pretty;
        }
        // NVIDIA cards come from NVML (exact names) when it loaded; the DRM
        // list then covers only the other vendors.
        let mut names = self
            .nvml
            .as_ref()
            .map(|n| n.device_names())
            .unwrap_or_default();
        names.extend(self.gpus.names(self.nvml.is_some()));
        info.gpu_names = names;
    }

    pub fn native_network(&self) -> bool {
        false
    }

    pub fn summary(&mut self, s: &mut HostSummary, _elapsed: Option<f64>, procs_fresh: bool) {
        let (rd, wr) = self.disks.sample();
        s.disk_read_bps = rd;
        s.disk_write_bps = wr;
        s.cpu_temp_c = self.hwmon.cpu_temp();
        let drm = self.gpus.sample_util();
        let nv = self.nvml_background_util();
        s.gpu_max_pct = match (drm, nv) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        let nvml_vram = self
            .nvml_vram
            .iter()
            .map(|m| (m.map(|m| m.0), m.map(|m| m.1)));
        (s.gpu_vram_used_bytes, s.gpu_vram_total_bytes) =
            vram_totals(nvml_vram.chain(self.gpus.summary_vram(self.nvml.is_some())));
        if let Some(d) = &self.docker {
            s.container_running = d.running_count();
        }
        if !procs_fresh && let Some(n) = self.pid_counter.count() {
            s.process_count = n;
        }
    }

    pub fn native_processes(&mut self) -> Option<Vec<ProcessRow>> {
        None
    }

    pub fn cpu_detail(&mut self, d: &mut HostDetail, cpus: &[sysinfo::Cpu]) {
        self.cpu.fill(d, cpus);
    }

    pub fn detail(&mut self, d: &mut HostDetail, _elapsed: Option<f64>) {
        // Disks (rates computed in `summary`, which runs first).
        let disks = &self.disks;
        let drive_temps = self
            .hwmon
            .drive_temps(&|dev| disks.recently_active(dev, std::time::Duration::from_secs(60)));
        d.disks = self
            .disks
            .last()
            .iter()
            .cloned()
            .map(|mut disk| {
                disk.temp_c = drive_temps.get(&disk.device).copied();
                disk
            })
            .collect();

        d.sensors = self.hwmon.sensors();

        for net in &mut d.networks {
            if let Some(up) = link_up(&net.name) {
                net.link_up = up;
            }
        }

        if let Some(mi) = read_meminfo() {
            apply_meminfo(&mut d.memory, &mi);
        }

        // Containers and provenance.
        let names: HashMap<String, String> = match &self.docker {
            Some(docker) => {
                docker.mark_detail_active();
                d.containers = docker.containers();
                docker.names_by_short_id()
            }
            None => HashMap::new(),
        };
        let proc_notes = self.procs.refine(&mut d.processes, &names);
        d.notes.extend(proc_notes);

        // GPUs: NVIDIA devices from NVML, the rest from DRM sysfs with
        // per-process attribution from fdinfo.
        if let Some(nvml) = self.nvml.as_mut() {
            // Every PID in the process table is a real process in this PID
            // namespace (containers included), so load NVML pins on one of
            // them is attributed; the rest (other namespaces, VMs) is not.
            let pids: std::collections::HashSet<u32> = d.processes.iter().map(|p| p.pid).collect();
            let now = std::time::Instant::now();
            let asleep: Vec<bool> = self
                .nvml_pm
                .iter_mut()
                .map(|pm| !power::poll_allowed(pm, now, true))
                .collect();
            for (is_asleep, name) in asleep.iter().zip(nvml.device_names()) {
                if *is_asleep {
                    d.notes.push(format!(
                        "{name} is powered down (runtime suspend); it is not read until it wakes, so the agent does not keep it awake."
                    ));
                }
            }
            let nv = nvml.sample_awake(&|pid| pids.contains(&pid), &asleep);
            for p in d.processes.iter_mut() {
                if let Some(x) = nv.processes.get(&p.pid) {
                    if let Some(u) = x.util_pct {
                        p.gpu_pct = Some(p.gpu_pct.map_or(u, |v| v.max(u)));
                    }
                    if let Some(b) = x.vram_bytes {
                        p.gpu_vram_bytes = Some(p.gpu_vram_bytes.unwrap_or(0) + b);
                    }
                }
            }
            d.gpus.extend(nv.devices);
        }
        let gpu_notes = self
            .gpus
            .detail(&mut d.gpus, &mut d.processes, self.nvml.is_some());
        d.notes.extend(gpu_notes);
        d.summary.gpu_max_pct = d
            .gpus
            .iter()
            .filter_map(|g| g.util_pct)
            .reduce(f32::max)
            .or(d.summary.gpu_max_pct);
        let (used, total) = vram_totals(
            d.gpus
                .iter()
                .map(|g| (g.vram_used_bytes, g.vram_total_bytes)),
        );
        if used.is_some() {
            (
                d.summary.gpu_vram_used_bytes,
                d.summary.gpu_vram_total_bytes,
            ) = (used, total);
        }
    }
}

impl OsProvider {
    /// Maximum NVML utilization for the summary tier, honoring runtime PM:
    /// suspended devices count as idle (keeping their last VRAM reading) and
    /// power-managed ones are read only occasionally. Also refreshes
    /// `nvml_vram`.
    fn nvml_background_util(&mut self) -> Option<f32> {
        let nvml = self.nvml.as_ref()?;
        let now = std::time::Instant::now();
        for (i, pm) in self.nvml_pm.iter_mut().enumerate() {
            if pm.as_ref().is_some_and(power::RuntimePm::asleep) {
                self.nvml_util[i] = Some(0.0);
            } else if power::poll_allowed(pm, now, false) {
                self.nvml_util[i] = nvml.util_of(i);
                self.nvml_vram[i] = nvml.memory_of(i);
            }
        }
        self.nvml_util.iter().flatten().copied().reduce(f32::max)
    }
}

/// sysfs directory of a PCI device from an NVML bus id
/// (`00000000:01:00.0` -> `/sys/bus/pci/devices/0000:01:00.0`).
fn pci_sysfs_dir(bus_id: &str) -> Option<std::path::PathBuf> {
    let id = bus_id.trim().to_ascii_lowercase();
    let short = id.get(id.len().checked_sub(12)?..)?;
    Some(Path::new("/sys/bus/pci/devices").join(short))
}

/// Read a sysfs/procfs file and trim it.
pub(super) fn read_trim(path: impl AsRef<Path>) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
}

pub(super) fn read_u64(path: impl AsRef<Path>) -> Option<u64> {
    read_trim(path)?.parse().ok()
}

pub(super) fn read_i64(path: impl AsRef<Path>) -> Option<i64> {
    read_trim(path)?.parse().ok()
}

fn os_release_pretty_name() -> Option<String> {
    let text = std::fs::read_to_string("/etc/os-release")
        .or_else(|_| std::fs::read_to_string("/usr/lib/os-release"))
        .ok()?;
    parse_os_release_pretty(&text)
}

fn parse_os_release_pretty(text: &str) -> Option<String> {
    let v = text
        .lines()
        .find_map(|l| l.strip_prefix("PRETTY_NAME="))?
        .trim()
        .trim_matches(|c| c == '"' || c == '\'');
    (!v.is_empty()).then(|| v.to_string())
}

/// Link state from `operstate`; `unknown` (loopback, many tun/virtual
/// devices) falls back to the carrier flag.
fn link_up(iface: &str) -> Option<bool> {
    if iface.contains('/') || iface.starts_with('.') {
        return None;
    }
    let base = Path::new("/sys/class/net").join(iface);
    match read_trim(base.join("operstate"))?.as_str() {
        "up" => Some(true),
        "unknown" => Some(read_trim(base.join("carrier")).as_deref() == Some("1")),
        _ => Some(false),
    }
}

/// `/proc/meminfo` values in bytes.
fn read_meminfo() -> Option<HashMap<String, u64>> {
    Some(parse_meminfo(
        &std::fs::read_to_string("/proc/meminfo").ok()?,
    ))
}

fn parse_meminfo(text: &str) -> HashMap<String, u64> {
    text.lines()
        .filter_map(|l| {
            let (k, v) = l.split_once(':')?;
            let mut it = v.split_whitespace();
            let n: u64 = it.next()?.parse().ok()?;
            let mult = match it.next() {
                Some("kB") => 1024,
                _ => 1,
            };
            Some((k.to_string(), n * mult))
        })
        .collect()
}

/// `cached_bytes` matches the `buff/cache` column of `free`: Buffers +
/// Cached + SReclaimable (page cache, block buffers and reclaimable slab).
/// Note that Cached includes Shmem/tmpfs pages, as in `free`.
fn apply_meminfo(m: &mut MemoryDetail, mi: &HashMap<String, u64>) {
    let get = |k: &str| mi.get(k).copied();
    if let Some(cached) = get("Cached") {
        m.cached_bytes =
            Some(cached + get("Buffers").unwrap_or(0) + get("SReclaimable").unwrap_or(0));
    }
    m.committed_bytes = get("Committed_AS");
    m.commit_limit_bytes = get("CommitLimit");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvml_bus_id_to_sysfs() {
        assert_eq!(
            pci_sysfs_dir("00000000:01:00.0").unwrap(),
            Path::new("/sys/bus/pci/devices/0000:01:00.0")
        );
        assert_eq!(
            pci_sysfs_dir("00000000:C1:00.0").unwrap(),
            Path::new("/sys/bus/pci/devices/0000:c1:00.0")
        );
        assert!(pci_sysfs_dir("bad").is_none());
    }

    #[test]
    fn meminfo_fields() {
        let text = "MemTotal:       16000000 kB\nBuffers:            1000 kB\n\
                    Cached:           200000 kB\nSReclaimable:      30000 kB\n\
                    CommitLimit:     9000000 kB\nCommitted_AS:    5000000 kB\n\
                    HugePages_Total:       0\n";
        let mi = parse_meminfo(text);
        assert_eq!(mi["HugePages_Total"], 0);
        let mut m = MemoryDetail::default();
        apply_meminfo(&mut m, &mi);
        assert_eq!(m.cached_bytes, Some(231_000 * 1024));
        assert_eq!(m.committed_bytes, Some(5_000_000 * 1024));
        assert_eq!(m.commit_limit_bytes, Some(9_000_000 * 1024));
    }

    #[test]
    fn os_release() {
        let t = "NAME=\"Fedora Linux\"\nPRETTY_NAME=\"Fedora Linux 45 (Server Edition)\"\n";
        assert_eq!(
            parse_os_release_pretty(t).as_deref(),
            Some("Fedora Linux 45 (Server Edition)")
        );
        assert_eq!(parse_os_release_pretty("NAME=x\n"), None);
    }

    #[test]
    fn proc_count_and_loopback() {
        let mut c = procs::PidCounter::default();
        assert!(c.count().unwrap() > 0);
        assert!(c.count().unwrap() > 0);
        assert_eq!(link_up("lo"), Some(true));
        assert_eq!(link_up("../etc"), None);
        assert_eq!(link_up("definitely-not-an-iface"), None);
    }
}
