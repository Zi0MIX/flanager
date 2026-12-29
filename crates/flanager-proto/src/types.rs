//! Data models shared by the collector, the agent and the UI.
//!
//! Units: byte sizes are raw bytes (`u64`), rates are bytes per second (`u64`),
//! host-level percentages are `f32` in `0.0..=100.0` (except
//! [`GpuLoad::total_pct`], which adds up to 100 for each card), temperatures
//! are degrees Celsius. A metric the host cannot provide is `None`, never a fake `0`.
//!
//! Per-process CPU percent is per-core, like `top`: a process saturating two
//! cores reports `200.0`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OsKind {
    Windows,
    Linux,
}

impl OsKind {
    pub fn label(self) -> &'static str {
        match self {
            OsKind::Windows => "Windows",
            OsKind::Linux => "Linux",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostStaticInfo {
    pub host_id: String,
    pub hostname: String,
    pub os_kind: OsKind,
    /// e.g. "Fedora Linux 42" or "Windows 11 24H2".
    pub os_version: String,
    pub kernel_version: String,
    pub cpu_model: String,
    pub physical_cores: u16,
    pub logical_cores: u16,
    pub total_mem_bytes: u64,
    pub total_swap_bytes: u64,
    pub gpu_names: Vec<String>,
    /// Agent build version, e.g. "0.1.0".
    pub agent_version: String,
    /// Whether and how this agent accepts updates from a viewer. Sent as a
    /// protocol 2 extension of `Welcome`; `None` for agents before 0.2.
    #[serde(skip)]
    pub update: Option<AgentUpdate>,
    /// `address:port` at which other machines may reach this agent. Sent as a
    /// protocol 2 extension of `Welcome`; empty for agents up to 0.2.2.
    #[serde(skip)]
    pub addresses: Vec<String>,
    /// Whether a viewer can restart this agent. Sent as a protocol 2
    /// extension of `Welcome`; `None` for agents up to 0.2.2.
    #[serde(skip)]
    pub restart: Option<AgentRestart>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRestart {
    /// When this agent process started, to tell a restart from a lost
    /// connection.
    pub started_unix_ms: u64,
    /// Why the agent cannot restart itself, or `None` when it can.
    pub blocked: Option<String>,
}

/// An agent's answer to "can I update you, and with what".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentUpdate {
    /// The package kind this agent was installed from, for example
    /// "linux-x86_64-rpm". `None` when it was not installed from a package.
    pub target: Option<String>,
    /// Why the agent refuses updates, or `None` when it accepts them.
    pub blocked: Option<String>,
    /// The last update attempted on this machine.
    pub last: Option<UpdateOutcome>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateOutcome {
    pub version: String,
    pub ok: bool,
    pub message: String,
    pub finished_unix: u64,
}

impl HostStaticInfo {
    /// Process inspection is supported by agents 0.1 and newer.
    pub fn supports_inspection(&self) -> bool {
        let mut parts = self.agent_version.split('.').map(|s| s.parse::<u32>());
        matches!((parts.next(), parts.next()), (Some(Ok(major)), Some(Ok(minor))) if (major, minor) >= (0, 1))
    }
}

/// GPU load added up over a host's cards: two saturated cards are 200%.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GpuLoad {
    pub total_pct: f32,
    /// Cards that report their load; `total_pct` can reach 100 for each.
    pub cards: u8,
}

impl GpuLoad {
    /// The load when every card is saturated.
    pub fn full_pct(&self) -> f32 {
        f32::from(self.cards.max(1)) * 100.0
    }

    /// Share of all cards together in use, 0 to 100.
    pub fn share_pct(&self) -> f32 {
        self.total_pct / self.full_pct() * 100.0
    }
}

impl HostSummary {
    /// Record the load of every card; one that does not report it is left out.
    pub fn set_gpu_load(&mut self, cards: impl IntoIterator<Item = Option<f32>>) {
        self.gpu_max_pct = None;
        self.gpu_total = None;
        for pct in cards.into_iter().flatten() {
            self.gpu_max_pct = Some(self.gpu_max_pct.map_or(pct, |m| m.max(pct)));
            let sum = self.gpu_total.get_or_insert(GpuLoad {
                total_pct: 0.0,
                cards: 0,
            });
            sum.total_pct += pct;
            sum.cards = sum.cards.saturating_add(1);
        }
        // For a single card `gpu_max_pct` says it all.
        self.gpu_total = self.gpu_total.filter(|l| l.cards > 1);
    }

    /// Load over all cards. An agent that does not send the total yet counts
    /// as one card with the load of its busiest.
    pub fn gpu_load(&self) -> Option<GpuLoad> {
        self.gpu_total.or(self.gpu_max_pct.map(|total_pct| GpuLoad {
            total_pct,
            cards: 1,
        }))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HostSummary {
    pub timestamp_unix_ms: u64,
    pub uptime_secs: u64,
    pub cpu_total_pct: f32,
    pub mem_used_bytes: u64,
    pub swap_used_bytes: u64,
    /// Load of the busiest GPU.
    pub gpu_max_pct: Option<f32>,
    /// Set for hosts with several GPUs only; read it with
    /// [`HostSummary::gpu_load`]. Sent in a separate extension.
    #[serde(skip)]
    pub gpu_total: Option<GpuLoad>,
    /// GPU memory in use and available, summed over the GPUs that report
    /// both: dedicated VRAM when any GPU has it, otherwise (Windows) the
    /// integrated GPU's carve-out plus the shared system memory it may use,
    /// as in Task Manager's "GPU memory". `None` when no GPU reports it.
    pub gpu_vram_used_bytes: Option<u64>,
    pub gpu_vram_total_bytes: Option<u64>,
    pub cpu_temp_c: Option<f32>,
    /// Identifies one cached Ryzen observation within this host's stream.
    /// New frames can share this ID even when their other metrics change.
    /// Sent in a separate extension so protocol 2 peers retain their layout.
    #[serde(skip)]
    pub ryzen_sample_id: Option<u64>,
    pub disk_read_bps: u64,
    pub disk_write_bps: u64,
    pub net_rx_bps: u64,
    pub net_tx_bps: u64,
    pub load_avg_1m: Option<f32>,
    pub process_count: u32,
    pub container_running: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HostDetail {
    pub summary: HostSummary,
    pub cpu_per_core_pct: Vec<f32>,
    pub cpu_freq_mhz: Option<u32>,
    /// 1, 5 and 15 minute load averages (Linux only).
    pub load_avg: Option<[f32; 3]>,
    pub memory: MemoryDetail,
    pub gpus: Vec<GpuStats>,
    pub disks: Vec<DiskStats>,
    pub mounts: Vec<MountStats>,
    pub networks: Vec<NetStats>,
    pub sensors: Vec<TempSensor>,
    pub processes: Vec<ProcessRow>,
    pub containers: Vec<ContainerRow>,
    /// Human-readable notes about data the agent cannot see, for example
    /// "Per-process disk I/O needs CAP_DAC_READ_SEARCH for other users' processes".
    pub notes: Vec<String>,
    /// Optional protocol 2 detail extension, framed separately by the codec.
    #[serde(skip)]
    pub ryzen: Option<Box<RyzenStats>>,
    /// Optional source-specific data paired with the Ryzen extension.
    #[serde(skip)]
    pub pawnio: Option<Box<PawnIoStats>>,
    #[serde(skip)]
    pub linux_cpu: Option<Box<LinuxCpu>>,
    /// Local presentation only. Never propagated to other hosts.
    #[serde(skip)]
    pub local_sensor_service: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LinuxCpu {
    pub package_watts: Option<f32>,
    pub core_watts: Option<f32>,
    pub soc_watts: Option<f32>,
    pub core_voltage: Option<f32>,
    pub soc_voltage: Option<f32>,
    pub cores: Vec<LinuxCore>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LinuxCore {
    pub package: u32,
    pub core: u32,
    pub current_mhz: Option<f32>,
    pub temperature_c: Option<f32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PawnIoStats {
    /// Energy counter deltas, distinct from the firmware PPT reading.
    pub package_watts: Option<f32>,
    pub core_watts: Vec<Option<f32>>,
    /// Instantaneous SVI2 telemetry, distinct from peak or average VID.
    pub core_voltage: Option<f32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RyzenStats {
    pub info: RyzenInfo,
    pub live_supported: bool,
    pub temperature_c: Option<f32>,
    pub thermal_limit_c: Option<f32>,
    pub peak_mhz: Option<f32>,
    pub fabric_mhz: Option<f32>,
    pub peak_voltage: Option<f32>,
    pub average_voltage: Option<f32>,
    pub soc_voltage: Option<f32>,
    pub core_watts: Option<f32>,
    pub soc_watts: Option<f32>,
    pub ppt_watts: Reading,
    pub tdc_amps: Reading,
    pub edc_amps: Reading,
    pub cores: Vec<RyzenCore>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RyzenInfo {
    pub socket: String,
    pub chipset: String,
    pub family: Option<u32>,
    pub model: Option<u32>,
    pub stepping: Option<u32>,
    /// L1 data, L1 instructions, L2 per core and shared L3.
    pub cache_kib: [Option<u32>; 4],
    pub memory_mhz: Option<u16>,
    pub memory_mv: Option<u16>,
    /// CL, tRCDRD, tRP, tRAS.
    pub timings: Option<[u8; 4]>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Reading {
    pub value: Option<f32>,
    pub limit: Option<f32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RyzenCore {
    pub effective_mhz: Option<f32>,
    pub current_mhz: Option<f32>,
    pub active_pct: Option<f32>,
    pub temperature_c: Option<f32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MemoryDetail {
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
    /// Page cache / standby list, when the OS reports it.
    pub cached_bytes: Option<u64>,
    /// Committed memory (Windows) or Committed_AS (Linux).
    pub committed_bytes: Option<u64>,
    pub commit_limit_bytes: Option<u64>,
    pub swap_total_bytes: u64,
    pub swap_used_bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GpuStats {
    pub name: String,
    pub util_pct: Option<f32>,
    /// Dedicated VRAM; for integrated GPUs on Windows, carve-out plus shared
    /// system memory (see `HostSummary::gpu_vram_used_bytes`).
    pub vram_used_bytes: Option<u64>,
    pub vram_total_bytes: Option<u64>,
    pub temp_c: Option<f32>,
    pub power_watts: Option<f32>,
    /// Device load not owned by any verified native host PID (for example
    /// WSL2/VM paravirtualized compute), reported instead of being pinned on an
    /// unrelated host process.
    pub unattributed_util_pct: Option<f32>,
    pub unattributed_vram_bytes: Option<u64>,
    /// Fan, clocks and power limit. Sent as a protocol 2 extension of
    /// `Detail`; empty for agents up to 0.3.2.
    #[serde(skip)]
    pub extra: GpuExtra,
}

/// What an agent may know about a graphics card beyond [`GpuStats`]' first
/// fields. Every reading is optional: drivers differ in what they tell.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct GpuExtra {
    /// Fan speed in percent of its highest; 0 for fans that stand still.
    pub fan_pct: Option<f32>,
    pub fan_rpm: Option<u32>,
    /// Clock of the graphics processor.
    pub core_mhz: Option<f32>,
    /// Clock of the card's memory.
    pub mem_mhz: Option<f32>,
    /// The power the card may draw, as currently set.
    pub power_limit_watts: Option<f32>,
    pub engines: GpuEngines,
}

/// A part of a graphics card that works on its own: one may be full while
/// the others idle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuEngine {
    Render,
    Compute,
    Copy,
    Decode,
    Encode,
    Video,
    Processing,
}

/// Load of a card's engines in percent, for those its driver tells apart.
/// [`GpuStats::util_pct`] is the busiest of them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct GpuEngines {
    /// 3D. NVIDIA's driver under Linux counts compute here as well.
    pub render: Option<f32>,
    pub compute: Option<f32>,
    /// Moving data, as for a second screen or a capture.
    pub copy: Option<f32>,
    pub decode: Option<f32>,
    pub encode: Option<f32>,
    /// Decoding and encoding together, where one engine does both.
    pub video: Option<f32>,
    /// Scaling and converting video.
    pub processing: Option<f32>,
}

impl GpuEngines {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn get(&self, engine: GpuEngine) -> Option<f32> {
        match engine {
            GpuEngine::Render => self.render,
            GpuEngine::Compute => self.compute,
            GpuEngine::Copy => self.copy,
            GpuEngine::Decode => self.decode,
            GpuEngine::Encode => self.encode,
            GpuEngine::Video => self.video,
            GpuEngine::Processing => self.processing,
        }
    }

    /// Record `pct` for `engine`. Of several readings for one engine, as
    /// from two that a driver lists apart, the highest stays.
    pub fn add(&mut self, engine: GpuEngine, pct: f32) {
        let slot = match engine {
            GpuEngine::Render => &mut self.render,
            GpuEngine::Compute => &mut self.compute,
            GpuEngine::Copy => &mut self.copy,
            GpuEngine::Decode => &mut self.decode,
            GpuEngine::Encode => &mut self.encode,
            GpuEngine::Video => &mut self.video,
            GpuEngine::Processing => &mut self.processing,
        };
        let pct = pct.clamp(0.0, 100.0);
        *slot = Some(slot.map_or(pct, |old| old.max(pct)));
    }

    fn sane(self) -> Self {
        let within = |v: Option<f32>| v.filter(|v| (0.0..=100.0).contains(v));
        Self {
            render: within(self.render),
            compute: within(self.compute),
            copy: within(self.copy),
            decode: within(self.decode),
            encode: within(self.encode),
            video: within(self.video),
            processing: within(self.processing),
        }
    }
}

impl GpuExtra {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Without values no card can have, which a faulty peer might send.
    pub fn sane(self) -> Self {
        let within = |v: Option<f32>, max: f32| v.filter(|v| (0.0..=max).contains(v));
        Self {
            fan_pct: within(self.fan_pct, 100.0),
            fan_rpm: self.fan_rpm.filter(|v| *v <= 100_000),
            core_mhz: within(self.core_mhz, 100_000.0),
            mem_mhz: within(self.mem_mhz, 100_000.0),
            power_limit_watts: within(self.power_limit_watts, 10_000.0),
            engines: self.engines.sane(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DiskStats {
    pub device: String,
    pub read_bps: u64,
    pub write_bps: u64,
    pub read_iops: Option<f32>,
    pub write_iops: Option<f32>,
    pub busy_pct: Option<f32>,
    pub temp_c: Option<f32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MountStats {
    pub mount_point: String,
    pub fs_type: String,
    pub used_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NetStats {
    pub name: String,
    pub ipv4: Vec<String>,
    pub rx_bps: u64,
    pub tx_bps: u64,
    pub link_up: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TempSensor {
    pub label: String,
    pub temp_c: f32,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProcessContext {
    Host,
    Docker {
        /// 12-character short ID.
        container_id: String,
        container_name: Option<String>,
    },
    Wsl {
        distro: Option<String>,
    },
    Vm {
        name: Option<String>,
    },
}

impl ProcessContext {
    /// Badge text shown in the `WHERE` column: `host`, `docker:<name>`,
    /// `wsl:<distro>` or `vm:<name>`.
    pub fn badge(&self) -> String {
        match self {
            ProcessContext::Host => "host".to_string(),
            ProcessContext::Docker {
                container_id,
                container_name,
            } => format!(
                "docker:{}",
                container_name.as_deref().unwrap_or(container_id.as_str())
            ),
            ProcessContext::Wsl { distro } => match distro {
                Some(d) => format!("wsl:{d}"),
                None => "wsl".to_string(),
            },
            ProcessContext::Vm { name } => match name {
                Some(n) => format!("vm:{n}"),
                None => "vm".to_string(),
            },
        }
    }

    pub fn kind(&self) -> ContextKind {
        match self {
            ProcessContext::Host => ContextKind::Host,
            ProcessContext::Docker { .. } => ContextKind::Docker,
            ProcessContext::Wsl { .. } => ContextKind::Wsl,
            ProcessContext::Vm { .. } => ContextKind::Vm,
        }
    }
}

/// Coarse execution context used for filter pills.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContextKind {
    Host,
    Docker,
    Wsl,
    Vm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProcState {
    Running,
    Sleeping,
    DiskSleep,
    Zombie,
    Stopped,
    Other,
}

impl ProcState {
    pub fn label(self) -> &'static str {
        match self {
            ProcState::Running => "running",
            ProcState::Sleeping => "sleeping",
            ProcState::DiskSleep => "disk-sleep",
            ProcState::Zombie => "zombie",
            ProcState::Stopped => "stopped",
            ProcState::Other => "other",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProcessRow {
    pub pid: u32,
    pub ppid: Option<u32>,
    pub start_time_unix: u64,
    pub name: String,
    pub context: ProcessContext,
    pub user: Option<String>,
    pub state: ProcState,
    /// Per-core percent (can exceed 100 on multi-core hosts).
    pub cpu_pct: f32,
    pub gpu_pct: Option<f32>,
    pub gpu_vram_bytes: Option<u64>,
    pub mem_rss_bytes: u64,
    /// `None` when the agent lacks permission to read this process's I/O.
    pub disk_read_bps: Option<u64>,
    pub disk_write_bps: Option<u64>,
    pub threads: Option<u32>,
    pub cmdline: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContainerRow {
    pub id_short: String,
    pub name: String,
    pub image: String,
    pub state: String,
    /// Per-core percent, like process CPU.
    pub cpu_pct: f32,
    pub mem_used_bytes: u64,
    pub mem_limit_bytes: u64,
}
