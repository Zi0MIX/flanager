//! NVIDIA GPUs through NVML (`nvml.dll` / `libnvidia-ml.so`), loaded at
//! runtime with `nvml-wrapper`.
//!
//! A host without the NVIDIA driver gets `None` from [`Nvml::try_load`]; a
//! failed initialization is remembered process-wide and never retried.
//! Individual queries a device does not support are disabled after their
//! first `NotSupported` answer, and every missing value stays `None`.
//!
//! Per-process data:
//! - utilization from `nvmlDeviceGetProcessUtilization`, using only samples
//!   newer than the previous call;
//! - VRAM from the compute and graphics running-process lists. Under Windows
//!   WDDM the driver does not own memory accounting and reports it as
//!   unavailable, so per-process VRAM is `None` there (never `0`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

use flanager_proto::types::GpuStats;
use nvml_wrapper::enum_wrappers::device::TemperatureSensor;
use nvml_wrapper::enums::device::UsedGpuMemory;
use nvml_wrapper::error::NvmlError;
use nvml_wrapper::struct_wrappers::device::ProcessInfo;

/// Set once NVML failed to initialize; later `try_load` calls return `None`
/// without touching the library again.
static INIT_FAILED: AtomicBool = AtomicBool::new(false);

/// Per-process GPU usage, merged over all NVIDIA devices.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ProcGpu {
    /// Highest of SM (3D/compute), encoder and decoder utilization, in percent
    /// of the device (the maximum over devices when a process uses several).
    /// `None` when per-process utilization is unsupported.
    pub util_pct: Option<f32>,
    /// Device memory used by the process, summed over devices. `None` when the
    /// driver does not report it (always the case under Windows WDDM).
    pub vram_bytes: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct NvmlSample {
    /// One entry per NVIDIA device, in NVML index order, with
    /// `unattributed_*` filled by the honest-attribution rule.
    pub devices: Vec<GpuStats>,
    /// Processes NVML reported on any device during this sample.
    pub processes: HashMap<u32, ProcGpu>,
}

/// One device's per-process view, before merging across devices.
#[derive(Debug, Default)]
struct DeviceProcs {
    /// pid -> (SM utilization used for attribution, displayed utilization).
    util: Option<HashMap<u32, (f32, f32)>>,
    /// pid -> VRAM; `None` when neither running-process list was readable.
    vram: Option<HashMap<u32, Option<u64>>>,
}

#[derive(Debug)]
struct DeviceState {
    name: String,
    /// PCI bus id as NVML reports it (`00000000:01:00.0`).
    bus_id: Option<String>,
    /// A display is attached to or driven by this GPU, so it never powers
    /// down and polling it costs nothing extra. Refreshed on detail samples.
    drives_display: bool,
    /// Newest `nvmlDeviceGetProcessUtilization` sample timestamp seen.
    last_seen_ts: u64,
    proc_util_ok: bool,
    compute_ok: bool,
    graphics_ok: bool,
    temp_ok: bool,
    power_ok: bool,
}

pub struct Nvml {
    nvml: nvml_wrapper::Nvml,
    devices: Vec<DeviceState>,
}

impl std::fmt::Debug for Nvml {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Nvml")
            .field("devices", &self.devices)
            .finish()
    }
}

impl Nvml {
    /// Load and initialize NVML. Returns `None` (and never tries again in this
    /// process) when the library is missing, the driver is not loaded, or no
    /// NVIDIA device is present.
    pub fn try_load() -> Option<Self> {
        if INIT_FAILED.load(Ordering::Relaxed) {
            return None;
        }
        let loaded = Self::init();
        if loaded.is_none() {
            INIT_FAILED.store(true, Ordering::Relaxed);
        }
        loaded
    }

    fn init() -> Option<Self> {
        let nvml = match load() {
            Ok(n) => n,
            Err(e) => {
                tracing::debug!("NVML unavailable: {e}");
                return None;
            }
        };
        let count = nvml.device_count().ok()?;
        let devices: Vec<DeviceState> = (0..count)
            .map(|i| DeviceState {
                name: nvml
                    .device_by_index(i)
                    .and_then(|d| d.name())
                    .unwrap_or_else(|_| format!("NVIDIA GPU {i}")),
                bus_id: nvml
                    .device_by_index(i)
                    .and_then(|d| d.pci_info())
                    .ok()
                    .map(|p| p.bus_id),
                drives_display: nvml.device_by_index(i).is_ok_and(|d| drives_display(&d)),
                last_seen_ts: 0,
                proc_util_ok: true,
                compute_ok: true,
                graphics_ok: true,
                temp_ok: true,
                power_ok: true,
            })
            .collect();
        if devices.is_empty() {
            tracing::debug!("NVML loaded but reports no devices");
            return None;
        }
        tracing::info!(devices = devices.len(), "NVML loaded");
        Some(Self { nvml, devices })
    }

