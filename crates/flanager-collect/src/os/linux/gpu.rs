//! GPUs from DRM sysfs (`/sys/class/drm/card*/device`) and per-process GPU
//! usage from DRM `fdinfo` (`Documentation/gpu/drm-usage-stats.rst`).
//!
//! NVIDIA devices are listed here only as named placeholders; their metrics
//! come from NVML (wired by the parent provider).
//!
//! Per-process attribution: processes are scanned for `/dev/dri/*` fds once
//! when first seen, then every 5 s if they hold DRM fds and every ~30 s
//! otherwise. Only the `fdinfo` of known DRM fds is read on each sample.
//! Clients are deduplicated by `(device, drm-client-id)` because one client
//! can be reachable through several (dup'ed or inherited) fds.
//!
//! The files of each card are read on a thread of its own, so that a driver
//! stuck in one costs only that card's readings. Listing the cards, which may
//! come and go at any time, and reading `fdinfo` happen on the shared thread: a
//! driver stuck there holds up all DRM cards, which keep their last readings
//! for [`HOLD`].

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use flanager_proto::types::{GpuEngine, GpuEngines, GpuExtra, GpuStats, ProcessRow};

use super::power::{RuntimePm, poll_allowed};
use super::{read_trim, read_u64};
use crate::device::{ANSWER_WAIT, DeviceThread, HOLD, Reader, Request};

pub(super) enum Ask {
    /// Load and memory only.
    Summary,
    /// Everything, attributed to these processes.
    Detail {
        rows: Vec<ProcessRow>,
        /// The [`CardSummary::id`] of each card that NVML reads.
        in_nvml: Vec<String>,
    },
}

impl Request for Ask {
    fn kind(&self) -> u8 {
        matches!(self, Self::Detail { .. }) as u8
    }
}

#[derive(Default)]
pub(super) struct Reading {
    pub cards: Vec<CardSummary>,
    pub detail: Option<Detail>,
}

#[derive(Clone)]
pub(super) struct CardSummary {
    /// Name of the device in sysfs: for a PCI card its address.
    pub id: String,
    pub name: String,
    pub is_nvidia: bool,
    pub util_pct: Option<f32>,
    /// Dedicated memory `(used, total)`.
    pub vram: (Option<u64>, Option<u64>),
}

#[derive(Default)]
pub(super) struct Detail {
    pub gpus: Vec<GpuStats>,
    /// pid -> (GPU%, GPU memory), for processes that use a GPU.
    pub processes: HashMap<u32, (Option<f32>, Option<u64>)>,
    pub notes: Vec<String>,
}

/// For [`crate::device::DeviceThread`]: a driver that is being reset can
/// block every read of its files.
pub(super) fn open() -> Reader<Ask, Reading> {
    let mut drm = DrmGpus::discover_at(Path::new("/sys/class/drm"));
    Box::new(move |ask| drm.read(ask))
}

const VENDOR_NVIDIA: u16 = 0x10de;
const RESCAN_GPU_PROC: Duration = Duration::from_secs(5);
const RESCAN_OTHER_PROC: Duration = Duration::from_secs(30);
/// How often to look for cards that came or went.
const RESCAN_CARDS: Duration = Duration::from_secs(10);
/// Several cards may have to be waited for within one [`ANSWER_WAIT`].
const CARD_WAIT: Duration = Duration::from_millis(ANSWER_WAIT.as_millis() as u64 / 4);
/// Energy readings further apart than this do not tell the power now.
const ENERGY_WINDOW: Duration = Duration::from_secs(10);

/// Drivers that publish `drm-engine-*` / `drm-cycles-*` usage in fdinfo.
const FDINFO_DRIVERS: &[&str] = &[
    "amdgpu", "i915", "xe", "msm", "panfrost", "panthor", "v3d", "etnaviv", "lima",
];
/// Firmware framebuffers and devices without hardware, not GPUs.
const SKIP_DRIVERS: &[&str] = &[
    "simpledrm",
    "efidrm",
    "vesadrm",
    "ofdrm",
    "simple-framebuffer",
    "faux_driver",
];

