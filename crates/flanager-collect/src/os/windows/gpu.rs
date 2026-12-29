//! Vendor-neutral GPU data on Windows: DXGI adapter names and the WDDM PDH
//! counters (`GPU Engine`, `GPU Process Memory`, `GPU Adapter Memory`).
//!
//! PDH instance names carry the process ID and the adapter LUID, e.g.
//! `pid_1234_luid_0x00000000_0x0000D1F2_phys_0_eng_3_engtype_VideoDecode`.
//! LUIDs are joined with `IDXGIAdapter1::GetDesc1` to name each adapter.
//!
//! GPU memory: for discrete GPUs, dedicated VRAM, used from `GPU Adapter
//! Memory` and capacity from DXGI `DedicatedVideoMemory`. Integrated GPUs
//! (DXCore `IsIntegrated`) have no VRAM of their own; for them, as in Task
//! Manager's "GPU memory", the firmware carve-out and the shared system
//! memory are added up (`Dedicated Usage` + `Shared Usage`, capacity
//! `DedicatedVideoMemory` + `SharedSystemMemory`), and the same applies to
//! their per-process figures.
//!
//! Utilization follows Task Manager: per adapter and engine type, engine
//! utilizations are summed; a process's (or device's) utilization is the
//! maximum over engine types, capped at 100.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1,
};

use flanager_proto::{GpuEngine, GpuEngines};

use super::pdh::{self, Counter, Query};

/// Vendor and device ID of the Microsoft Basic Render Driver, which Windows
/// does not always flag as software.
const BASIC_RENDER: (u32, u32) = (0x1414, 0x8C);
const ADAPTER_CHECK: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct Adapter {
    pub luid: u64,
    pub name: String,
    pub nvidia: bool,
    pub dedicated_bytes: u64,
    /// System memory the adapter may borrow (DXGI `SharedSystemMemory`).
    pub shared_bytes: u64,
    /// From DXCore; `None` when it is unavailable (before Windows 10 2004)
    /// or does not list the adapter.
    pub integrated: Option<bool>,
}

impl Adapter {
    pub fn is_integrated(&self) -> bool {
        self.integrated == Some(true)
    }

    /// GPU memory capacity: dedicated VRAM for discrete GPUs, carve-out plus
    /// shared system memory for integrated ones; `None` when neither is
    /// reported.
    pub fn memory_capacity(&self) -> Option<u64> {
        let total = if self.is_integrated() {
            self.dedicated_bytes.saturating_add(self.shared_bytes)
        } else {
            self.dedicated_bytes
        };
        (total > 0).then_some(total)
    }

    /// GPU memory `(used, total)` from the adapter's PDH reading (which, for
    /// integrated adapters, includes shared memory; see [`PdhGpu::new`]), or
    /// `(None, None)` when the capacity is unknown.
    pub fn vram(&self, pdh: Option<&PdhGpuSample>) -> (Option<u64>, Option<u64>) {
        match self.memory_capacity() {
            Some(total) => (
                pdh.and_then(|p| p.adapter_vram.get(&self.luid).copied()),
                Some(total),
            ),
            None => (None, None),
        }
    }
}

const VENDOR_NVIDIA: u32 = 0x10de;

/// Hardware adapters (software rasterizers such as Microsoft Basic Render
/// Driver are skipped), deduplicated by LUID.
pub fn enum_adapters() -> Vec<Adapter> {
    let integrated = integrated_by_luid();
    let mut out: Vec<Adapter> = Vec::new();
    // SAFETY: COM-free DXGI factory; interfaces are released on drop.
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return out;
        };
        let mut i = 0;
        while let Ok(adapter) = factory.EnumAdapters1(i) {
            i += 1;
            let Ok(d) = adapter.GetDesc1() else { continue };
            if d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0
                || (d.VendorId, d.DeviceId) == BASIC_RENDER
            {
                continue;
            }
            let luid = luid_u64(d.AdapterLuid.HighPart as u32, d.AdapterLuid.LowPart);
            if out.iter().any(|a| a.luid == luid) {
                continue;
            }
            let len = d
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(d.Description.len());
            out.push(Adapter {
                luid,
                name: String::from_utf16_lossy(&d.Description[..len])
                    .trim()
                    .to_string(),
                nvidia: d.VendorId == VENDOR_NVIDIA,
                dedicated_bytes: d.DedicatedVideoMemory as u64,
                shared_bytes: d.SharedSystemMemory as u64,
                integrated: integrated.get(&luid).copied(),
            });
        }
    }
    out
}

