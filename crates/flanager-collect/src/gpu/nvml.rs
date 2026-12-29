//! NVIDIA GPUs through NVML (`nvml.dll` / `libnvidia-ml.so`), loaded at
//! runtime with `nvml-wrapper`.
//!
//! [`Nvml`] itself only runs inside the worker process (see
//! [`super::worker`]): the library can crash its host while the driver is
//! being replaced. The parent gets plain [`RawDevice`] readings and applies
//! the attribution rule with [`attribute`].
//!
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
use std::sync::Arc;
use std::time::Duration;

use flanager_proto::types::{GpuEngine, GpuExtra, GpuStats};
use nvml_wrapper::enum_wrappers::device::{Clock, TemperatureSensor};
use nvml_wrapper::enums::device::UsedGpuMemory;
use nvml_wrapper::error::NvmlError;
use nvml_wrapper::struct_wrappers::device::ProcessInfo;
use serde::{Deserialize, Serialize};

use crate::device::{DeviceThread, Reader, Request};

/// Longest wait for a card to open, or for the answer of a single one. No
/// shorter than what the parent waits for a reply.
const OPEN_WAIT: Duration = Duration::from_secs(5);
/// Longest wait for each of several cards. A waking one takes a second or two.
const DEVICE_WAIT: Duration = Duration::from_secs(2);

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

/// The NVIDIA cards that may be opened, because they are not powered down.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Awake {
    /// Nothing is known about the cards here, or none ever sleeps.
    #[cfg_attr(windows, allow(dead_code))]
    All,
    /// These `cards` of the `of` present, numbered by PCI address like NVML
    /// does. Its documentation does not promise that order, so a card is still
    /// recognized by the address NVML reports.
    Only { of: usize, cards: Vec<usize> },
}

impl Awake {
    pub fn any(&self) -> bool {
        !matches!(self, Self::Only { cards, .. } if cards.is_empty())
    }

    /// Whether all of `other` are in here.
    pub fn covers(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::All, _) => true,
            (Self::Only { of, cards }, Self::Only { of: n, cards: c }) => {
                of == n && c.iter().all(|i| cards.contains(i))
            }
            (Self::Only { .. }, Self::All) => false,
        }
    }

    /// The device indices to open when NVML counts `count`.
    fn indices(&self, count: u32) -> Vec<u32> {
        match self {
            Self::Only { of, cards } if *of == count as usize => {
                cards.iter().map(|&i| i as u32).collect()
            }
            // NVML sees other cards than the system: no telling which is
            // which.
            _ => (0..count).collect(),
        }
    }
}

/// What identifies a device, read once when NVML loads.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub name: String,
    /// PCI bus id as NVML reports it (`00000000:01:00.0`).
    pub bus_id: Option<String>,
    /// What 100% means in Windows' own power reading. Not read elsewhere.
    pub power_limit_watts: Option<f32>,
}

/// The cheap background reading of one device.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Quick {
    pub util_pct: Option<f32>,
    /// Dedicated memory `(used, total)`.
    pub memory: Option<(u64, u64)>,
    /// A program has the device open for compute alone. Windows only, where
    /// the system cannot be relied on to show its load.
    pub compute: bool,
}

/// One device's full reading, before attribution.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct RawDevice {
    pub(super) stats: GpuStats,
    /// `stats` leaves its own out when it is sent to the parent.
    pub(super) extra: GpuExtra,
    procs: DeviceProcs,
    /// A program has the device open for compute alone.
    pub(super) compute: bool,
}

impl From<RawDevice> for Quick {
    fn from(d: RawDevice) -> Self {
        Self {
            util_pct: d.stats.util_pct,
            memory: d.stats.vram_used_bytes.zip(d.stats.vram_total_bytes),
            compute: d.compute,
        }
    }
}

impl RawDevice {
    /// A device that has not been read yet.
    pub(super) fn unread(info: &DeviceInfo) -> Self {
        Self {
            stats: GpuStats {
                name: info.name.clone(),
                ..Default::default()
            },
            extra: GpuExtra::default(),
            procs: DeviceProcs::default(),
            compute: false,
        }
    }