/// What the driver answers.
#[derive(Debug, Default)]
struct Files {
    busy: Option<PathBuf>,
    vram_used: Option<PathBuf>,
    vram_total: Option<PathBuf>,
    temp: Option<PathBuf>,
    /// Instantaneous or averaged power in microwatts: the first that works.
    power: Vec<PathBuf>,
    /// Cumulative energy in microjoules (power derived from deltas).
    energy: Option<PathBuf>,
    /// Revolutions per minute.
    fan: Option<PathBuf>,
    /// What the fan is driven with, of 255.
    pwm: Option<PathBuf>,
    /// Clocks of the processor and of the memory, in Hz (amdgpu).
    core_clock: Option<PathBuf>,
    mem_clock: Option<PathBuf>,
    /// The power limit in microwatts.
    power_cap: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Raw {
    util_pct: Option<f32>,
    vram_used: Option<u64>,
    vram_total: Option<u64>,
    temp_c: Option<f32>,
    power_watts: Option<f32>,
    extra: GpuExtra,
}

/// The files of a card to read; with `true` also the sensors.
struct AskCard(Arc<Files>, bool);

impl Request for AskCard {
    fn kind(&self) -> u8 {
        self.1 as u8
    }
}

fn open_card() -> Reader<AskCard, Raw> {
    let mut energy_before: Option<(u64, Instant)> = None;
    Box::new(move |AskCard(files, sensors)| {
        let number = |f: &Option<PathBuf>| f.as_ref().and_then(read_u64);
        let mut raw = Raw {
            util_pct: number(&files.busy).map(|v| (v as f32).clamp(0.0, 100.0)),
            vram_used: number(&files.vram_used),
            vram_total: number(&files.vram_total),
            ..Default::default()
        };
        if !sensors {
            return raw;
        }
        raw.temp_c = files
            .temp
            .as_ref()
            .and_then(super::read_i64)
            .map(|m| m as f32 / 1000.0);
        let power = files.power.iter().find_map(read_u64);
        raw.power_watts = power.map(|uw| uw as f32 / 1e6);
        if raw.power_watts.is_none()
            && let Some(energy) = number(&files.energy)
        {
            let now = Instant::now();
            if let Some((before, at)) = energy_before.replace((energy, now)) {
                let passed = now.duration_since(at);
                if !passed.is_zero() && passed < ENERGY_WINDOW && energy >= before {
                    let watts = (energy - before) as f64 / passed.as_secs_f64() / 1e6;
                    raw.power_watts = Some(watts as f32);
                }
            }
        }
        let mhz = |f| number(f).filter(|hz| *hz > 0).map(|hz| hz as f32 / 1e6);
        raw.extra = GpuExtra {
            fan_pct: number(&files.pwm).map(|v| v.min(255) as f32 / 2.55),
            fan_rpm: number(&files.fan).and_then(|v| u32::try_from(v).ok()),
            core_mhz: mhz(&files.core_clock),
            mem_mhz: mhz(&files.mem_clock),
            power_limit_watts: number(&files.power_cap)
                .filter(|uw| *uw > 0)
                .map(|uw| uw as f32 / 1e6),
            ..Default::default()
        };
        raw
    })
}

struct Card {
    id: String,
    name: String,
    is_nvidia: bool,
    fdinfo: bool,
    files: Arc<Files>,
    /// Set when the device can runtime-suspend (laptop discrete GPUs).
    pm: Option<RuntimePm>,
    reader: DeviceThread<AskCard, Raw>,
    last: Raw,
    /// Since when the driver has not answered.
    silent: Option<Instant>,
}

impl Card {
    /// Bring `last` up to date. Without an answer it stays for [`HOLD`].
    fn read(&mut self, sensors: bool, now: Instant) {
        let answer = self
            .reader
            .ask(AskCard(self.files.clone(), sensors), CARD_WAIT);
        // While it resets a card, amdgpu fails reads instead of blocking them.
        let last = &self.last;
        let answer = answer.filter(|new| {
            (new.util_pct.is_some() || last.util_pct.is_none())
                && (new.vram_used.is_some() || last.vram_used.is_none())
        });
        match answer {
            Some(new) => {
                self.last = if sensors {
                    new
                } else {
                    Raw {
                        util_pct: new.util_pct,
                        vram_used: new.vram_used,
                        vram_total: new.vram_total,
                        ..self.last
                    }
                };
                self.silent = None;
            }
            None => {
                let since = *self.silent.get_or_insert(now);
                if now.saturating_duration_since(since) >= HOLD {
                    self.last = Raw {
                        vram_total: self.last.vram_total,
                        ..Default::default()
                    };
                }
            }
        }
    }
}

struct DrmGpus {
    root: PathBuf,
    /// The DRM nodes `cards` was made from, and when they were last listed.
    entries: Vec<(String, PathBuf)>,
    listed: Instant,
    cards: Vec<Card>,
    /// DRM node name (`card0`, `renderD128`) -> index into `cards`.
    nodes: HashMap<String, usize>,
    fd: Option<FdScanner>,
}

fn vendor_name(v: u16) -> Option<&'static str> {
    Some(match v {
        0x1002 => "AMD",
        0x8086 => "Intel",
        VENDOR_NVIDIA => "NVIDIA",
        0x1af4 => "Virtio",
        0x1234 => "QEMU",
        0x15ad => "VMware",
        0x1a03 => "ASPEED",
        0x1414 => "Microsoft",
        0x102b => "Matrox",
        0x5143 => "Qualcomm",
        _ => return None,
    })
}

fn parse_hex_u16(s: &str) -> Option<u16> {
    u16::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok()
}