    pub fn device_names(&self) -> Vec<String> {
        self.devices.iter().map(|d| d.name.clone()).collect()
    }

    /// PCI bus ids in NVML index order.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn bus_ids(&self) -> Vec<Option<String>> {
        self.devices.iter().map(|d| d.bus_id.clone()).collect()
    }

    /// Whether device `idx` drives a display (see `DeviceState`).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn drives_display(&self, idx: usize) -> bool {
        self.devices.get(idx).is_some_and(|d| d.drives_display)
    }

    /// Utilization of one device: one cheap NVML call.
    pub fn util_of(&self, idx: usize) -> Option<f32> {
        let dev = self.nvml.device_by_index(idx as u32).ok()?;
        dev.utilization_rates().ok().map(|u| u.gpu as f32)
    }

    /// Dedicated memory `(used, total)` of one device: one cheap NVML call.
    pub fn memory_of(&self, idx: usize) -> Option<(u64, u64)> {
        let dev = self.nvml.device_by_index(idx as u32).ok()?;
        dev.memory_info().ok().map(|m| (m.used, m.total))
    }

    /// Per device (NVML index order): whether per-process utilization is
    /// available. Where it is not, callers may fall back to another source.
    pub fn proc_util_supported(&self) -> Vec<bool> {
        self.devices.iter().map(|d| d.proc_util_ok).collect()
    }

    /// Sample every device. A PID counts as a verified native host process
    /// when it currently exists on this host (see [`pid_exists`]); callers
    /// that know more (for example that a PID is a WSL/VM worker) should use
    /// [`Nvml::sample_verified`].
    pub fn sample(&mut self) -> NvmlSample {
        self.sample_verified(&pid_exists)
    }

    /// Like [`Nvml::sample`], with the caller deciding which PIDs are
    /// verified native host processes for the unattributed-load computation.
    pub fn sample_verified(&mut self, is_host_pid: &dyn Fn(u32) -> bool) -> NvmlSample {
        self.sample_awake(is_host_pid, &[])
    }

    /// Like [`Nvml::sample_verified`], leaving devices marked `true` in
    /// `asleep` untouched (querying would wake them): they are reported idle
    /// with no other readings.
    pub fn sample_awake(
        &mut self,
        is_host_pid: &dyn Fn(u32) -> bool,
        asleep: &[bool],
    ) -> NvmlSample {
        let mut out = NvmlSample::default();
        for (idx, state) in self.devices.iter_mut().enumerate() {
            if asleep.get(idx).copied().unwrap_or(false) {
                out.devices.push(GpuStats {
                    name: state.name.clone(),
                    util_pct: Some(0.0),
                    ..Default::default()
                });
                continue;
            }
            let Ok(dev) = self.nvml.device_by_index(idx as u32) else {
                out.devices.push(GpuStats {
                    name: state.name.clone(),
                    ..Default::default()
                });
                continue;
            };
            let util = dev.utilization_rates().ok().map(|u| u.gpu as f32);
            state.drives_display = drives_display(&dev);
            let mem = dev.memory_info().ok();
            let temp_c = if state.temp_ok {
                match dev.temperature(TemperatureSensor::Gpu) {
                    Ok(t) => Some(t as f32),
                    Err(e) => {
                        state.temp_ok = !is_permanent(&e);
                        None
                    }
                }
            } else {
                None
            };
            let power_watts = if state.power_ok {
                match dev.power_usage() {
                    Ok(mw) => Some(mw as f32 / 1000.0),
                    Err(e) => {
                        state.power_ok = !is_permanent(&e);
                        None
                    }
                }
            } else {
                None
            };

            let procs = read_device_procs(&dev, state);
            let host_util = procs.util.as_ref().map(|m| {
                m.iter()
                    .filter(|(pid, _)| is_host_pid(**pid))
                    .map(|(_, (sm, _))| *sm)
                    .collect::<Vec<_>>()
            });
            let host_vram = procs.vram.as_ref().map(|m| {
                m.iter()
                    .filter(|(pid, _)| is_host_pid(**pid))
                    .map(|(_, v)| *v)
                    .collect::<Vec<_>>()
            });
            let vram_used = mem.as_ref().map(|m| m.used);
            out.devices.push(GpuStats {
                name: state.name.clone(),
                util_pct: util,
                vram_used_bytes: vram_used,
                vram_total_bytes: mem.as_ref().map(|m| m.total),
                temp_c,
                power_watts,
                unattributed_util_pct: super::unattributed_util(util, host_util),
                unattributed_vram_bytes: super::unattributed_vram(vram_used, host_vram),
            });
            merge_procs(&mut out.processes, procs);
        }
        out
    }
}

