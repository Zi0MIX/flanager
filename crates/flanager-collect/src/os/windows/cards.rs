//! The graphics cards of this PC and their readings. They come from Windows
//! itself: load and memory from the WDDM counters ([`super::gpu`]),
//! temperature, power and clocks from the graphics kernel ([`super::kmt`]).
//! Those counters can miss CUDA programs entirely, so NVML, in its worker
//! process, adds the load it sees; it also tells how many watts an NVIDIA
//! card's 100% power stands for, the limit set on it, and how fast its fans
//! turn, which NVIDIA's driver does not tell Windows. Without the worker,
//! Windows' figures remain. A compute
//! card without a display driver (TCC mode) is no graphics adapter to
//! Windows, so all its readings are NVML's.
//!
//! Drivers are only asked about a card when [`Rest`] allows it, so that a
//! laptop's discrete GPU can power down. The sensors of each card are read on
//! a thread of its own, so that one stuck driver leaves the others alone.
//!
//! A driver update takes the adapter away and brings it back under another
//! LUID. Its card keeps its last readings meanwhile, for up to [`HOLD`].

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use super::gpu::{self, Adapter, AdapterWatch, PdhGpu, PdhGpuSample};
use super::kmt::{self, PciAddress, Sensors};
use super::sleep::{Access, Device, Rest};
use crate::device::{ANSWER_WAIT, DeviceThread, HOLD, Reader, Request};
use crate::gpu::nvml::{Awake, DeviceInfo};
use crate::gpu::worker::NvmlMonitor;
use flanager_proto::types::{GpuEngines, GpuExtra};

/// Several cards may have to be waited for within one [`ANSWER_WAIT`].
const SENSOR_WAIT: Duration = Duration::from_millis(ANSWER_WAIT.as_millis() as u64 / 4);

/// When NVML has not answered for this long, a card that still shows its load
/// is marked as frozen.
const NVML_LATE: Duration = Duration::from_secs(2);

/// How much to read.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Tier {
    /// Load and memory, kept by the graphics kernel: no device is woken.
    Summary,
    /// Also the sensors.
    Detail,
}