fn is_card_node(name: &str) -> bool {
    name.strip_prefix("card")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn read_card(dev: &Path) -> Option<Card> {
    let driver = std::fs::read_link(dev.join("driver"))
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
    if driver.as_deref().is_some_and(|d| SKIP_DRIVERS.contains(&d)) {
        return None;
    }
    let vendor = read_trim(dev.join("vendor")).and_then(|v| parse_hex_u16(&v));
    let device = read_trim(dev.join("device")).and_then(|v| parse_hex_u16(&v));
    let name = ["product_name", "label"]
        .iter()
        .find_map(|f| read_trim(dev.join(f)).filter(|s| !s.is_empty()))
        .unwrap_or_else(|| {
            let v = vendor
                .and_then(vendor_name)
                .map(str::to_string)
                .or_else(|| vendor.map(|v| format!("0x{v:04x}")))
                .or_else(|| driver.clone())
                .unwrap_or_else(|| "Unknown".into());
            match device {
                Some(d) => format!("{v} GPU 0x{d:04x}"),
                None => format!("{v} GPU"),
            }
        });

    let existing = |f: &str| Some(dev.join(f)).filter(|p| p.exists());
    let hwmon = std::fs::read_dir(dev.join("hwmon"))
        .ok()
        .and_then(|rd| rd.flatten().map(|e| e.path()).min());
    let sensor = |f: &str| hwmon.as_ref().map(|h| h.join(f)).filter(|p| p.exists());
    let (temp, power, energy) = match &hwmon {
        Some(h) => {
            // amdgpu labels temp1 "edge"; prefer it over junction/mem.
            let temp = (1..=4)
                .find(|i| read_trim(h.join(format!("temp{i}_label"))).as_deref() == Some("edge"))
                .map(|i| h.join(format!("temp{i}_input")))
                .or_else(|| Some(h.join("temp1_input")))
                .filter(|p| p.exists());
            let power = ["power1_average", "power1_input"]
                .iter()
                .map(|f| h.join(f))
                .filter(|p| p.exists())
                .collect();
            let energy = Some(h.join("energy1_input")).filter(|p| p.exists());
            (temp, power, energy)
        }
        None => (None, Vec::new(), None),
    };
    Some(Card {
        id: dev.file_name()?.to_string_lossy().into_owned(),
        name,
        is_nvidia: vendor == Some(VENDOR_NVIDIA),
        fdinfo: driver
            .as_deref()
            .is_some_and(|d| FDINFO_DRIVERS.contains(&d)),
        files: Arc::new(Files {
            busy: existing("gpu_busy_percent"),
            vram_used: existing("mem_info_vram_used"),
            vram_total: existing("mem_info_vram_total"),
            temp,
            power,
            energy,
            fan: sensor("fan1_input"),
            pwm: sensor("pwm1"),
            core_clock: sensor("freq1_input"),
            mem_clock: sensor("freq2_input"),
            power_cap: sensor("power1_cap"),
        }),
        pm: RuntimePm::probe(dev),
        reader: DeviceThread::new("flanager-drm-card", open_card),
        last: Raw::default(),
        silent: None,
    })
}

/// The nodes below `root` and their devices, cards first.
fn list_nodes(root: &Path) -> Vec<(String, PathBuf)> {
    let mut entries: Vec<(String, PathBuf)> = std::fs::read_dir(root)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_str()?.to_string();
                    let dev = std::fs::canonicalize(e.path().join("device")).ok()?;
                    (is_card_node(&name) || name.starts_with("renderD")).then_some((name, dev))
                })
                .collect()
        })
        .unwrap_or_default();
    entries.sort_by_key(|(n, _)| {
        let num: u32 = n
            .trim_start_matches(|c: char| !c.is_ascii_digit())
            .parse()
            .unwrap_or(u32::MAX);
        (!is_card_node(n), num)
    });
    entries
}

impl DrmGpus {
    fn read(&mut self, ask: Ask) -> Reading {
        if self.listed.elapsed() >= RESCAN_CARDS {
            self.listed = Instant::now();
            if list_nodes(&self.root) != self.entries {
                tracing::info!("graphics cards changed");
                *self = Self::discover_at(&self.root);
            }
        }
        let detail = match ask {
            Ask::Summary => {
                self.sample_util();
                None
            }
            Ask::Detail { mut rows, in_nvml } => {
                let mut gpus = Vec::new();
                let notes = self.detail(&mut gpus, &mut rows, &in_nvml);
                let processes = rows
                    .into_iter()
                    .filter(|p| p.gpu_pct.is_some() || p.gpu_vram_bytes.is_some())
                    .map(|p| (p.pid, (p.gpu_pct, p.gpu_vram_bytes)))
                    .collect();
                Some(Detail {
                    gpus,
                    processes,
                    notes,
                })
            }
        };
        let cards = self
            .cards
            .iter()
            .map(|c| CardSummary {
                id: c.id.clone(),
                name: c.name.clone(),
                is_nvidia: c.is_nvidia,
                util_pct: c.last.util_pct,
                vram: (c.last.vram_used, c.last.vram_total),
            })
            .collect();
        Reading { cards, detail }
    }