fn drives_display(dev: &nvml_wrapper::Device<'_>) -> bool {
    dev.is_display_active().unwrap_or(false) || dev.is_display_connected().unwrap_or(false)
}

/// Errors that will not go away by asking again.
fn is_permanent(e: &NvmlError) -> bool {
    matches!(
        e,
        NvmlError::NotSupported | NvmlError::FunctionNotFound | NvmlError::NoPermission
    )
}

fn read_device_procs(dev: &nvml_wrapper::Device<'_>, state: &mut DeviceState) -> DeviceProcs {
    let mut procs = DeviceProcs::default();

    if state.proc_util_ok {
        match dev.process_utilization_stats(state.last_seen_ts) {
            Ok(samples) => {
                procs.util = Some(average_samples(
                    samples
                        .iter()
                        .map(|s| (s.pid, s.timestamp, s.sm_util, s.enc_util, s.dec_util)),
                    &mut state.last_seen_ts,
                ));
            }
            // No process was sampled since the last call: all idle.
            Err(NvmlError::NotFound) => procs.util = Some(HashMap::new()),
            Err(e) => {
                if is_permanent(&e) {
                    tracing::debug!("NVML per-process utilization disabled: {e}");
                    state.proc_util_ok = false;
                }
            }
        }
    }

    // `_v3` entry points (driver R510+); older drivers just lose per-process VRAM.
    let compute = list_procs(&mut state.compute_ok, || dev.running_compute_processes());
    let graphics = list_procs(&mut state.graphics_ok, || dev.running_graphics_processes());
    if compute.is_some() || graphics.is_some() {
        procs.vram = Some(merge_vram(
            compute
                .into_iter()
                .flatten()
                .chain(graphics.into_iter().flatten()),
        ));
    }
    procs
}

fn list_procs(
    ok: &mut bool,
    query: impl FnOnce() -> Result<Vec<ProcessInfo>, NvmlError>,
) -> Option<Vec<ProcessInfo>> {
    if !*ok {
        return None;
    }
    match query() {
        Ok(v) => {
            // Under Windows WDDM every entry reports memory as unavailable;
            // the lists then carry nothing per-process utilization lacks, so
            // stop paying for them.
            if !v.is_empty()
                && v.iter()
                    .all(|p| p.used_gpu_memory == UsedGpuMemory::Unavailable)
            {
                tracing::debug!(
                    "NVML per-process memory unavailable (WDDM); list queries disabled"
                );
                *ok = false;
            }
            Some(v)
        }
        Err(e) => {
            if is_permanent(&e) {
                *ok = false;
            }
            None
        }
    }
}

/// pid -> VRAM over the compute and graphics lists. A process present in both
/// lists reports the same allocation twice, so the larger value is kept.
fn merge_vram(list: impl Iterator<Item = ProcessInfo>) -> HashMap<u32, Option<u64>> {
    let mut out: HashMap<u32, Option<u64>> = HashMap::new();
    for p in list {
        let v = match p.used_gpu_memory {
            UsedGpuMemory::Used(b) => Some(b),
            UsedGpuMemory::Unavailable => None,
        };
        out.entry(p.pid)
            .and_modify(|cur| *cur = max_opt(*cur, v))
            .or_insert(v);
    }
    out
}

fn max_opt(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (x, None) => x,
        (None, y) => y,
    }
}

/// Average NVML utilization samples per PID and advance `last_seen_ts`.
/// Each item is `(pid, timestamp, sm, enc, dec)`. Returns pid ->
/// (mean SM %, mean of max(SM, enc, dec) %).
fn average_samples(
    samples: impl Iterator<Item = (u32, u64, u32, u32, u32)>,
    last_seen_ts: &mut u64,
) -> HashMap<u32, (f32, f32)> {
    let mut acc: HashMap<u32, (f32, f32, u32)> = HashMap::new();
    let since = *last_seen_ts;
    for (pid, ts, sm, enc, dec) in samples {
        // NVML returns samples newer than `since`; guard against drivers that
        // hand back older buffered ones as well.
        if since != 0 && ts <= since {
            continue;
        }
        *last_seen_ts = (*last_seen_ts).max(ts);
        let e = acc.entry(pid).or_default();
        e.0 += sm.min(100) as f32;
        e.1 += sm.max(enc).max(dec).min(100) as f32;
        e.2 += 1;
    }
    acc.into_iter()
        .map(|(pid, (sm, shown, n))| (pid, (sm / n as f32, shown / n as f32)))
        .collect()
}