impl Request for Tier {
    fn kind(&self) -> u8 {
        *self as u8
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Card {
    pub name: String,
    pub luid: u64,
    pub pci: Option<PciAddress>,
    pub integrated: bool,
    pub util_pct: Option<f32>,
    pub vram_used: Option<u64>,
    pub vram_total: Option<u64>,
    pub temp_c: Option<f32>,
    pub power_watts: Option<f32>,
    /// Fan, clocks and power limit, read with the sensors.
    pub extra: GpuExtra,
    /// Load of each kind of engine, as Windows counts it.
    pub engines: GpuEngines,
    pub access: Access,
    /// Since when the readings are the last ones before the card went silent.
    pub frozen: Option<Instant>,
    /// Since when only temperature and power have not been answered.
    pub sensors_silent: Option<Instant>,
    /// NVML could not be asked, so load from CUDA programs may be missing.
    pub cuda_unknown: bool,
    /// Not every process using the card is known, so none of its use can be
    /// called unattributed.
    pub users_unknown: bool,
}

impl Card {
    fn silent(&self) -> bool {
        self.util_pct.is_none() && self.vram_used.is_none() && self.temp_c.is_none()
    }

    /// Forget the readings, not the card.
    pub fn clear(&mut self) {
        self.util_pct = None;
        self.vram_used = None;
        self.temp_c = None;
        self.power_watts = None;
        self.extra = GpuExtra::default();
        self.engines = GpuEngines::default();
    }

    fn is(&self, other: &Card) -> bool {
        match (self.pci, other.pci) {
            (Some(a), Some(b)) => a == b,
            _ => self.name == other.name,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Reading {
    pub cards: Vec<Card>,
    pub pdh: PdhGpuSample,
}

/// For [`crate::device::DeviceThread`].
pub fn open() -> Reader<Tier, Reading> {
    let mut cards = Cards::open();
    Box::new(move |tier| cards.read(tier))
}

struct Slot {
    adapter: Adapter,
    pci: Option<PciAddress>,
    device: Option<Device>,
    rest: Rest,
    access: Access,
    /// Asks the graphics kernel for the sensors, by LUID.
    sensors: DeviceThread<u64, Sensors>,
    sensors_silent: Option<Instant>,
    cuda_unknown: bool,
}

struct Cards {
    watch: AdapterWatch,
    slots: Vec<Slot>,
    pdh: Option<PdhGpu>,
    nvml: NvmlMonitor,
    nvml_generation: u64,
    /// Watts at 100% power.
    limits: HashMap<PciAddress, f32>,
    has_battery: bool,
    /// The NVIDIA adapters that Windows has listed at some time.
    listed: HashSet<PciAddress>,
    last: Vec<Card>,
}

impl Cards {
    fn open() -> Self {
        // Watch first: a change during the enumeration is then noticed.
        let mut watch = AdapterWatch::default();
        watch.changed(Instant::now());
        let slots = enumerate();
        let nvml = NvmlMonitor::supplement();
        Self {
            watch,
            pdh: open_pdh(&slots),
            slots,
            nvml_generation: nvml.generation(),
            nvml,
            limits: HashMap::new(),
            has_battery: super::sys::has_battery(),
            listed: HashSet::new(),
            last: Vec::new(),
        }
    }

    fn read(&mut self, tier: Tier) -> Reading {
        let now = Instant::now();
        let changed = self.follow_adapters(now);
        let mut pdh = match &mut self.pdh {
            Some(p) => p.sample().clone(),
            None => PdhGpuSample::default(),
        };
        self.allow_access(now, &mut pdh);
        let nvidia = self.slots.iter().filter(|s| s.adapter.nvidia);
        self.listed.extend(nvidia.clone().filter_map(|s| s.pci));
        // NVML may still know a card that Windows does not list. But when the
        // adapter has only gone, its driver is being replaced: stay away.
        let awake = if nvidia.count() > 0 || !self.listed.is_empty() || self.has_battery {
            awake(&self.slots)
        } else {
            Awake::All
        };
        self.nvml.tick(now, changed, &awake);
        if self.nvml.generation() != self.nvml_generation {
            self.nvml_generation = self.nvml.generation();
            self.limits
                .extend(self.nvml.devices().iter().filter_map(|d| {
                    Some((
                        kmt::parse_bus_id(d.bus_id.as_deref()?)?,
                        d.power_limit_watts?,
                    ))
                }));
        }

        let held = self.add_nvml(now, tier, &mut pdh);
        let unlisted = self.unlisted(now, &mut pdh);
        // What only NVML tells about the cards Windows lists.
        let from_nvml: Vec<GpuExtra> = self.slots.iter().map(|s| self.nvml_extra(s)).collect();
        let fresh = self
            .slots
            .iter_mut()
            .zip(from_nvml)
            .map(|(s, nvml)| {
                let a = &s.adapter;
                let (vram_used, vram_total) = a.vram(Some(&pdh));
                let asked = tier == Tier::Detail && s.access == Access::Open;
                let sensors = if asked {
                    let answer = s.sensors.ask(a.luid, SENSOR_WAIT);
                    // A driver that is being stopped answers without values.
                    let lost = match answer {
                        Some(v) if v.is_empty() => had_sensors(&self.last, s.pci),
                        Some(_) => false,
                        None => true,
                    };
                    s.sensors_silent = lost.then(|| s.sensors_silent.unwrap_or(now));
                    answer.unwrap_or_default()
                } else {
                    Sensors::default()
                };
                let Sensors {
                    temp_c, power_pct, ..
                } = sensors;
                let limit = s.pci.and_then(|p| self.limits.get(&p));
                let extra = if asked {
                    GpuExtra {
                        fan_rpm: sensors.fan_rpm,
                        core_mhz: sensors.core_mhz,
                        mem_mhz: sensors.mem_mhz,
                        ..nvml
                    }
                } else {
                    GpuExtra::default()
                };
                Card {
                    name: a.name.clone(),
                    luid: a.luid,
                    pci: s.pci,
                    integrated: a.is_integrated(),
                    util_pct: pdh.device_util.get(&a.luid).copied(),
                    engines: pdh.device_engines.get(&a.luid).copied().unwrap_or_default(),
                    vram_used,
                    vram_total,
                    temp_c,
                    power_watts: limit.zip(power_pct).map(|(l, p)| l * p / 100.0),
                    extra,
                    access: s.access,
                    frozen: None,
                    sensors_silent: s.sensors_silent.filter(|_| s.access == Access::Open),
                    cuda_unknown: s.cuda_unknown && s.access != Access::Down,
                    users_unknown: false,
                }
            })
            .chain(unlisted)
            .collect();
        self.last = hold(std::mem::take(&mut self.last), fresh, tier, now);
        for (luid, since) in held {
            if now.saturating_duration_since(since) >= NVML_LATE
                && let Some(c) = self.last.iter_mut().find(|c| c.luid == luid)
            {
                c.frozen.get_or_insert(since);
            }
        }
        Reading {
            cards: self.last.clone(),
            pdh,
        }
    }

    /// Decide which cards may be asked anything this time.
    fn allow_access(&mut self, now: Instant, pdh: &mut PdhGpuSample) {
        // Also a desktop on a UPS; its card is then only left alone while idle.
        let laptop = self.has_battery && self.slots.iter().any(|s| s.adapter.is_integrated());
        for s in self.slots.iter_mut().filter(|s| !s.adapter.is_integrated()) {
            let known = pdh.device_util.get(&s.adapter.luid).copied();
            s.access = s.rest.access(
                now,
                laptop,
                s.device.and_then(Device::powered_down),
                known.is_some_and(|u| u > 0.0),
                vram_in_use(pdh, &s.adapter),
            );
            if s.access == Access::Down {
                pdh.device_util.entry(s.adapter.luid).or_insert(0.0);
            }
        }
    }

    /// Complete the load in `pdh` with NVML's. Returns the adapters that show
    /// NVML's last reading because it is not answering, and since when.
    fn add_nvml(
        &mut self,
        now: Instant,
        tier: Tier,
        pdh: &mut PdhGpuSample,
    ) -> Vec<(u64, Instant)> {
        // The slot of each device that may be asked.
        let slots: Vec<Option<usize>> = self
            .nvml
            .devices()
            .iter()
            .map(|d| {
                let slot = self.slot_of(d)?;
                (self.slots[slot].access == Access::Open).then_some(slot)
            })
            .collect();
        let asleep: Vec<bool> = slots
            .iter()
            .zip(self.nvml.devices())
            .map(|(slot, d)| slot.is_none() && !self.is_unlisted(d))
            .collect();
        self.nvml.refresh(tier == Tier::Detail, &asleep);
        // A card counts as looked at when NVML has answered for it, or when
        // there is no answer to expect: reading its sensors on and on would
        // keep it awake.
        // Look again when the next worker may do better.
        let fresh = self.nvml.take_fresh();
        let next = self.nvml.next_start(now);
        for (i, s) in self.slots.iter_mut().enumerate() {
            if s.access != Access::Open {
                continue;
            }
            let expected = s.adapter.nvidia
                && (self.nvml.starting() || self.nvml.ready() && slots.contains(&Some(i)));
            // The last reading will do until it expires, and the first one
            // may take a moment.
            let known = slots.iter().position(|d| *d == Some(i)).is_some_and(|d| {
                let since = self.nvml.silent_since(d);
                self.nvml.load(d).0.is_some()
                    || since.is_some_and(|t| now.saturating_duration_since(t) < NVML_LATE)
            });
            if known || !self.nvml.starting() {
                s.cuda_unknown = s.adapter.nvidia && !known;
            }
            if tier == Tier::Detail && !expected {
                let next = next.filter(|_| s.adapter.nvidia);
                s.rest.unanswered(now, vram_in_use(pdh, &s.adapter), next);
            }
        }
        let mut held = Vec::new();
        for (i, slot) in slots.into_iter().enumerate() {
            let Some(slot) = slot.map(|s| &mut self.slots[s]) else {
                continue;
            };
            let luid = slot.adapter.luid;
            let (util, procs) = self.nvml.load(i);
            if fresh[i] {
                let vram = vram_in_use(pdh, &slot.adapter);
                let load = util.is_some_and(|u| u > 0.0);
                slot.rest.answered(now, vram, load, self.nvml.computing(i));
            }
            let known = pdh.device_util.get(&luid).copied();
            if let Some(since) = self.nvml.silent_since(i) {
                // Not for a card that Windows has lost as well.
                let Some(known) = known else { continue };
                if util.is_some_and(|u| u > known) {
                    held.push((luid, since));
                }
            }
            pdh.add_nvml(luid, util, procs);
        }
        held
    }

    /// Fan speed and power limit of the card in `slot`, as NVML last read
    /// them: nothing for a card it does not know or was not allowed to ask.
    fn nvml_extra(&self, slot: &Slot) -> GpuExtra {
        let mut devices = self.nvml.devices().iter();
        let device = devices.position(|d| {
            let pci = d.bus_id.as_deref().and_then(kmt::parse_bus_id);
            pci.is_some() && pci == slot.pci
        });
        let read = device.and_then(|d| self.nvml.extra(d)).unwrap_or_default();
        GpuExtra {
            fan_pct: read.fan_pct,
            power_limit_watts: read.power_limit_watts,
            ..Default::default()
        }
    }

    /// The adapter that is this NVML device.
    fn slot_of(&self, d: &DeviceInfo) -> Option<usize> {
        let pci = kmt::parse_bus_id(d.bus_id.as_deref()?)?;
        self.slots.iter().position(|s| s.pci == Some(pci))
    }

    /// Whether only NVML knows this device, and not just because its adapter
    /// is away while the driver restarts. On a laptop such a card is left
    /// alone, as nothing tells whether it sleeps.
    fn is_unlisted(&self, d: &DeviceInfo) -> bool {
        let mut nvidia = self.slots.iter().filter(|s| s.adapter.nvidia);
        let pci = d.bus_id.as_deref().and_then(kmt::parse_bus_id);
        !self.has_battery
            && pci.is_some_and(|p| !self.listed.contains(&p))
            && nvidia.all(|s| s.pci.is_some())
    }

    /// The cards that only NVML knows; their processes are added to `pdh`.
    fn unlisted(&self, now: Instant, pdh: &mut PdhGpuSample) -> Vec<Card> {
        let mut out = Vec::new();
        for (i, d) in self.nvml.devices().iter().enumerate() {
            let Some(stats) = self.nvml.stats(i).filter(|_| self.is_unlisted(d)) else {
                continue;
            };
            // Windows counts its LUIDs up from zero.
            let luid = u64::MAX - i as u64;
            pdh.add_nvml(luid, stats.util_pct, self.nvml.load(i).1);
            for (pid, bytes) in self.nvml.process_vram(i) {
                pdh.proc_vram.entry(pid).or_default().push((luid, bytes));
            }
            let late = |t: &Instant| {
                let silent = now.saturating_duration_since(*t);
                (NVML_LATE..HOLD).contains(&silent)
            };
            out.push(Card {
                name: stats.name.clone(),
                luid,
                pci: d.bus_id.as_deref().and_then(kmt::parse_bus_id),
                util_pct: stats.util_pct,
                vram_used: stats.vram_used_bytes,
                vram_total: stats.vram_total_bytes,
                temp_c: stats.temp_c,
                power_watts: stats.power_watts,
                extra: self.nvml.extra(i).unwrap_or_default(),
                frozen: self.nvml.silent_since(i).filter(late),
                users_unknown: !self.nvml.processes_known(i),
                ..Default::default()
            });
        }
        out
    }

    /// Notice adapters that came, went or restarted. Returns whether any did.
    fn follow_adapters(&mut self, now: Instant) -> bool {
        // While a card is silent, look for its return on every reading.
        let silent = self.last.iter().any(|c| c.frozen.is_some());
        if !self.watch.changed(now) && !silent {
            return false;
        }
        let slots = enumerate();
        let ids = |list: &[Slot]| -> Vec<_> {
            list.iter()
                .map(|s| (s.adapter.luid, s.pci, s.device))
                .collect()
        };
        if ids(&slots) == ids(&self.slots) {
            return false;
        }
        tracing::info!(adapters = slots.len(), "graphics adapters changed");
        // The counters pick up new adapters by themselves; only the choice
        // of adapters whose shared memory counts is fixed.
        if self.pdh.is_none() || integrated(&slots) != integrated(&self.slots) {
            self.pdh = open_pdh(&slots);
        }
        self.slots = slots;
        true
    }
}

/// The NVIDIA cards that NVML may open.
fn awake(slots: &[Slot]) -> Awake {
    let mut nvidia: Vec<_> = slots
        .iter()
        .filter(|s| s.adapter.nvidia)
        .map(|s| (s.pci, s.access))
        .collect();
    nvidia.sort_by_key(|(pci, _)| *pci);
    Awake::Only {
        of: nvidia.len(),
        cards: (0..nvidia.len())
            .filter(|&i| nvidia[i].1 == Access::Open)
            .collect(),
    }
}

/// Whether the card at this address still shows a temperature or its power.
fn had_sensors(last: &[Card], pci: Option<PciAddress>) -> bool {
    last.iter()
        .any(|c| pci.is_some() && c.pci == pci && (c.temp_c.is_some() || c.power_watts.is_some()))
}

/// Memory of its own that a card has in use, according to Windows.
fn vram_in_use(pdh: &PdhGpuSample, a: &Adapter) -> u64 {
    pdh.adapter_vram.get(&a.luid).copied().unwrap_or(0)
}

fn enumerate() -> Vec<Slot> {
    gpu::enum_adapters()
        .into_iter()
        .map(|adapter| {
            let pci = kmt::pci_address(adapter.luid);
            Slot {
                adapter,
                pci,
                device: pci.and_then(Device::display_adapter),
                rest: Rest::default(),
                access: Access::Open,
                sensors: DeviceThread::new("flanager-gpu-sensors", || Box::new(kmt::sensors)),
                sensors_silent: None,
                cuda_unknown: false,
            }
        })
        .collect()
}

fn integrated(slots: &[Slot]) -> Vec<u64> {
    slots
        .iter()
        .filter(|s| s.adapter.is_integrated())
        .map(|s| s.adapter.luid)
        .collect()
}

fn open_pdh(slots: &[Slot]) -> Option<PdhGpu> {
    if slots.is_empty() {
        return None;
    }
    PdhGpu::new(integrated(slots))
}

/// `fresh`, except that a card which has just gone silent or missing keeps
/// what it showed in `last`, for up to [`HOLD`].
fn hold(last: Vec<Card>, fresh: Vec<Card>, tier: Tier, now: Instant) -> Vec<Card> {
    let mut out = fresh;
    let mut matched = vec![false; out.len()];
    for (at, old) in last.into_iter().enumerate() {
        let new = (0..out.len()).find(|&i| !matched[i] && out[i].is(&old));
        if let Some(i) = new {
            matched[i] = true;
            if !out[i].silent() {
                let keep = match out[i].sensors_silent {
                    Some(t) => now.saturating_duration_since(t) < HOLD,
                    // Not asked this time, but there should it go silent.
                    None => tier == Tier::Summary || out[i].access != Access::Open,
                };
                if keep && out[i].access != Access::Down {
                    out[i].temp_c = old.temp_c;
                    out[i].power_watts = old.power_watts;
                    out[i].extra = old.extra;
                }
                continue;
            }
        }
        let since = old.frozen.unwrap_or(now);
        if old.silent() || now.duration_since(since) >= HOLD {
            continue;
        }
        match new {
            Some(i) => {
                let new = std::mem::take(&mut out[i]);
                out[i] = Card {
                    luid: new.luid,
                    pci: new.pci.or(old.pci),
                    frozen: Some(since),
                    ..old
                };
            }
            None => {
                let at = at.min(out.len());
                matched.insert(at, true);
                out.insert(
                    at,
                    Card {
                        frozen: Some(since),
                        ..old
                    },
                );
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn card(name: &str, bus: u32, luid: u64) -> Card {
        Card {
            name: name.into(),
            luid,
            pci: Some((bus, 0, 0)),
            vram_total: Some(100),
            ..Default::default()
        }
    }

    fn live(name: &str, bus: u32, luid: u64, util: f32) -> Card {
        Card {
            util_pct: Some(util),
            vram_used: Some(10),
            temp_c: Some(50.0),
            power_watts: Some(20.0),
            extra: GpuExtra {
                fan_pct: Some(30.0),
                core_mhz: Some(2100.0),
                ..Default::default()
            },
            ..card(name, bus, luid)
        }
    }

    #[test]
    fn a_restarting_driver_freezes_its_card_only() {
        let t = Instant::now();
        let s = |n| t + Duration::from_secs(n);
        let both = vec![live("A", 1, 10, 30.0), live("B", 2, 20, 40.0)];
        let cards = hold(Vec::new(), both.clone(), Tier::Detail, t);
        assert_eq!(cards, both);

        // The counters of A's old LUID are gone, the adapter still listed.
        let cards = hold(
            cards,
            vec![card("A", 1, 10), live("B", 2, 20, 41.0)],
            Tier::Detail,
            s(1),
        );
        assert_eq!(cards[0].util_pct, Some(30.0));
        assert_eq!(cards[0].power_watts, Some(20.0));
        assert_eq!(cards[0].frozen, Some(s(1)));
        assert_eq!((cards[1].util_pct, cards[1].frozen), (Some(41.0), None));

        // Then the adapter is missing: same place, same readings.
        let cards = hold(cards, vec![live("B", 2, 20, 42.0)], Tier::Detail, s(5));
        assert_eq!(cards.len(), 2);
        assert_eq!((&*cards[0].name, cards[0].frozen), ("A", Some(s(1))));
        assert_eq!(cards[1].util_pct, Some(42.0));

        // Back under a new LUID: live again.
        let back = vec![live("A", 1, 11, 5.0), live("B", 2, 20, 43.0)];
        assert_eq!(hold(cards.clone(), back.clone(), Tier::Detail, s(9)), back);

        // Or not back in time: no longer shown as if it were there.
        let cards = hold(cards, vec![live("B", 2, 20, 44.0)], Tier::Detail, s(31));
        assert_eq!(cards, [live("B", 2, 20, 44.0)]);
    }

    #[test]
    fn a_card_that_stays_silent_ends_up_without_readings() {
        let t = Instant::now();
        let silent = || vec![card("A", 1, 10)];
        let cards = hold(vec![live("A", 1, 10, 30.0)], silent(), Tier::Detail, t);
        assert!(cards[0].frozen.is_some());
        let cards = hold(cards, silent(), Tier::Detail, t + HOLD);
        assert_eq!(cards, silent());
        // And is not frozen again later.
        assert_eq!(hold(cards, silent(), Tier::Detail, t + HOLD * 2), silent());
    }

    #[test]
    fn identical_cards_are_told_apart_by_slot() {
        let t = Instant::now();
        let last = vec![live("X", 1, 10, 1.0), live("X", 2, 20, 2.0)];
        let cards = hold(last, vec![live("X", 2, 20, 3.0)], Tier::Detail, t);
        assert_eq!(cards[0].pci, Some((1, 0, 0)));
        assert!(cards[0].frozen.is_some() && cards[1].frozen.is_none());
        assert_eq!(cards[1].util_pct, Some(3.0));
    }

    #[test]
    fn a_resting_card_keeps_its_sensors_and_a_sleeping_one_has_none() {
        let t = Instant::now();
        let left_alone = |access| Card {
            util_pct: Some(0.0),
            access,
            ..card("A", 1, 10)
        };
        let last = vec![live("A", 1, 10, 0.0)];
        let resting = hold(
            last.clone(),
            vec![left_alone(Access::Resting)],
            Tier::Detail,
            t,
        );
        assert_eq!(resting[0].temp_c, Some(50.0));
        for tier in [Tier::Summary, Tier::Detail] {
            let down = hold(last.clone(), vec![left_alone(Access::Down)], tier, t);
            assert_eq!(down, [left_alone(Access::Down)]);
        }
    }

    #[test]
    fn sensors_that_hang_leave_the_load_alone() {
        let t = Instant::now();
        let hanging = |util| Card {
            temp_c: None,
            power_watts: None,
            extra: GpuExtra::default(),
            sensors_silent: Some(t),
            ..live("A", 1, 10, util)
        };
        let last = vec![live("A", 1, 10, 30.0)];
        let cards = hold(last, vec![hanging(31.0)], Tier::Detail, t);
        assert_eq!(
            (cards[0].util_pct, cards[0].temp_c, cards[0].frozen),
            (Some(31.0), Some(50.0), None)
        );
        assert_eq!(cards[0].extra.fan_pct, Some(30.0));
        for tier in [Tier::Summary, Tier::Detail] {
            let cards = hold(cards.clone(), vec![hanging(32.0)], tier, t + HOLD);
            assert_eq!((cards[0].util_pct, cards[0].temp_c), (Some(32.0), None));
            assert!(cards[0].extra.is_empty());
        }
    }

    #[test]
    fn only_a_card_that_showed_sensors_can_lose_them() {
        let last = [live("A", 1, 10, 30.0), card("B", 2, 20)];
        assert!(had_sensors(&last, Some((1, 0, 0))));
        assert!(!had_sensors(&last, Some((2, 0, 0))));
        assert!(!had_sensors(&last, None));
    }

    #[test]
    fn sensors_seen_earlier_are_there_when_a_card_freezes() {
        let t = Instant::now();
        let summary = Card {
            temp_c: None,
            power_watts: None,
            extra: GpuExtra::default(),
            ..live("A", 1, 10, 9.0)
        };
        let cards = hold(
            vec![live("A", 1, 10, 30.0)],
            vec![summary],
            Tier::Summary,
            t,
        );
        assert_eq!(
            (cards[0].util_pct, cards[0].temp_c),
            (Some(9.0), Some(50.0))
        );
        let cards = hold(cards, vec![], Tier::Detail, t);
        assert_eq!(cards[0].temp_c, Some(50.0));
    }
}