    fn discover_at(root: &Path) -> Self {
        let entries = list_nodes(root);
        let mut cards = Vec::new();
        let mut devs: Vec<PathBuf> = Vec::new();
        let mut nodes = HashMap::new();
        for (name, dev) in &entries {
            if !is_card_node(name) || devs.contains(dev) {
                continue;
            }
            if let Some(card) = read_card(dev) {
                nodes.insert(name.clone(), cards.len());
                devs.push(dev.clone());
                cards.push(card);
            }
        }
        // Render nodes map to the card that shares their device.
        for (name, dev) in &entries {
            if name.starts_with("renderD")
                && let Some(i) = devs.iter().position(|d| d == dev)
            {
                nodes.insert(name.clone(), i);
            }
        }
        let fd = cards.iter().any(|c| c.fdinfo).then(FdScanner::default);
        Self {
            root: root.to_path_buf(),
            entries,
            listed: Instant::now(),
            cards,
            nodes,
            fd,
        }
    }

    /// Read device utilization and VRAM in use (cheap: two sysfs files per
    /// AMD card). Runtime-suspended cards count as idle
    /// without being touched and keep their last VRAM reading; power-managed
    /// cards are read only occasionally (see [`super::power`]).
    fn sample_util(&mut self) {
        let now = Instant::now();
        for c in &mut self.cards {
            if c.pm.as_ref().is_some_and(RuntimePm::asleep) {
                c.last.util_pct = Some(0.0);
            } else if c.files.busy.is_none() && c.files.vram_used.is_none() {
                c.last.util_pct = None;
            } else if poll_allowed(&mut c.pm, now, false) {
                c.read(false, now);
            }
        }
    }

    /// Fill `gpus` with DRM devices and attribute per-process GPU usage.
    fn detail(
        &mut self,
        gpus: &mut Vec<GpuStats>,
        rows: &mut [ProcessRow],
        in_nvml: &[String],
    ) -> Vec<String> {
        let mut notes = Vec::new();
        let attribution = match &mut self.fd {
            Some(fd) => {
                let a = fd.scan(rows, &self.nodes, self.cards.len());
                if a.denied > 0 {
                    notes.push(format!(
                        "Per-process GPU usage is not visible for {} processes owned by other \
                         users; set full_process_visibility = true in agent.toml and reinstall the \
                         service (or run the agent as root) to attribute all GPU load.",
                        a.denied
                    ));
                }
                Some(a)
            }
            None => None,
        };

        let now = Instant::now();
        for (i, c) in self.cards.iter_mut().enumerate() {
            if in_nvml.contains(&c.id) {
                continue;
            }
            if !poll_allowed(&mut c.pm, now, true) {
                notes.push(crate::gpu::asleep_note(&c.name));
                c.last.util_pct = Some(0.0);
                gpus.push(GpuStats {
                    name: c.name.clone(),
                    util_pct: Some(0.0),
                    ..Default::default()
                });
                continue;
            }
            c.read(true, now);
            if let Some(since) = c.silent {
                notes.push(crate::gpu::silent_note(&c.name, since));
            }
            let raw = c.last;
            // The engines are known from the processes alone, so only when
            // every one of them could be read.
            let engines = match &attribution {
                Some(a)
                    if a.complete() && c.fdinfo && c.silent.is_none() && a.util[i].is_some() =>
                {
                    engines_by_kind(&a.engines[i])
                }
                _ => GpuEngines::default(),
            };
            let (unattributed_util_pct, unattributed_vram_bytes) = match &attribution {
                // There is nothing to compare frozen readings with.
                Some(a) if a.complete() && c.fdinfo && c.silent.is_none() => (
                    crate::gpu::unattributed_util(
                        raw.util_pct,
                        a.util[i].as_ref().map(|v| v.iter().copied()),
                    ),
                    crate::gpu::unattributed_vram(raw.vram_used, Some(a.vram[i].iter().copied())),
                ),
                _ => (None, None),
            };
            gpus.push(GpuStats {
                name: c.name.clone(),
                util_pct: raw.util_pct,
                vram_used_bytes: raw.vram_used,
                vram_total_bytes: raw.vram_total,
                temp_c: raw.temp_c,
                power_watts: raw.power_watts,
                unattributed_util_pct,
                unattributed_vram_bytes,
                extra: GpuExtra {
                    engines,
                    ..raw.extra
                },
            });
        }
        notes
    }
}

/// Per-card attribution from one fdinfo pass.
struct Attribution {
    /// Per card: each attributed process's utilization; `None` when some
    /// client's utilization is not known yet (first sight, no deltas).
    util: Vec<Option<Vec<f32>>>,
    /// Per card: each attributed process's VRAM (`None` = not reported).
    vram: Vec<Vec<Option<u64>>>,
    /// Per card: the load of each engine by its driver's name, added up
    /// over the processes.
    engines: Vec<HashMap<String, f32>>,
    /// Processes whose fds could not be inspected.
    denied: usize,
}