    /// There is no reading in it.
    pub(super) fn is_silent(&self) -> bool {
        self.stats.util_pct.is_none() && self.stats.vram_used_bytes.is_none()
    }

    /// A device that is powered down: no load, and nothing else is known.
    pub(super) fn idle(&mut self) {
        *self = Self {
            stats: GpuStats {
                name: std::mem::take(&mut self.stats.name),
                util_pct: Some(0.0),
                ..Default::default()
            },
            ..Default::default()
        };
    }

    pub(super) fn with_quick(&self, q: Quick) -> Self {
        let mut new = self.clone();
        new.compute = q.compute;
        new.stats.util_pct = q.util_pct;
        new.stats.vram_used_bytes = q.memory.map(|m| m.0);
        new.stats.vram_total_bytes = q.memory.map(|m| m.1);
        new
    }

    /// `(pid, utilization)` of the processes seen using the device.
    pub(super) fn process_load(&self) -> impl Iterator<Item = (u32, f32)> {
        self.procs
            .util
            .iter()
            .flatten()
            .map(|(pid, (_, shown))| (*pid, *shown))
    }

    /// Whether the load and memory of every process on the device are known.
    pub(super) fn processes_known(&self) -> bool {
        let vram = self.procs.vram.as_ref();
        self.procs.util.is_some() && vram.is_some_and(|v| v.values().all(Option::is_some))
    }

    /// `(pid, bytes)` of the processes with memory on the device.
    pub(super) fn process_vram(&self) -> impl Iterator<Item = (u32, u64)> {
        let known = self.procs.vram.iter().flatten();
        known.filter_map(|(pid, bytes)| Some((*pid, (*bytes)?)))
    }
}

/// Every device that was asked failed in a way that is not "unsupported":
/// the driver under this NVML instance is gone or was replaced.
#[derive(Debug)]
pub(super) struct DriverLost;

/// One device's per-process view, before merging across devices.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct DeviceProcs {
    /// pid -> (SM utilization used for attribution, displayed utilization).
    util: Option<HashMap<u32, (f32, f32)>>,
    /// pid -> VRAM; `None` when neither running-process list was readable.
    vram: Option<HashMap<u32, Option<u64>>>,
}

/// What one device can do, and how far its process samples have been read.
struct DeviceState {
    /// Newest `nvmlDeviceGetProcessUtilization` sample timestamp seen.
    last_seen_ts: u64,
    proc_util_ok: bool,
    compute_ok: bool,
    graphics_ok: bool,
    temp_ok: bool,
    power_ok: bool,
    fan_ok: bool,
    video_ok: bool,
    limit_ok: bool,
    clocks_ok: bool,
}

#[derive(Clone, Copy)]
enum Want {
    Open,
    Quick,
    Full,
}

/// A request to the thread of one device.
struct Call {
    nvml: Arc<nvml_wrapper::Nvml>,
    /// NVML's own number.
    index: u32,
    want: Want,
}

impl Request for Call {
    fn kind(&self) -> u8 {
        self.want as u8
    }
}

/// What a device answers; nothing in it when it fails.
#[derive(Default)]
struct Answer {
    info: Option<DeviceInfo>,
    raw: RawDevice,
    alive: bool,
}

fn open_device() -> Reader<Call, Answer> {
    let mut state = DeviceState {
        last_seen_ts: 0,
        proc_util_ok: true,
        compute_ok: true,
        graphics_ok: true,
        temp_ok: true,
        power_ok: true,
        fan_ok: true,
        video_ok: true,
        limit_ok: true,
        clocks_ok: true,
    };
    Box::new(move |call| {
        let Ok(dev) = call.nvml.device_by_index(call.index) else {
            return Answer::default();
        };
        match call.want {
            Want::Open => Answer {
                info: describe(&dev, call.index),
                ..Default::default()
            },
            Want::Quick => read_quick(&dev),
            Want::Full => read_full(&dev, &mut state),
        }
    })
}