/// Notices adapters that appear, disappear or restart (a driver update gives
/// them new LUIDs) without enumerating them on every sample.
#[derive(Default)]
pub struct AdapterWatch {
    factory: Option<IDXGIFactory1>,
    checked: Option<Instant>,
}

impl AdapterWatch {
    /// Whether the adapters changed since the last call that said so.
    /// Checked every few seconds; touches no device.
    pub fn changed(&mut self, now: Instant) -> bool {
        if self.checked.is_some_and(|t| now < t + ADAPTER_CHECK) {
            return false;
        }
        let first = self.checked.replace(now).is_none();
        // SAFETY: plain calls on an owned factory.
        unsafe {
            if self.factory.as_ref().is_some_and(|f| f.IsCurrent().into()) {
                return false;
            }
            self.factory = CreateDXGIFactory1().ok();
            !first
        }
    }
}

/// Adapter LUID -> integrated, from DXCore. `dxcore.dll` is loaded at run
/// time so the agent still starts on Windows builds without it; there (and
/// on any failure) the map is empty. Enumeration does not create a device,
/// so a powered-down GPU stays asleep.
fn integrated_by_luid() -> HashMap<u64, bool> {
    use std::ffi::c_void;
    use windows::Win32::Foundation::LUID;
    use windows::Win32::Graphics::DXCore::{
        DXCORE_ADAPTER_ATTRIBUTE_D3D11_GRAPHICS, DXCORE_ADAPTER_ATTRIBUTE_D3D12_CORE_COMPUTE,
        DXCORE_ADAPTER_ATTRIBUTE_D3D12_GRAPHICS, DXCoreAdapterProperty, IDXCoreAdapter,
        IDXCoreAdapterFactory, IDXCoreAdapterList, InstanceLuid, IsIntegrated,
    };
    use windows::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    use windows::core::{GUID, HRESULT, Interface, s, w};

    type CreateFactory = unsafe extern "system" fn(*const GUID, *mut *mut c_void) -> HRESULT;

    /// A fixed-size adapter property, or `None` if unsupported.
    unsafe fn prop<T: Default>(a: &IDXCoreAdapter, p: DXCoreAdapterProperty) -> Option<T> {
        // SAFETY: `GetPropertySize` guards the buffer size; the caller picks
        // `T` to match the documented property type.
        unsafe {
            if !a.IsPropertySupported(p) || a.GetPropertySize(p).ok()? != size_of::<T>() {
                return None;
            }
            let mut v = T::default();
            a.GetProperty(p, size_of::<T>(), (&mut v as *mut T).cast())
                .ok()?;
            Some(v)
        }
    }

    let mut out = HashMap::new();
    // SAFETY: the library stays loaded for the life of the process (it is
    // never freed), so the function pointer and the COM objects stay valid.
    unsafe {
        let Ok(lib) = LoadLibraryExW(w!("dxcore.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) else {
            return out;
        };
        let Some(create) = GetProcAddress(lib, s!("DXCoreCreateAdapterFactory")) else {
            return out;
        };
        let create: CreateFactory = std::mem::transmute(create);
        let mut raw: *mut c_void = std::ptr::null_mut();
        if create(&IDXCoreAdapterFactory::IID, &mut raw).is_err() || raw.is_null() {
            return out;
        }
        let factory = IDXCoreAdapterFactory::from_raw(raw);
        // Each filter lists only adapters with that capability; together
        // they cover graphics and compute-only devices.
        for attr in [
            DXCORE_ADAPTER_ATTRIBUTE_D3D12_GRAPHICS,
            DXCORE_ADAPTER_ATTRIBUTE_D3D12_CORE_COMPUTE,
            DXCORE_ADAPTER_ATTRIBUTE_D3D11_GRAPHICS,
        ] {
            let Ok(list) = factory.CreateAdapterList::<IDXCoreAdapterList>(&[attr]) else {
                continue;
            };
            for i in 0..list.GetAdapterCount() {
                let Ok(a) = list.GetAdapter::<IDXCoreAdapter>(i) else {
                    continue;
                };
                let (Some(luid), Some(integ)) =
                    (prop::<LUID>(&a, InstanceLuid), prop::<u8>(&a, IsIntegrated))
                else {
                    continue;
                };
                out.insert(luid_u64(luid.HighPart as u32, luid.LowPart), integ != 0);
            }
        }
    }
    out
}

fn luid_u64(high: u32, low: u32) -> u64 {
    ((high as u64) << 32) | low as u64
}

/// Parse `luid_0xHHHHHHHH_0xLLLLLLLL...` at the start of `s`, returning the
/// LUID and the remainder.
fn parse_luid(s: &str) -> Option<(u64, &str)> {
    let s = s.strip_prefix("luid_0x")?;
    let (high, s) = s.split_once("_0x")?;
    let high = u32::from_str_radix(high, 16).ok()?;
    let end = s.find(|c: char| !c.is_ascii_hexdigit()).unwrap_or(s.len());
    let low = u32::from_str_radix(&s[..end], 16).ok()?;
    Some((luid_u64(high, low), &s[end..]))
}

fn parse_pid(s: &str) -> Option<(u32, &str)> {
    let s = s.strip_prefix("pid_")?;
    let (pid, rest) = s.split_once('_')?;
    Some((pid.parse().ok()?, rest))
}

/// `pid_<pid>_luid_..._engtype_<type>` -> (pid, luid, engine type).
pub fn parse_engine_instance(s: &str) -> Option<(u32, u64, &str)> {
    let (pid, rest) = parse_pid(s)?;
    let (luid, rest) = parse_luid(rest)?;
    let (_, engtype) = rest.split_once("_engtype_")?;
    Some((pid, luid, engtype))
}

/// `pid_<pid>_luid_..._phys_N` -> (pid, luid).
pub fn parse_process_memory_instance(s: &str) -> Option<(u32, u64)> {
    let (pid, rest) = parse_pid(s)?;
    let (luid, _) = parse_luid(rest)?;
    Some((pid, luid))
}

/// `luid_..._phys_N` -> luid.
pub fn parse_adapter_memory_instance(s: &str) -> Option<u64> {
    parse_luid(s).map(|(l, _)| l)
}

/// pid -> [(adapter LUID, utilization %)].
pub type ProcUtil = HashMap<u32, Vec<(u64, f32)>>;

/// Aggregated PDH GPU data for one sample.
#[derive(Debug, Default, Clone)]
pub struct PdhGpuSample {
    /// luid -> device utilization (all processes, Task Manager style).
    pub device_util: HashMap<u64, f32>,
    /// luid -> the same for each kind of engine.
    pub device_engines: HashMap<u64, GpuEngines>,
    pub proc_util: ProcUtil,
    /// pid -> [(luid, GPU memory bytes)]; empty when the counter is missing.
    pub proc_vram: HashMap<u32, Vec<(u64, u64)>>,
    /// luid -> GPU memory bytes in use on the adapter.
    pub adapter_vram: HashMap<u64, u64>,
    pub has_proc_vram: bool,
}

/// NVML and Windows measure over different moments. Load that NVML sees
/// this far above Windows' is taken for work Windows does not count.
const CUDA_MARGIN: f32 = 10.0;

impl PdhGpuSample {
    /// Add what NVML knows about the load of an adapter. Windows does not
    /// count CUDA work that bypasses its scheduler, and NVML's figure leaves
    /// out the video engines, so the higher one is right for each.
    pub fn add_nvml(
        &mut self,
        luid: u64,
        device: Option<f32>,
        procs: impl Iterator<Item = (u32, f32)>,
    ) {
        if let Some(new) = device {
            let util = self.device_util.entry(luid).or_default();
            if new > *util + CUDA_MARGIN {
                // What Windows did not count is compute.
                let engines = self.device_engines.entry(luid).or_default();
                engines.add(GpuEngine::Compute, new);
            }
            *util = util.max(new);
        }
        for (pid, new) in procs {
            let list = self.proc_util.entry(pid).or_default();
            match list.iter_mut().find(|(l, _)| *l == luid) {
                Some((_, util)) => *util = util.max(new),
                None => list.push((luid, new)),
            }
        }
    }
}

/// Which kind of engine Windows means by an engine type, as in
/// `engtype_VideoDecode`. Drivers name some of their own, and number those
/// they have several of (`Compute_1`); what says nothing about the work
/// done, like `Security` or `Overlay`, is no kind.
fn engine_kind(engtype: &str) -> Option<GpuEngine> {
    let name = engtype.to_ascii_lowercase();
    let has = |part: &str| name.contains(part);
    Some(if has("decode") {
        GpuEngine::Decode
    } else if has("encode") {
        GpuEngine::Encode
    } else if has("videoprocessing") || has("video processing") {
        GpuEngine::Processing
    } else if has("3d") || has("graphics") {
        GpuEngine::Render
    } else if has("compute") || has("cuda") {
        GpuEngine::Compute
    } else if has("copy") {
        GpuEngine::Copy
    } else {
        return None;
    })
}

/// Fold `(pid, luid, engine type, utilization)` engine readings into
/// per-process and per-device utilization (Task Manager style), and the
/// latter for each kind of engine.
pub fn aggregate_engines<'a>(
    readings: impl IntoIterator<Item = (u32, u64, &'a str, f64)>,
) -> (ProcUtil, HashMap<u64, f32>, HashMap<u64, GpuEngines>) {
    let mut per_proc: HashMap<(u32, u64, &'a str), f64> = HashMap::new();
    let mut per_dev: HashMap<(u64, &'a str), f64> = HashMap::new();
    for (pid, luid, eng, v) in readings {
        let v = v.max(0.0);
        *per_proc.entry((pid, luid, eng)).or_default() += v;
        *per_dev.entry((luid, eng)).or_default() += v;
    }
    let mut proc_max: HashMap<(u32, u64), f64> = HashMap::new();
    for ((pid, luid, _), v) in per_proc {
        let e = proc_max.entry((pid, luid)).or_default();
        *e = e.max(v);
    }
    let mut procs: ProcUtil = HashMap::new();
    for ((pid, luid), v) in proc_max {
        procs
            .entry(pid)
            .or_default()
            .push((luid, v.min(100.0) as f32));
    }
    let mut dev: HashMap<u64, f32> = HashMap::new();
    let mut engines: HashMap<u64, GpuEngines> = HashMap::new();
    for ((luid, eng), v) in per_dev {
        let v = v.min(100.0) as f32;
        let e = dev.entry(luid).or_default();
        *e = e.max(v);
        if let Some(kind) = engine_kind(eng) {
            engines.entry(luid).or_default().add(kind, v);
        }
    }
    (procs, dev, engines)
}

/// A long-lived PDH query over the WDDM GPU counters.
pub struct PdhGpu {
    // Counters are declared before the query so they drop first.
    engine: Counter,
    proc_mem: Option<Counter>,
    adapter_mem: Option<Counter>,
    proc_shared: Option<Counter>,
    adapter_shared: Option<Counter>,
    /// Adapters whose shared memory counts as GPU memory (integrated GPUs).
    shared_luids: Vec<u64>,
    query: Query,
    last_collect: Option<Instant>,
    cached: PdhGpuSample,
}

/// Rate counters read after a long gap are averages over that gap, so a
/// stale query is collected twice with this pause in between.
const STALE_AFTER: Duration = Duration::from_secs(5);
const PRIME_DELAY: Duration = Duration::from_millis(150);
/// Readings this recent are reused instead of collected again (the summary
/// and detail passes of one sample share them).
const REUSE_WITHIN: Duration = Duration::from_millis(500);

impl PdhGpu {
    /// `None` when the host has no WDDM 2.x GPU counters. On the adapters in
    /// `shared_luids` (integrated GPUs), `Shared Usage` is added to the
    /// dedicated figures; the shared counters are only queried when there
    /// are such adapters.
    pub fn new(shared_luids: Vec<u64>) -> Option<Self> {
        let query = Query::open()?;
        let engine = query.add(r"\GPU Engine(*)\Utilization Percentage")?;
        let proc_mem = query.add(r"\GPU Process Memory(*)\Dedicated Usage");
        let adapter_mem = query.add(r"\GPU Adapter Memory(*)\Dedicated Usage");
        let (proc_shared, adapter_shared) = if shared_luids.is_empty() {
            (None, None)
        } else {
            (
                query.add(r"\GPU Process Memory(*)\Shared Usage"),
                query.add(r"\GPU Adapter Memory(*)\Shared Usage"),
            )
        };
        Some(Self {
            engine,
            proc_mem,
            adapter_mem,
            proc_shared,
            adapter_shared,
            shared_luids,
            query,
            last_collect: None,
            cached: PdhGpuSample::default(),
        })
    }

    /// Current readings, collecting at most once per sample.
    pub fn sample(&mut self) -> &PdhGpuSample {
        let since = self.last_collect.map(|t| t.elapsed());
        if since.is_some_and(|d| d < REUSE_WITHIN) {
            return &self.cached;
        }
        if since.is_none_or(|d| d > STALE_AFTER) {
            self.query.collect();
            std::thread::sleep(PRIME_DELAY);
        }
        if !self.query.collect() {
            self.cached = PdhGpuSample::default();
            return &self.cached;
        }
        self.last_collect = Some(Instant::now());

        let mut names: Vec<(u32, u64, String, f64)> = Vec::new();
        self.engine.for_each(|name, v| {
            let s = pdh::to_string(name);
            if let Some((pid, luid, eng)) = parse_engine_instance(&s) {
                names.push((pid, luid, eng.to_string(), v));
            }
        });
        let (proc_util, device_util, device_engines) =
            aggregate_engines(names.iter().map(|(p, l, e, v)| (*p, *l, e.as_str(), *v)));

        let mut proc_vram: HashMap<u32, Vec<(u64, u64)>> = HashMap::new();
        let mut add_proc = |name: &[u16], v: f64, only: Option<&[u64]>| {
            if let Some((pid, luid)) = parse_process_memory_instance(&pdh::to_string(name))
                && only.is_none_or(|o| o.contains(&luid))
            {
                let list = proc_vram.entry(pid).or_default();
                match list.iter_mut().find(|(l, _)| *l == luid) {
                    Some((_, b)) => *b += v as u64,
                    None => list.push((luid, v as u64)),
                }
            }
        };
        let has_proc_vram = match self.proc_mem.as_mut() {
            Some(c) => c.for_each(|name, v| add_proc(name, v, None)),
            None => false,
        };
        if let Some(c) = self.proc_shared.as_mut() {
            c.for_each(|name, v| add_proc(name, v, Some(&self.shared_luids)));
        }
        let mut adapter_vram: HashMap<u64, u64> = HashMap::new();
        let mut add_adapter = |name: &[u16], v: f64, only: Option<&[u64]>| {
            if let Some(luid) = parse_adapter_memory_instance(&pdh::to_string(name))
                && only.is_none_or(|o| o.contains(&luid))
            {
                *adapter_vram.entry(luid).or_default() += v as u64;
            }
        };
        if let Some(c) = self.adapter_mem.as_mut() {
            c.for_each(|name, v| add_adapter(name, v, None));
        }
        if let Some(c) = self.adapter_shared.as_mut() {
            c.for_each(|name, v| add_adapter(name, v, Some(&self.shared_luids)));
        }
        self.cached = PdhGpuSample {
            device_util,
            device_engines,
            proc_util,
            proc_vram,
            adapter_vram,
            has_proc_vram,
        };
        &self.cached
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvml_adds_the_load_windows_does_not_see() {
        let mut s = PdhGpuSample {
            device_util: HashMap::from([(1, 0.0), (2, 84.0)]),
            proc_util: HashMap::from([(10, vec![(2, 70.0)])]),
            ..Default::default()
        };
        // A CUDA program Windows shows nothing of.
        s.add_nvml(1, Some(97.0), [(11, 96.0), (10, 3.0)].into_iter());
        // Windows also counts the video engines.
        s.add_nvml(2, Some(60.0), [(10, 50.0)].into_iter());
        assert_eq!(s.device_util, HashMap::from([(1, 97.0), (2, 84.0)]));
        assert_eq!(s.proc_util[&11], [(1, 96.0)]);
        assert_eq!(s.proc_util[&10], [(2, 70.0), (1, 3.0)]);
    }

    #[test]
    fn parses_engine_instances() {
        assert_eq!(
            parse_engine_instance("pid_1234_luid_0x00000000_0x0000D1F2_phys_0_eng_0_engtype_3D"),
            Some((1234, 0xD1F2, "3D"))
        );
        assert_eq!(
            parse_engine_instance(
                "pid_8_luid_0x00000001_0x0001A2B3_phys_0_eng_12_engtype_VideoDecode"
            ),
            Some((8, (1u64 << 32) | 0x1A2B3, "VideoDecode"))
        );
        // Engine types can be empty or contain spaces on some drivers.
        assert_eq!(
            parse_engine_instance("pid_5_luid_0x00000000_0x0000AAAA_phys_0_eng_7_engtype_"),
            Some((5, 0xAAAA, ""))
        );
        assert_eq!(
            parse_engine_instance(
                "pid_5_luid_0x00000000_0x0000AAAA_phys_0_eng_7_engtype_High Priority 3D"
            ),
            Some((5, 0xAAAA, "High Priority 3D"))
        );
        assert_eq!(parse_engine_instance("_Total"), None);
        assert_eq!(parse_engine_instance("pid_x_luid_0x0_0x1_engtype_3D"), None);
    }

    #[test]
    fn parses_memory_instances() {
        assert_eq!(
            parse_process_memory_instance("pid_42_luid_0x00000000_0x0000D1F2_phys_0"),
            Some((42, 0xD1F2))
        );
        assert_eq!(
            parse_adapter_memory_instance("luid_0x00000000_0x0000D1F2_phys_0"),
            Some(0xD1F2)
        );
        assert_eq!(parse_adapter_memory_instance("pid_1_luid_0x0_0x1"), None);
    }

    #[test]
    fn aggregation_is_task_manager_style() {
        let (procs, dev, engines) = aggregate_engines([
            // Process 1: two copy engines (summed) and a 3D engine.
            (1, 7, "Copy", 20.0),
            (1, 7, "Copy", 25.0),
            (1, 7, "3D", 30.0),
            // Process 2 on the same adapter.
            (2, 7, "3D", 40.0),
            // Process 2 on another adapter.
            (2, 9, "VideoDecode", 10.0),
        ]);
        let p1 = &procs[&1];
        assert_eq!(p1, &vec![(7, 45.0)]);
        let mut p2 = procs[&2].clone();
        p2.sort_by_key(|(l, _)| *l);
        assert_eq!(p2, vec![(7, 40.0), (9, 10.0)]);
        // Device 7: 3D = 70, Copy = 45 -> 70.
        assert_eq!(dev[&7], 70.0);
        assert_eq!(dev[&9], 10.0);
        let of = |luid: u64| engines[&luid];
        assert_eq!((of(7).render, of(7).copy), (Some(70.0), Some(45.0)));
        assert_eq!((of(7).decode, of(9).decode), (None, Some(10.0)));
    }

    #[test]
    fn engine_types_are_sorted_into_kinds() {
        for (engtype, kind) in [
            ("3D", Some(GpuEngine::Render)),
            ("High Priority 3D", Some(GpuEngine::Render)),
            ("Graphics_1", Some(GpuEngine::Render)),
            ("Compute_0", Some(GpuEngine::Compute)),
            ("Cuda", Some(GpuEngine::Compute)),
            ("Copy", Some(GpuEngine::Copy)),
            ("VideoDecode", Some(GpuEngine::Decode)),
            ("VideoEncode", Some(GpuEngine::Encode)),
            ("VideoProcessing", Some(GpuEngine::Processing)),
            ("Security", None),
            ("Overlay", None),
            ("", None),
        ] {
            assert_eq!(engine_kind(engtype), kind, "{engtype}");
        }
        // Two engines of one kind count as busy as the busier one.
        let (_, _, engines) =
            aggregate_engines([(1, 1, "Compute_0", 20.0), (1, 1, "Compute_1", 60.0)]);
        assert_eq!(engines[&1].compute, Some(60.0));
    }

    #[test]
    fn adapter_memory_discrete_and_integrated() {
        const G: u64 = 1 << 30;
        let mut pdh = PdhGpuSample::default();
        pdh.adapter_vram.insert(7, 3 * G);
        pdh.adapter_vram.insert(9, 64 << 20);
        let discrete = Adapter {
            luid: 7,
            name: "dGPU".into(),
            nvidia: true,
            dedicated_bytes: 12 * G,
            shared_bytes: 16 * G,
            integrated: Some(false),
        };
        assert_eq!(discrete.vram(Some(&pdh)), (Some(3 * G), Some(12 * G)));
        // Without a PDH reading the capacity is still known.
        assert_eq!(discrete.vram(None), (None, Some(12 * G)));
        // DXCore unavailable: trust DXGI's dedicated figure.
        let unknown = Adapter {
            integrated: None,
            ..discrete.clone()
        };
        assert_eq!(unknown.vram(Some(&pdh)), (Some(3 * G), Some(12 * G)));
        // Discrete: shared system memory is not counted.
        assert_eq!(discrete.memory_capacity(), Some(12 * G));
        // Integrated: carve-out plus shared memory, like Task Manager.
        let igpu = Adapter {
            luid: 9,
            dedicated_bytes: 128 << 20,
            shared_bytes: 8 * G,
            integrated: Some(true),
            ..discrete.clone()
        };
        assert_eq!(
            igpu.vram(Some(&pdh)),
            (Some(64 << 20), Some(8 * G + (128 << 20)))
        );
        // No memory reported at all.
        let none = Adapter {
            dedicated_bytes: 0,
            shared_bytes: 0,
            integrated: Some(true),
            ..discrete.clone()
        };
        assert_eq!(none.vram(Some(&pdh)), (None, None));
        // Shared memory alone does not make a discrete GPU's capacity known.
        let no_dedicated = Adapter {
            dedicated_bytes: 0,
            integrated: None,
            ..discrete
        };
        assert_eq!(no_dedicated.vram(Some(&pdh)), (None, None));
    }

    #[test]
    fn aggregation_caps_at_100() {
        let (procs, dev, _) = aggregate_engines([(1, 1, "3D", 80.0), (2, 1, "3D", 70.0)]);
        assert_eq!(dev[&1], 100.0);
        assert_eq!(procs[&1], vec![(1, 80.0)]);
    }
}