impl Attribution {
    fn complete(&self) -> bool {
        self.denied == 0
    }
}

#[derive(Debug)]
struct ProcFds {
    /// (fd number, card index)
    fds: Vec<(u32, usize)>,
    denied: bool,
    next_scan: Instant,
    seen: u64,
}

#[derive(Debug)]
struct ClientPrev {
    engines: HashMap<String, u64>,
    cycles: HashMap<String, (u64, u64)>,
    at: Instant,
    seen: u64,
}

#[derive(Default)]
struct FdScanner {
    procs: HashMap<(u32, u64), ProcFds>,
    clients: HashMap<(usize, u64), ClientPrev>,
    round: u64,
}

enum FdScan {
    Fds(Vec<(u32, usize)>),
    Denied,
}

fn scan_fds(pid: u32, nodes: &HashMap<String, usize>) -> FdScan {
    let rd = match std::fs::read_dir(format!("/proc/{pid}/fd")) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return FdScan::Denied,
        Err(_) => return FdScan::Fds(Vec::new()),
    };
    let mut fds = Vec::new();
    for e in rd.flatten() {
        let Some(fd) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(target) = std::fs::read_link(e.path()) else {
            continue;
        };
        let Ok(rest) = target.strip_prefix("/dev/dri") else {
            continue;
        };
        if let Some(&card) = rest.to_str().and_then(|n| nodes.get(n)) {
            fds.push((fd, card));
        }
    }
    FdScan::Fds(fds)
}

impl FdScanner {
    fn scan(
        &mut self,
        rows: &mut [ProcessRow],
        nodes: &HashMap<String, usize>,
        ncards: usize,
    ) -> Attribution {
        self.round += 1;
        let round = self.round;
        let now = Instant::now();
        let mut out = Attribution {
            util: vec![Some(Vec::new()); ncards],
            vram: vec![Vec::new(); ncards],
            engines: vec![HashMap::new(); ncards],
            denied: 0,
        };
        let mut seen_clients: HashSet<(usize, u64)> = HashSet::new();

        // Lowest PID first, so a client shared between processes is
        // attributed deterministically (normally to the parent).
        let mut order: Vec<usize> = (0..rows.len()).collect();
        order.sort_by_key(|&i| rows[i].pid);
        for i in order {
            let row = &mut rows[i];
            // Kernel threads own no fds.
            if row.pid == 2 || row.ppid == Some(2) {
                continue;
            }
            let entry = self
                .procs
                .entry((row.pid, row.start_time_unix))
                .or_insert_with(|| ProcFds {
                    fds: Vec::new(),
                    denied: false,
                    next_scan: now,
                    seen: round,
                });
            entry.seen = round;
            if now >= entry.next_scan {
                match scan_fds(row.pid, nodes) {
                    FdScan::Fds(fds) => {
                        entry.denied = false;
                        entry.fds = fds;
                    }
                    FdScan::Denied => {
                        entry.denied = true;
                        entry.fds.clear();
                    }
                }
                // Stagger rescans of fd-less processes by PID.
                entry.next_scan = now
                    + if entry.fds.is_empty() {
                        RESCAN_OTHER_PROC + Duration::from_millis(u64::from(row.pid % 10_000))
                    } else {
                        RESCAN_GPU_PROC
                    };
            }
            if entry.denied {
                out.denied += 1;
                continue;
            }
            if entry.fds.is_empty() {
                continue;
            }

            // Per card for this process: (util sum, util known, vram sum).
            let mut per_card: HashMap<usize, (f32, bool, Option<u64>)> = HashMap::new();
            for &(fd, card) in &entry.fds {
                let Ok(text) = std::fs::read_to_string(format!("/proc/{}/fdinfo/{fd}", row.pid))
                else {
                    continue;
                };
                let info = parse_fdinfo(&text);
                let Some(client) = info.client_id else {
                    continue;
                };
                if !seen_clients.insert((card, client)) {
                    continue;
                }
                let read_at = Instant::now();
                let each = match self.clients.get(&(card, client)) {
                    Some(prev) => info.engines_since(prev, read_at),
                    None => Vec::new(),
                };
                let pct = busiest(&each);
                for (engine, pct) in each {
                    *out.engines[card].entry(engine).or_default() += pct;
                }
                self.clients.insert(
                    (card, client),
                    ClientPrev {
                        engines: info.engines.iter().cloned().collect(),
                        cycles: info.cycles_with_totals(),
                        at: read_at,
                        seen: round,
                    },
                );
                let has_usage = !info.engines.is_empty() || !info.cycles.is_empty();
                let slot = per_card.entry(card).or_insert((0.0, true, None));
                match pct {
                    Some(p) => slot.0 += p,
                    None if has_usage => slot.1 = false,
                    None => {}
                }
                if let Some(v) = info.vram {
                    slot.2 = Some(slot.2.unwrap_or(0) + v);
                }
            }

            let mut gpu_pct: Option<f32> = None;
            let mut vram: Option<u64> = None;
            for (card, (pct, known, v)) in per_card {
                let pct = pct.min(100.0);
                if known {
                    gpu_pct = Some(gpu_pct.map_or(pct, |g| g.max(pct)));
                    if let Some(list) = &mut out.util[card] {
                        list.push(pct);
                    }
                } else {
                    out.util[card] = None;
                }
                out.vram[card].push(v);
                if let Some(v) = v {
                    vram = Some(vram.unwrap_or(0) + v);
                }
            }
            if gpu_pct.is_some() {
                row.gpu_pct = gpu_pct;
            }
            if vram.is_some() {
                row.gpu_vram_bytes = vram;
            }
        }
        self.procs.retain(|_, p| p.seen == round);
        self.clients.retain(|_, c| c.seen == round);
        out
    }
}