/// Fold one device's processes into the cross-device map.
fn merge_procs(out: &mut HashMap<u32, ProcGpu>, procs: DeviceProcs) {
    let mut pids: Vec<u32> = Vec::new();
    if let Some(u) = &procs.util {
        pids.extend(u.keys());
    }
    if let Some(v) = &procs.vram {
        pids.extend(v.keys());
    }
    pids.sort_unstable();
    pids.dedup();
    for pid in pids {
        // A process holding a context but absent from the utilization samples
        // was idle during the window: 0%, not unknown.
        let util = procs
            .util
            .as_ref()
            .map(|u| u.get(&pid).map(|(_, shown)| *shown).unwrap_or(0.0));
        let vram = procs
            .vram
            .as_ref()
            .and_then(|v| v.get(&pid).copied().flatten());
        let e = out.entry(pid).or_default();
        e.util_pct = match (e.util_pct, util) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        e.vram_bytes = match (e.vram_bytes, vram) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            (a, b) => a.or(b),
        };
    }
}

/// Whether `pid` names a live process on this host.
pub fn pid_exists(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(windows)]
    {
        win_pid_exists(pid)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = pid;
        true
    }
}

#[cfg(windows)]
fn win_pid_exists(pid: u32) -> bool {
    use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED};
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    if pid == 0 {
        return false;
    }
    // SAFETY: plain handle query; the handle is closed right away.
    match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(h) => {
            let _ = unsafe { CloseHandle(h) };
            true
        }
        // Protected processes exist but refuse even limited access.
        Err(e) => e.code() == ERROR_ACCESS_DENIED.to_hresult(),
    }
}

/// Load NVML. On Windows only from absolute, administrator-owned locations:
/// a bare `nvml.dll` would be searched for along PATH, so on a machine without
/// the NVIDIA driver any user-writable PATH directory could supply a DLL to
/// the agent, which runs as SYSTEM.
fn load() -> Result<nvml_wrapper::Nvml, NvmlError> {
    #[cfg(windows)]
    {
        let windir = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let pf = std::env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into());
        let candidates = [
            std::path::Path::new(&windir).join(r"System32\nvml.dll"),
            std::path::Path::new(&pf).join(r"NVIDIA Corporation\NVSMI\nvml.dll"),
        ];
        match candidates.iter().find(|p| p.is_file()) {
            Some(path) => nvml_wrapper::Nvml::builder()
                .lib_path(path.as_os_str())
                .init(),
            None => Err(NvmlError::LibraryNotFound),
        }
    }
    #[cfg(not(windows))]
    {
        nvml_wrapper::Nvml::init()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_are_averaged_per_pid_and_timestamp_advances() {
        let mut ts = 0;
        let m = average_samples(
            [
                (10, 100, 50, 0, 0),
                (10, 200, 30, 80, 0),
                (20, 150, 5, 0, 0),
            ]
            .into_iter(),
            &mut ts,
        );
        assert_eq!(ts, 200);
        assert_eq!(m[&10], (40.0, 65.0));
        assert_eq!(m[&20], (5.0, 5.0));
    }

    #[test]
    fn stale_samples_are_ignored() {
        let mut ts = 150;
        let m = average_samples(
            [(10, 100, 99, 0, 0), (10, 160, 10, 0, 0)].into_iter(),
            &mut ts,
        );
        assert_eq!(m[&10], (10.0, 10.0));
        assert_eq!(ts, 160);
    }

    #[test]
    fn idle_context_holders_get_zero_and_vram_merges() {
        let mut out = HashMap::new();
        let mut util = HashMap::new();
        util.insert(1, (30.0, 30.0));
        let mut vram = HashMap::new();
        vram.insert(1, Some(100));
        vram.insert(2, None);
        merge_procs(
            &mut out,
            DeviceProcs {
                util: Some(util),
                vram: Some(vram),
            },
        );
        assert_eq!(
            out[&1],
            ProcGpu {
                util_pct: Some(30.0),
                vram_bytes: Some(100)
            }
        );
        assert_eq!(
            out[&2],
            ProcGpu {
                util_pct: Some(0.0),
                vram_bytes: None
            }
        );
        // Second device: per-process utilization unsupported, VRAM known.
        let mut vram = HashMap::new();
        vram.insert(1, Some(50));
        merge_procs(
            &mut out,
            DeviceProcs {
                util: None,
                vram: Some(vram),
            },
        );
        assert_eq!(
            out[&1],
            ProcGpu {
                util_pct: Some(30.0),
                vram_bytes: Some(150)
            }
        );
    }

    #[test]
    fn try_load_does_not_panic() {
        // Works with or without an NVIDIA driver; a second call is cheap.
        let first = Nvml::try_load().is_some();
        if !first {
            assert!(Nvml::try_load().is_none());
        }
    }

    #[test]
    fn own_pid_exists() {
        assert!(pid_exists(std::process::id()));
    }
}