/// `None` while the driver cannot tell which card this is.
fn describe(dev: &nvml_wrapper::Device<'_>, index: u32) -> Option<DeviceInfo> {
    let pci = dev.pci_info();
    if !answers(&pci) {
        return None;
    }
    Some(DeviceInfo {
        name: dev.name().unwrap_or_else(|_| format!("NVIDIA GPU {index}")),
        bus_id: pci.ok().map(|p| p.bus_id),
        power_limit_watts: if cfg!(windows) {
            power_limit(dev)
        } else {
            None
        },
    })
}

fn read_quick(dev: &nvml_wrapper::Device<'_>) -> Answer {
    let util = dev.utilization_rates();
    let mem = dev.memory_info();
    let mut out = Answer {
        alive: answers(&util) || answers(&mem),
        ..Default::default()
    };
    out.raw.stats.util_pct = util.ok().map(|u| u.gpu as f32);
    if let Ok(m) = mem {
        out.raw.stats.vram_used_bytes = Some(m.used);
        out.raw.stats.vram_total_bytes = Some(m.total);
    }
    out.raw.compute = cfg!(windows)
        && compute_only(
            dev.running_compute_processes().ok().as_deref(),
            dev.running_graphics_processes().ok().as_deref(),
        );
    out
}

fn read_full(dev: &nvml_wrapper::Device<'_>, state: &mut DeviceState) -> Answer {
    let util = dev.utilization_rates();
    let mem = dev.memory_info();
    let mut out = Answer {
        alive: answers(&util) || answers(&mem),
        ..Default::default()
    };
    let stats = &mut out.raw.stats;
    stats.util_pct = util.ok().map(|u| u.gpu as f32);
    if let Ok(m) = mem {
        stats.vram_used_bytes = Some(m.used);
        stats.vram_total_bytes = Some(m.total);
    }
    if state.temp_ok {
        match dev.temperature(TemperatureSensor::Gpu) {
            Ok(t) => stats.temp_c = Some(t as f32),
            Err(e) => state.temp_ok = !is_permanent(&e),
        }
    }
    if state.power_ok {
        match dev.power_usage() {
            Ok(mw) => stats.power_watts = Some(mw as f32 / 1000.0),
            Err(e) => state.power_ok = !is_permanent(&e),
        }
    }
    let extra = &mut out.raw.extra;
    // A laptop's card has no fan of its own to report.
    if state.fan_ok {
        match dev.fan_speed(0) {
            Ok(pct) => extra.fan_pct = Some(pct.min(100) as f32),
            Err(e) => state.fan_ok = !is_permanent(&e),
        }
    }
    if state.limit_ok {
        match dev.enforced_power_limit() {
            Ok(mw) => extra.power_limit_watts = (mw > 0).then_some(mw as f32 / 1000.0),
            Err(e) => state.limit_ok = !is_permanent(&e),
        }
    }
    if state.clocks_ok {
        let clocks = (
            dev.clock_info(Clock::Graphics),
            dev.clock_info(Clock::Memory),
        );
        if let (Err(a), Err(b)) = &clocks {
            state.clocks_ok = !(is_permanent(a) && is_permanent(b));
        }
        let mhz = |r: Result<u32, NvmlError>| r.ok().filter(|v| *v > 0).map(|v| v as f32);
        extra.core_mhz = mhz(clocks.0);
        extra.mem_mhz = mhz(clocks.1);
    }
    // NVML counts 3D and compute as one, and the video engines apart.
    if let Some(pct) = stats.util_pct {
        extra.engines.add(GpuEngine::Render, pct);
    }
    if state.video_ok {
        let video = (dev.decoder_utilization(), dev.encoder_utilization());
        if let (Err(a), Err(b)) = &video {
            state.video_ok = !(is_permanent(a) && is_permanent(b));
        }
        if let Ok(v) = video.0 {
            extra.engines.add(GpuEngine::Decode, v.utilization as f32);
        }
        if let Ok(v) = video.1 {
            extra.engines.add(GpuEngine::Encode, v.utilization as f32);
        }
    }
    (out.raw.procs, out.raw.compute) = read_device_procs(dev, state);
    out
}