#[derive(Debug, Default, PartialEq)]
struct FdInfo {
    client_id: Option<u64>,
    /// Busy time per engine class in nanoseconds.
    engines: Vec<(String, u64)>,
    capacity: HashMap<String, u32>,
    cycles: Vec<(String, u64)>,
    total_cycles: HashMap<String, u64>,
    /// Device-local memory in bytes.
    vram: Option<u64>,
}

impl FdInfo {
    fn cap(&self, engine: &str) -> f64 {
        f64::from(self.capacity.get(engine).copied().unwrap_or(1).max(1))
    }

    fn cycles_with_totals(&self) -> HashMap<String, (u64, u64)> {
        self.cycles
            .iter()
            .filter_map(|(e, c)| Some((e.clone(), (*c, *self.total_cycles.get(e)?))))
            .collect()
    }

    /// Each engine's utilization since `prev`, in percent.
    fn engines_since(&self, prev: &ClientPrev, now: Instant) -> Vec<(String, f32)> {
        let mut out = Vec::new();
        let mut take = |e: &str, v: f64| out.push((e.to_owned(), v.clamp(0.0, 100.0) as f32));
        let wall_ns = now.duration_since(prev.at).as_nanos() as f64;
        if wall_ns > 0.0 {
            for (e, ns) in &self.engines {
                if let Some(p) = prev.engines.get(e) {
                    take(
                        e,
                        ns.saturating_sub(*p) as f64 / wall_ns / self.cap(e) * 100.0,
                    );
                }
            }
        }
        for (e, (c, total)) in self.cycles_with_totals() {
            if let Some((pc, pt)) = prev.cycles.get(&e) {
                let dt = total.saturating_sub(*pt);
                if dt > 0 {
                    take(
                        &e,
                        c.saturating_sub(*pc) as f64 / dt as f64 / self.cap(&e) * 100.0,
                    );
                }
            }
        }
        out
    }

    /// Busiest engine's utilization since `prev`, in percent.
    #[cfg(test)]
    fn util_since(&self, prev: &ClientPrev, now: Instant) -> Option<f32> {
        busiest(&self.engines_since(prev, now))
    }
}

fn busiest(engines: &[(String, f32)]) -> Option<f32> {
    engines.iter().map(|(_, pct)| *pct).reduce(f32::max)
}

/// Which kind of engine a driver means by the name it gives one in fdinfo:
/// amdgpu's (`gfx`, `dec`, `enc_1`), i915's classes (`render`, `video`) or
/// xe's (`rcs`, `vcs`). Intel's video engine and AMD's newer ones decode
/// and encode.
fn engine_kind(name: &str) -> Option<GpuEngine> {
    Some(match name {
        "gfx" | "render" | "rcs" => GpuEngine::Render,
        "compute" | "ccs" => GpuEngine::Compute,
        "copy" | "bcs" => GpuEngine::Copy,
        "video" | "vcs" | "vcn" | "jpeg" => GpuEngine::Video,
        "video-enhance" | "vecs" | "vpe" => GpuEngine::Processing,
        _ if name.starts_with("dec") => GpuEngine::Decode,
        _ if name.starts_with("enc") => GpuEngine::Encode,
        _ => return None,
    })
}

/// The engines of a card by kind, from their load by name.
fn engines_by_kind(by_name: &HashMap<String, f32>) -> GpuEngines {
    let mut out = GpuEngines::default();
    for (name, pct) in by_name {
        if let Some(kind) = engine_kind(name) {
            out.add(kind, *pct);
        }
    }
    out
}

/// "123 KiB" -> bytes.
fn parse_mem(v: &str) -> Option<u64> {
    let mut it = v.split_whitespace();
    let n: u64 = it.next()?.parse().ok()?;
    let mult = match it.next() {
        None => 1,
        Some("KiB") => 1 << 10,
        Some("MiB") => 1 << 20,
        Some("GiB") => 1 << 30,
        Some(_) => return None,
    };
    Some(n * mult)
}

