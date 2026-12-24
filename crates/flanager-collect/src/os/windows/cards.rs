//! The graphics cards of this PC and their readings. They come from Windows
//! itself: load and memory from the WDDM counters ([`super::gpu`]),
//! temperature and power from the graphics kernel ([`super::kmt`]). Those
//! counters can miss CUDA programs entirely, so NVML, in its worker process,
//! adds the load it sees; it also tells how many watts an NVIDIA card's 100%
//! power stands for. Without the worker, Windows' figures remain.
//!
//! A driver update takes the adapter away and brings it back under another
//! LUID. Its card keeps its last readings meanwhile, for up to [`HOLD`].

use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::gpu::{self, Adapter, AdapterWatch, PdhGpu, PdhGpuSample};
use super::kmt::{self, PciAddress};
use crate::device::{HOLD, Reader};
use crate::gpu::worker::NvmlMonitor;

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
    /// Since when the readings are the last ones before the card went silent.
    pub frozen: Option<Instant>,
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
        self.frozen = None;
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

struct Cards {
    watch: AdapterWatch,
    adapters: Vec<(Adapter, Option<PciAddress>)>,
    pdh: Option<PdhGpu>,
    nvml: NvmlMonitor,
    nvml_generation: u64,
    /// Watts at 100% power.
    limits: HashMap<PciAddress, f32>,
    has_battery: bool,
    last: Vec<Card>,
}

impl Cards {
    fn open() -> Self {
        // Watch first: a change during the enumeration is then noticed.
        let mut watch = AdapterWatch::default();
        watch.changed(Instant::now());
        let adapters = enumerate();
        let nvml = NvmlMonitor::supplement();
        Self {
            watch,
            pdh: open_pdh(&adapters),
            adapters,
            nvml_generation: nvml.generation(),
            nvml,
            limits: HashMap::new(),
            has_battery: super::sys::has_battery(),
            last: Vec::new(),
        }
    }

    fn read(&mut self, tier: Tier) -> Reading {
        let now = Instant::now();
        let changed = self.follow_adapters(now);
        self.nvml.tick(now, changed);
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

        let mut pdh = match &mut self.pdh {
            Some(p) => p.sample().clone(),
            None => PdhGpuSample::default(),
        };
        let held = self.add_nvml(tier, &mut pdh);
        let fresh = self
            .adapters
            .iter()
            .map(|(a, pci)| {
                let (vram_used, vram_total) = a.vram(Some(&pdh));
                let (temp_c, power_pct) = match tier {
                    Tier::Summary => (None, None),
                    Tier::Detail => kmt::temperature_and_power(a.luid),
                };
                let limit = pci.and_then(|p| self.limits.get(&p));
                Card {
                    name: a.name.clone(),
                    luid: a.luid,
                    pci: *pci,
                    integrated: a.is_integrated(),
                    util_pct: pdh.device_util.get(&a.luid).copied(),
                    vram_used,
                    vram_total,
                    temp_c,
                    power_watts: limit.zip(power_pct).map(|(l, p)| l * p / 100.0),
                    frozen: None,
                }
            })
            .collect();
        self.last = hold(std::mem::take(&mut self.last), fresh, tier, now);
        if let Some(since) = self.nvml.silent_since()
            && now.saturating_duration_since(since) >= NVML_LATE
        {
            for c in self.last.iter_mut().filter(|c| held.contains(&c.luid)) {
                c.frozen.get_or_insert(since);
            }
        }
        Reading {
            cards: self.last.clone(),
            pdh,
        }
    }

    /// Complete the load in `pdh` with NVML's. Returns the adapters that show
    /// NVML's last reading because it is not answering.
    fn add_nvml(&mut self, tier: Tier, pdh: &mut PdhGpuSample) -> Vec<u64> {
        // NVML would wake a laptop's discrete GPU that is powered down. That
        // is only done where another GPU can run the display meanwhile.
        let may_sleep = self.has_battery && self.adapters.iter().any(|(a, _)| a.is_integrated());
        let cards: Vec<Option<(u64, bool)>> = self
            .nvml
            .devices()
            .iter()
            .map(|d| {
                let pci = kmt::parse_bus_id(d.bus_id.as_deref()?)?;
                let (a, _) = self.adapters.iter().find(|(_, p)| *p == Some(pci))?;
                let busy = pdh.device_util.get(&a.luid).is_some_and(|u| *u > 0.0);
                Some((a.luid, may_sleep && !busy))
            })
            .collect();
        let asleep: Vec<bool> = cards.iter().map(|c| c.is_none_or(|(_, a)| a)).collect();
        self.nvml.refresh(tier == Tier::Detail, &asleep);
        let silent = self.nvml.silent_since().is_some();
        let mut held = Vec::new();
        for (i, card) in cards.into_iter().enumerate() {
            let Some((luid, false)) = card else { continue };
            let (util, procs) = self.nvml.load(i);
            let known = pdh.device_util.get(&luid).copied();
            if silent {
                // Not for a card that Windows has lost as well.
                let Some(known) = known else { continue };
                if util.is_some_and(|u| u > known) {
                    held.push(luid);
                }
            }
            pdh.add_nvml(luid, util, procs);
        }
        held
    }

    /// Notice adapters that came, went or restarted. Returns whether any did.
    fn follow_adapters(&mut self, now: Instant) -> bool {
        // While a card is silent, look for its return on every reading.
        let silent = self.last.iter().any(|c| c.frozen.is_some());
        if !self.watch.changed(now) && !silent {
            return false;
        }
        let adapters = enumerate();
        let ids = |list: &[(Adapter, Option<PciAddress>)]| -> Vec<_> {
            list.iter().map(|(a, pci)| (a.luid, *pci)).collect()
        };
        if ids(&adapters) == ids(&self.adapters) {
            return false;
        }
        tracing::info!(adapters = adapters.len(), "graphics adapters changed");
        // The counters pick up new adapters by themselves; only the choice
        // of adapters whose shared memory counts is fixed.
        if self.pdh.is_none() || integrated(&adapters) != integrated(&self.adapters) {
            self.pdh = open_pdh(&adapters);
        }
        self.adapters = adapters;
        true
    }
}

fn enumerate() -> Vec<(Adapter, Option<PciAddress>)> {
    gpu::enum_adapters()
        .into_iter()
        .map(|a| {
            let pci = kmt::pci_address(a.luid);
            (a, pci)
        })
        .collect()
}

fn integrated(adapters: &[(Adapter, Option<PciAddress>)]) -> Vec<u64> {
    adapters
        .iter()
        .filter(|(a, _)| a.is_integrated())
        .map(|(a, _)| a.luid)
        .collect()
}

fn open_pdh(adapters: &[(Adapter, Option<PciAddress>)]) -> Option<PdhGpu> {
    if adapters.is_empty() {
        return None;
    }
    PdhGpu::new(integrated(adapters))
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
                if tier == Tier::Summary {
                    // Not asked this time, but there should it go silent.
                    out[i].temp_c = old.temp_c;
                    out[i].power_watts = old.power_watts;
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
    fn sensors_seen_earlier_are_there_when_a_card_freezes() {
        let t = Instant::now();
        let summary = Card {
            temp_c: None,
            power_watts: None,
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