struct Device {
    index: u32,
    info: DeviceInfo,
    /// Of its own, so that a card which hangs does not hold up the others.
    reader: DeviceThread<Call, Answer>,
}

pub(super) struct Nvml {
    nvml: Arc<nvml_wrapper::Nvml>,
    devices: Vec<Device>,
    /// A card could not be opened.
    pub incomplete: bool,
}

impl Nvml {
    /// Load NVML and open the cards that are `awake` (which wakes a card, but
    /// none other), or say why there is nothing to read.
    pub fn load(awake: &Awake) -> Result<Self, String> {
        let nvml = Arc::new(load().map_err(|e| e.to_string())?);
        let count = nvml.device_count().map_err(|e| e.to_string())?;
        let indices = awake.indices(count);
        let devices: Vec<Device> = indices
            .iter()
            .filter_map(|&index| {
                let mut reader = DeviceThread::new("gpu-device", open_device);
                let call = Call {
                    nvml: nvml.clone(),
                    index,
                    want: Want::Open,
                };
                Some(Device {
                    index,
                    info: reader.ask(call, OPEN_WAIT)?.info?,
                    reader,
                })
            })
            .collect();
        if devices.is_empty() {
            return Err("NVML opens no device".into());
        }
        Ok(Self {
            nvml,
            incomplete: devices.len() < indices.len(),
            devices,
        })
    }

    /// The open devices in NVML index order. Requests number them like this.
    pub fn devices(&self) -> Vec<DeviceInfo> {
        self.devices.iter().map(|d| d.info.clone()).collect()
    }

    /// Utilization and memory of the listed devices: two cheap calls each.
    pub fn quick(&mut self, indices: &[usize]) -> Result<Vec<Quick>, DriverLost> {
        let raw = self.ask(indices, Want::Quick)?;
        Ok(raw.into_iter().map(Quick::from).collect())
    }

    /// Sample every device, leaving those marked `true` in `asleep` untouched
    /// (querying would wake them): they are reported idle with no other
    /// readings.
    pub fn sample(&mut self, asleep: &[bool]) -> Result<Vec<RawDevice>, DriverLost> {
        let awake: Vec<usize> = (0..self.devices.len())
            .filter(|&i| !asleep.get(i).copied().unwrap_or(false))
            .collect();
        let mut out: Vec<RawDevice> = self
            .devices
            .iter()
            .map(|d| {
                let mut raw = RawDevice::unread(&d.info);
                raw.idle();
                raw
            })
            .collect();
        for (&i, raw) in awake.iter().zip(self.ask(&awake, Want::Full)?) {
            out[i] = raw;
        }
        Ok(out)
    }

    /// Ask these devices. One that does not answer in time has no readings;
    /// if none of them does, the driver is lost.
    fn ask(&mut self, indices: &[usize], want: Want) -> Result<Vec<RawDevice>, DriverLost> {
        // Alone it holds up nobody, and the parent decides how long to wait.
        let wait = if indices.len() > 1 {
            DEVICE_WAIT
        } else {
            OPEN_WAIT
        };
        let mut health = Health::default();
        let mut out = Vec::with_capacity(indices.len());
        for &i in indices {
            let Some(d) = self.devices.get_mut(i) else {
                health.add(false);
                out.push(RawDevice::default());
                continue;
            };
            let call = Call {
                nvml: self.nvml.clone(),
                index: d.index,
                want,
            };
            let answer = d.reader.ask(call, wait).unwrap_or_default();
            health.add(answer.alive);
            let mut raw = answer.raw;
            raw.stats.name = d.info.name.clone();
            out.push(raw);
        }
        health.check(out)
    }
}

/// Whether any of the devices asked still answers.
#[derive(Default)]
struct Health {
    asked: usize,
    alive: usize,
}

impl Health {
    fn add(&mut self, alive: bool) {
        self.asked += 1;
        self.alive += alive as usize;
    }