fn parse_fdinfo(text: &str) -> FdInfo {
    let mut info = FdInfo::default();
    let mut resident_local: Option<u64> = None;
    let mut legacy_vram: Option<u64> = None;
    for line in text.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let v = v.trim();
        if k == "drm-client-id" {
            info.client_id = v.parse().ok();
        } else if let Some(e) = k.strip_prefix("drm-engine-capacity-") {
            if let Ok(n) = v.parse() {
                info.capacity.insert(e.to_string(), n);
            }
        } else if let Some(e) = k.strip_prefix("drm-engine-") {
            if let Some(ns) = v.strip_suffix("ns").and_then(|n| n.trim().parse().ok()) {
                info.engines.push((e.to_string(), ns));
            }
        } else if let Some(e) = k.strip_prefix("drm-total-cycles-") {
            if let Ok(n) = v.parse() {
                info.total_cycles.insert(e.to_string(), n);
            }
        } else if let Some(e) = k.strip_prefix("drm-cycles-") {
            if let Ok(n) = v.parse() {
                info.cycles.push((e.to_string(), n));
            }
        } else if let Some(region) = k.strip_prefix("drm-resident-") {
            if (region.starts_with("vram") || region.starts_with("local"))
                && let Some(b) = parse_mem(v)
            {
                resident_local = Some(resident_local.unwrap_or(0) + b);
            }
        } else if k == "drm-memory-vram" {
            legacy_vram = parse_mem(v);
        }
    }
    info.vram = resident_local.or(legacy_vram);
    info
}

#[cfg(test)]
mod tests {
    use super::*;

    const AMDGPU: &str = "pos:\t0\nflags:\t02100002\nmnt_id:\t26\nino:\t1083\n\
drm-driver:\tamdgpu\ndrm-client-id:\t42\ndrm-pdev:\t0000:03:00.0\npasid:\t32771\n\
drm-memory-vram:\t524288 KiB\ndrm-memory-gtt:\t2048 KiB\ndrm-memory-cpu:\t0 KiB\n\
drm-engine-gfx:\t1000000000 ns\ndrm-engine-compute:\t0 ns\ndrm-engine-dec:\t500 ns\n";

    #[test]
    fn parses_amdgpu_fdinfo() {
        let i = parse_fdinfo(AMDGPU);
        assert_eq!(i.client_id, Some(42));
        assert_eq!(i.vram, Some(512 << 20));
        assert_eq!(i.engines[0], ("gfx".to_string(), 1_000_000_000));
        assert_eq!(i.engines.len(), 3);
    }

    #[test]
    fn resident_vram_preferred_and_capacity() {
        let t = "drm-client-id: 7\ndrm-memory-vram: 100 KiB\ndrm-resident-vram0: 2 MiB\n\
                 drm-resident-system0: 9 MiB\ndrm-total-local0: 99 MiB\ndrm-resident-local0: 1 MiB\n\
                 drm-engine-capacity-video: 2\ndrm-engine-video: 10 ns\n";
        let i = parse_fdinfo(t);
        assert_eq!(i.vram, Some(3 << 20));
        assert_eq!(i.capacity["video"], 2);
        assert_eq!(i.engines, vec![("video".to_string(), 10)]);
        assert_eq!(parse_mem("5"), Some(5));
        assert_eq!(parse_mem("5 TiB"), None);
    }

    #[test]
    fn engine_util_from_deltas() {
        let t0 = Instant::now();
        let prev = ClientPrev {
            engines: [("gfx".to_string(), 0u64), ("video".to_string(), 0)].into(),
            cycles: HashMap::new(),
            at: t0,
            seen: 0,
        };
        // 0.5 s of gfx in 1 s = 50 %; 1.6 s of video over 2 engines = 80 %.
        let info = parse_fdinfo(
            "drm-client-id: 1\ndrm-engine-gfx: 500000000 ns\n\
             drm-engine-capacity-video: 2\ndrm-engine-video: 1600000000 ns\n",
        );
        let pct = info.util_since(&prev, t0 + Duration::from_secs(1)).unwrap();
        assert!((pct - 80.0).abs() < 0.01, "{pct}");
    }

    #[test]
    fn xe_cycles_util() {
        let prev = ClientPrev {
            engines: HashMap::new(),
            cycles: [("rcs".to_string(), (100u64, 1000u64))].into(),
            at: Instant::now(),
            seen: 0,
        };
        let info = parse_fdinfo(
            "drm-client-id: 3\ndrm-cycles-rcs: 350\ndrm-total-cycles-rcs: 2000\n\
             drm-cycles-bcs: 1\n",
        );
        assert_eq!(info.cycles_with_totals().len(), 1);
        let pct = info.util_since(&prev, Instant::now()).unwrap();
        assert!((pct - 25.0).abs() < 0.01, "{pct}");
    }