    fn check<T>(self, value: T) -> Result<T, DriverLost> {
        if self.asked > 0 && self.alive == 0 {
            Err(DriverLost)
        } else {
            Ok(value)
        }
    }
}

/// A reading, or an honest "this device cannot do that".
fn answers<T>(r: &Result<T, NvmlError>) -> bool {
    r.as_ref().err().is_none_or(is_permanent)
}

/// Apply the attribution rule. `is_host_pid` decides which PIDs are verified
/// native host processes (callers know, for example, that a PID is a WSL or
/// VM worker).
pub(super) fn attribute(raw: Vec<RawDevice>, is_host_pid: &dyn Fn(u32) -> bool) -> NvmlSample {
    let mut out = NvmlSample::default();
    for RawDevice {
        mut stats,
        extra,
        procs,
        ..
    } in raw
    {
        stats.extra = extra;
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
        stats.unattributed_util_pct = super::unattributed_util(stats.util_pct, host_util);
        stats.unattributed_vram_bytes = super::unattributed_vram(stats.vram_used_bytes, host_vram);
        out.devices.push(stats);
        merge_procs(&mut out.processes, procs);
    }
    out
}

/// The board's rated power. Where the driver does not tell (some laptops),
/// the limit in force is the closest there is.
fn power_limit(dev: &nvml_wrapper::Device<'_>) -> Option<f32> {
    let mw = dev
        .power_management_limit_default()
        .or_else(|_| dev.enforced_power_limit())
        .ok()?;
    (mw > 0).then_some(mw as f32 / 1000.0)
}

/// Errors that will not go away by asking again.
fn is_permanent(e: &NvmlError) -> bool {
    matches!(
        e,
        NvmlError::NotSupported | NvmlError::FunctionNotFound | NvmlError::NoPermission
    )
}

/// Whether a process is listed for compute but not for graphics. Windows
/// lists ordinary graphics programs as both.
fn compute_only(compute: Option<&[ProcessInfo]>, graphics: Option<&[ProcessInfo]>) -> bool {
    let (Some(compute), Some(graphics)) = (compute, graphics) else {
        return false;
    };
    compute
        .iter()
        .any(|c| graphics.iter().all(|g| g.pid != c.pid))
}

/// The processes, and whether any of them uses the device for compute alone.
fn read_device_procs(
    dev: &nvml_wrapper::Device<'_>,
    state: &mut DeviceState,
) -> (DeviceProcs, bool) {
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
    let compute_only = compute_only(compute.as_deref(), graphics.as_deref());
    if compute.is_some() || graphics.is_some() {
        procs.vram = Some(merge_vram(
            compute
                .into_iter()
                .flatten()
                .chain(graphics.into_iter().flatten()),
        ));
    }
    (procs, compute_only)
}