    #[test]
    fn card_nodes() {
        assert!(is_card_node("card0"));
        assert!(is_card_node("card12"));
        assert!(!is_card_node("card1-Virtual-1"));
        assert!(!is_card_node("renderD128"));
        assert!(!is_card_node("card"));
        assert_eq!(parse_hex_u16("0x73bf\n"), Some(0x73bf));
    }

    #[test]
    fn engines_are_sorted_into_kinds() {
        let by_name: HashMap<String, f32> = [
            ("gfx", 30.0),
            ("enc", 80.0),
            ("enc_1", 20.0),
            ("video", 40.0),
            ("video-enhance", 5.0),
            ("odd", 99.0),
        ]
        .into_iter()
        .map(|(name, pct)| (name.to_owned(), pct))
        .collect();
        let e = engines_by_kind(&by_name);
        assert_eq!(
            (e.render, e.encode, e.video),
            (Some(30.0), Some(80.0), Some(40.0))
        );
        assert_eq!((e.processing, e.compute, e.decode), (Some(5.0), None, None));
    }

    /// Fake DRM sysfs with an AMD card, its render node and a connector.
    #[test]
    fn discovers_fake_amd_card() {
        use std::fs;
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("flanager-drm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dev = root.join("devices/0000:03:00.0");
        let drv = root.join("drivers/amdgpu");
        fs::create_dir_all(dev.join("hwmon/hwmon5")).unwrap();
        fs::create_dir_all(&drv).unwrap();
        symlink(&drv, dev.join("driver")).unwrap();
        for (f, v) in [
            ("vendor", "0x1002"),
            ("device", "0x73bf"),
            ("gpu_busy_percent", "37"),
            ("mem_info_vram_used", "1073741824"),
            ("mem_info_vram_total", "17163091968"),
            ("hwmon/hwmon5/temp1_label", "edge"),
            ("hwmon/hwmon5/temp1_input", "52000"),
            ("hwmon/hwmon5/power1_average", "45000000"),
            ("hwmon/hwmon5/power1_cap", "203000000"),
            ("hwmon/hwmon5/fan1_input", "1180"),
            ("hwmon/hwmon5/pwm1", "102"),
            ("hwmon/hwmon5/freq1_input", "2100000000"),
            ("hwmon/hwmon5/freq2_input", "0"),
        ] {
            fs::write(dev.join(f), v).unwrap();
        }
        let drm = root.join("drm");
        for node in ["card0", "renderD128", "card0-DP-1"] {
            fs::create_dir_all(drm.join(node)).unwrap();
            symlink(&dev, drm.join(node).join("device")).unwrap();
        }

        let mut g = DrmGpus::discover_at(&drm);
        assert_eq!(g.nodes.get("renderD128"), Some(&0));
        assert!(g.fd.is_some());
        let r = g.read(Ask::Summary);
        assert_eq!(r.cards.len(), 1);
        assert_eq!(r.cards[0].name, "AMD GPU 0x73bf");
        assert_eq!(r.cards[0].util_pct, Some(37.0));
        assert_eq!(r.cards[0].vram, (Some(1 << 30), Some(17163091968)));
        assert!(!r.cards[0].is_nvidia && r.detail.is_none());
        let gpus = g
            .read(Ask::Detail {
                rows: Vec::new(),
                in_nvml: Vec::new(),
            })
            .detail
            .unwrap()
            .gpus;
        assert_eq!(gpus.len(), 1);
        let s = &gpus[0];
        assert_eq!(s.util_pct, Some(37.0));
        assert_eq!(s.vram_used_bytes, Some(1 << 30));
        assert_eq!(s.temp_c, Some(52.0));
        assert_eq!(s.power_watts, Some(45.0));
        assert_eq!(
            s.extra,
            GpuExtra {
                fan_pct: Some(40.0),
                fan_rpm: Some(1180),
                core_mhz: Some(2100.0),
                // The card is not clocking its memory, or does not say.
                mem_mhz: None,
                power_limit_watts: Some(203.0),
                // No process uses the card.
                engines: GpuEngines::default(),
            }
        );
        // No processes and full visibility: everything is unattributed.
        assert_eq!(s.unattributed_util_pct, Some(37.0));
        assert_eq!(s.unattributed_vram_bytes, Some(1 << 30));

        // Being reset: the last readings stay for a while.
        fs::remove_file(dev.join("gpu_busy_percent")).unwrap();
        assert_eq!(g.read(Ask::Summary).cards[0].util_pct, Some(37.0));
        g.cards[0].silent = Instant::now().checked_sub(HOLD);
        assert_eq!(g.read(Ask::Summary).cards[0].util_pct, None);

        // Gone, for example an external card that was unplugged.
        fs::remove_dir_all(&drm).unwrap();
        g.listed = Instant::now().checked_sub(RESCAN_CARDS).unwrap();
        assert!(g.read(Ask::Summary).cards.is_empty());
        let _ = fs::remove_dir_all(&root);
    }
}