fn list_procs(
    ok: &mut bool,
    query: impl FnOnce() -> Result<Vec<ProcessInfo>, NvmlError>,
) -> Option<Vec<ProcessInfo>> {
    if !*ok {
        return None;
    }
    match query() {
        // Under Windows WDDM no entry tells its memory, but the lists are
        // still needed to recognize compute programs.
        Ok(v) => Some(v),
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

/// Load NVML. On Windows only from absolute, administrator-owned locations:
/// a bare `nvml.dll` would be searched for along PATH, so on a machine without
/// the NVIDIA driver any user-writable PATH directory could supply a DLL to
/// the agent, which runs as SYSTEM.
fn load() -> Result<nvml_wrapper::Nvml, NvmlError> {
    #[cfg(windows)]
    {
        match library_path() {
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

#[cfg(windows)]
fn library_path() -> Option<std::path::PathBuf> {
    let windir = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let pf = std::env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into());
    [
        std::path::Path::new(&windir).join(r"System32\nvml.dll"),
        std::path::Path::new(&pf).join(r"NVIDIA Corporation\NVSMI\nvml.dll"),
    ]
    .into_iter()
    .find(|p| p.is_file())
}

/// A fingerprint of the installed NVIDIA driver, or `None` without one. It
/// changes when the driver is installed, replaced or removed, and reading it
/// touches neither NVML nor a device.
pub(super) fn driver_id() -> Option<String> {
    #[cfg(windows)]
    {
        let path = library_path()?;
        let meta = path.metadata().ok()?;
        Some(format!(
            "{path:?} {} {:?}",
            meta.len(),
            meta.modified().ok()
        ))
    }
    #[cfg(not(windows))]
    {
        let proc = std::path::Path::new("/proc/driver/nvidia");
        if let Ok(version) = std::fs::read_to_string(proc.join("version")) {
            let mut gpus: Vec<_> = std::fs::read_dir(proc.join("gpus"))
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.file_name())
                .collect();
            gpus.sort();
            return Some(format!("{version} {gpus:?}"));
        }
        // WSL2 has the library, but the driver is on the Windows side.
        std::path::Path::new("/dev/dxg")
            .exists()
            .then(|| "wsl".to_owned())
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
    fn attribution_uses_the_callers_view_of_host_pids() {
        let raw = RawDevice {
            stats: GpuStats {
                util_pct: Some(90.0),
                vram_used_bytes: Some(1000),
                ..Default::default()
            },
            procs: DeviceProcs {
                util: Some([(1, (20.0, 25.0)), (2, (60.0, 60.0))].into()),
                vram: Some([(1, Some(300)), (2, Some(500))].into()),
            },
            extra: GpuExtra {
                fan_pct: Some(35.0),
                ..Default::default()
            },
            compute: false,
        };
        // PID 2 is a VM worker: listed, but its load stays unattributed.
        let s = attribute(vec![raw], &|pid| pid == 1);
        assert_eq!(s.devices[0].unattributed_util_pct, Some(70.0));
        assert_eq!(s.devices[0].unattributed_vram_bytes, Some(700));
        // What does not travel inside the readings is put back into them.
        assert_eq!(s.devices[0].extra.fan_pct, Some(35.0));
        assert_eq!(s.processes[&1].util_pct, Some(25.0));
        assert_eq!(s.processes[&2].vram_bytes, Some(500));
    }

    #[test]
    fn compute_programs_are_recognized_every_time() {
        // What Windows answers: no memory for any process.
        let list = |pids: &[u32]| {
            let of = |&pid| ProcessInfo {
                pid,
                used_gpu_memory: UsedGpuMemory::Unavailable,
                gpu_instance_id: None,
                compute_instance_id: None,
            };
            Ok(pids.iter().map(of).collect::<Vec<_>>())
        };
        let mut ok = true;
        for _ in 0..2 {
            let compute = list_procs(&mut ok, || list(&[1, 2]));
            let graphics = list_procs(&mut ok, || list(&[1]));
            assert!(compute_only(compute.as_deref(), graphics.as_deref()));
        }
    }

    #[test]
    fn only_cards_that_are_awake_are_opened() {
        let only = |of, cards: &[usize]| Awake::Only {
            of,
            cards: cards.to_vec(),
        };
        assert_eq!(only(3, &[0, 2]).indices(3), [0, 2]);
        assert_eq!(only(2, &[1]).indices(3), [0, 1, 2], "cannot tell which");
        assert_eq!(Awake::All.indices(2), [0, 1]);
        assert!(!only(1, &[]).any() && Awake::All.any());
        assert!(only(3, &[0, 2]).covers(&only(3, &[2])));
        assert!(!only(3, &[0]).covers(&only(3, &[2])));
        assert!(!only(3, &[0]).covers(&only(2, &[0])), "a card was added");
    }

    #[test]
    fn driver_is_lost_only_when_no_device_answers() {
        let run = |alive: &[bool]| {
            let mut h = Health::default();
            alive.iter().for_each(|a| h.add(*a));
            h.check(()).is_ok()
        };
        assert!(run(&[]), "all asleep");
        assert!(run(&[false, true]));
        assert!(!run(&[false, false]));
        assert!(answers::<()>(&Err(NvmlError::NotSupported)));
        assert!(!answers::<()>(&Err(NvmlError::GpuLost)));
    }
}
