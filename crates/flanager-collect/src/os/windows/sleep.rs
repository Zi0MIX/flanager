//! Cards that power themselves down, such as a laptop's discrete GPU.
//!
//! Asking the driver of a sleeping card anything wakes it, and asking an
//! awake one every second keeps it from falling asleep. But Windows' own
//! counters, which touch no device, can miss CUDA programs, so a card must
//! not be taken for idle on their word alone. [`Rest`] decides when to ask:
//! never while the card is powered down, always while it is in use, and in
//! between only now and then, or when its memory use changes, which no
//! starting program can avoid.

use std::time::{Duration, Instant};

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_GETIDLIST_FILTER_CLASS, CM_GETIDLIST_FILTER_PRESENT, CM_Get_DevNode_PropertyW,
    CM_Get_DevNode_Status, CM_Get_Device_ID_List_SizeW, CM_Get_Device_ID_ListW,
    CM_LOCATE_DEVNODE_NORMAL, CM_Locate_DevNodeW, CR_SUCCESS, DN_STARTED,
};
use windows::Win32::Devices::Properties::{
    DEVPKEY_Device_Address, DEVPKEY_Device_BusNumber, DEVPKEY_Device_PowerData, DEVPROPTYPE,
};
use windows::Win32::Foundation::DEVPROPKEY;
use windows::core::{PCWSTR, w};

use super::kmt::PciAddress;

/// An idle card is asked this often. Long enough for it to power down in
/// between.
const CHECK: Duration = Duration::from_secs(60);
/// A card counts as in use for this long after it last had any load, so
/// that a program which works in bursts is not lost between them.
const BUSY: Duration = Duration::from_secs(30);
/// Memory use moving by less than this is no program starting.
const VRAM_CHANGE: u64 = 16 << 20;

/// How a card may be read right now.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum Access {
    #[default]
    Open,
    /// Idle and left alone, so that it can power down.
    Resting,
    /// Left alone because Windows does not tell whether it is powered down.
    Unsure,
    /// Powered down: it cannot have any load.
    Down,
}

#[derive(Debug, Default)]
pub struct Rest {
    /// The card has been powered down before, so it may be again.
    sleeps: bool,
    /// The last answer from the driver: when, and the memory in use then.
    checked: Option<(Instant, u64)>,
    /// Check again before [`CHECK`] is over.
    sooner: Option<Duration>,
    /// When the driver last reported any load.
    busy: Option<Instant>,
    /// A compute program had the card open. It cannot power down then, and
    /// the program may start working at any time.
    compute: bool,
}

impl Rest {
    /// `down` is the power state as far as it is known, `load` whether
    /// Windows sees any, `vram` the memory in use according to Windows.
    pub fn access(
        &mut self,
        now: Instant,
        laptop: bool,
        down: Option<bool>,
        load: bool,
        vram: u64,
    ) -> Access {
        if down == Some(true) {
            *self = Self {
                sleeps: true,
                ..Self::default()
            };
            return Access::Down;
        }
        if load || !(laptop || self.sleeps) {
            return Access::Open;
        }
        if down.is_none() {
            return Access::Unsure;
        }
        let Some((at, vram_then)) = self.checked else {
            return Access::Open;
        };
        let since = |t| now.saturating_duration_since(t);
        if self.compute
            || self.busy.is_some_and(|t| since(t) < BUSY)
            || vram.abs_diff(vram_then) >= VRAM_CHANGE
            || since(at) >= self.sooner.unwrap_or(CHECK)
        {
            Access::Open
        } else {
            Access::Resting
        }
    }

    /// The driver was asked, or there is nobody to ask, and nothing is known
    /// about its load. What was known of it before stands. `next` is when
    /// there may be an answer.
    pub fn unanswered(&mut self, now: Instant, vram: u64, next: Option<Duration>) {
        self.checked = Some((now, vram));
        self.sooner = next.filter(|d| *d < CHECK);
    }

    /// The driver has answered.
    pub fn answered(&mut self, now: Instant, vram: u64, load: bool, compute: bool) {
        self.checked = Some((now, vram));
        self.sooner = None;
        self.compute = compute;
        if load {
            self.busy = Some(now);
        }
    }
}

/// A device as the Plug and Play manager knows it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Device(u32);

impl Device {
    /// The present display adapter at this address.
    pub fn display_adapter(pci: PciAddress) -> Option<Self> {
        display_adapters().into_iter().find(|d| {
            let address = (pci.1 << 16) | pci.2;
            d.number(&DEVPKEY_Device_BusNumber) == Some(pci.0)
                && d.number(&DEVPKEY_Device_Address) == Some(address)
        })
    }

    /// Whether the device is in a low-power state: "Current power state" in
    /// Device Manager. The Plug and Play manager keeps track of it, so this
    /// touches neither the device nor its driver. Unknown while no driver
    /// runs it: one that restarts turns its card off as well, but a card that
    /// sleeps stays started.
    pub fn powered_down(self) -> Option<bool> {
        // CM_POWER_DATA: its size, then PD_MostRecentPowerState.
        let data: [u32; 14] = self.property(&DEVPKEY_Device_PowerData)?;
        is_low_power(data[1]).filter(|_| self.started())
    }

    fn started(self) -> bool {
        let (mut status, mut problem) = Default::default();
        // SAFETY: out pointers to locals.
        let done = unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, self.0, 0) };
        done == CR_SUCCESS && status.contains(DN_STARTED)
    }

    fn number(self, key: &DEVPROPKEY) -> Option<u32> {
        self.property::<1>(key).map(|[n]| n)
    }

    /// A property that is exactly `N` numbers long.
    fn property<const N: usize>(self, key: &DEVPROPKEY) -> Option<[u32; N]> {
        let mut data = [0u32; N];
        let mut size = size_of_val(&data) as u32;
        let mut kind = DEVPROPTYPE::default();
        // SAFETY: the buffer is `size` bytes long, and any bytes are valid
        // numbers.
        let done = unsafe {
            CM_Get_DevNode_PropertyW(
                self.0,
                key,
                &mut kind,
                Some(data.as_mut_ptr().cast()),
                &mut size,
                0,
            )
        };
        (done == CR_SUCCESS && size as usize == size_of_val(&data)).then_some(data)
    }
}

/// `DEVICE_POWER_STATE`: 1 is D0, fully on; 2 to 4 are D1 to D3.
fn is_low_power(state: u32) -> Option<bool> {
    match state {
        1 => Some(false),
        2..=4 => Some(true),
        _ => None,
    }
}

fn display_adapters() -> Vec<Device> {
    /// `GUID_DEVCLASS_DISPLAY`.
    const CLASS: PCWSTR = w!("{4d36e968-e325-11ce-bfc1-08002be10318}");
    const FILTER: u32 = CM_GETIDLIST_FILTER_CLASS | CM_GETIDLIST_FILTER_PRESENT;
    let mut len = 0;
    // SAFETY: out pointer to a local, then a buffer passed with its length.
    let ids = unsafe {
        if CM_Get_Device_ID_List_SizeW(&mut len, CLASS, FILTER) != CR_SUCCESS {
            return Vec::new();
        }
        let mut ids = vec![0u16; len as usize];
        if CM_Get_Device_ID_ListW(CLASS, &mut ids, FILTER) != CR_SUCCESS {
            return Vec::new();
        }
        ids
    };
    ids.split_inclusive(|&c| c == 0)
        .filter(|id| id.len() > 1 && id.ends_with(&[0]))
        .filter_map(|id| {
            let mut device = 0;
            // SAFETY: `id` ends with NUL and outlives the call.
            let found = unsafe {
                CM_Locate_DevNodeW(&mut device, PCWSTR(id.as_ptr()), CM_LOCATE_DEVNODE_NORMAL)
            };
            (found == CR_SUCCESS).then_some(Device(device))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const G: u64 = 1 << 30;

    fn s(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn a_sleeping_card_is_never_asked() {
        let t = Instant::now();
        let mut r = Rest::default();
        for n in 0..300 {
            assert_eq!(r.access(t + s(n), true, Some(true), false, 0), Access::Down);
        }
        // Someone else woke it: find out what for.
        assert_eq!(
            r.access(t + s(300), true, Some(false), false, 0),
            Access::Open
        );
    }

    #[test]
    fn an_idle_card_gets_time_to_fall_asleep() {
        let t = Instant::now();
        let mut r = Rest::default();
        assert_eq!(r.access(t, true, Some(false), false, 0), Access::Open);
        r.answered(t, 0, false, false);
        for n in 1..60 {
            let a = r.access(t + s(n), true, Some(false), false, n);
            assert_eq!(a, Access::Resting, "{n}");
        }
        assert_eq!(
            r.access(t + s(60), true, Some(false), false, 0),
            Access::Open
        );
    }

    #[test]
    fn a_starting_program_is_noticed_at_once() {
        let t = Instant::now();
        let mut r = Rest::default();
        r.answered(t, 0, false, false);
        let at = |r: &mut Rest, n, load, vram| r.access(t + s(n), true, Some(false), load, vram);
        // CUDA, which Windows does not count: only its memory shows.
        assert_eq!(at(&mut r, 1, false, G), Access::Open);
        // Graphics, which it does.
        assert_eq!(at(&mut r, 1, true, 0), Access::Open);
        assert_eq!(at(&mut r, 1, false, 0), Access::Resting);
    }

    #[test]
    fn a_compute_program_is_followed_through_its_pauses() {
        let t = Instant::now();
        let mut r = Rest::default();
        for n in 0..1000 {
            let a = r.access(t + s(n), true, Some(false), false, G);
            assert_eq!(a, Access::Open, "{n}");
            r.answered(t + s(n), G, n < 5, true);
        }
        // It ends. Once that is known, the card may rest.
        assert_eq!(
            r.access(t + s(1000), true, Some(false), false, 0),
            Access::Open
        );
        r.answered(t + s(1000), 0, false, false);
        assert_eq!(
            r.access(t + s(1001), true, Some(false), false, 0),
            Access::Resting
        );
    }

    #[test]
    fn a_driver_without_answers_does_not_keep_the_card_awake() {
        let t = Instant::now();
        let mut r = Rest::default();
        r.unanswered(t, 0, None);
        assert_eq!(
            r.access(t + s(1), true, Some(false), false, 0),
            Access::Resting
        );
        // NVML's next attempt is due earlier than the usual check.
        r.unanswered(t, G, Some(s(5)));
        let at = |r: &mut Rest, n| r.access(t + s(n), true, Some(false), false, G);
        assert_eq!(at(&mut r, 4), Access::Resting);
        assert_eq!(at(&mut r, 5), Access::Open);
        // A compute program was seen on it.
        r.answered(t + s(2), 0, false, true);
        r.unanswered(t + s(3), 0, None);
        assert_eq!(
            r.access(t + s(4), true, Some(false), false, 0),
            Access::Open
        );
    }

    #[test]
    fn load_is_followed_for_a_while() {
        let t = Instant::now();
        let mut r = Rest::default();
        r.answered(t, 0, true, false);
        assert_eq!(
            r.access(t + s(29), true, Some(false), false, 0),
            Access::Open
        );
        r.answered(t + s(29), 0, false, false);
        assert_eq!(
            r.access(t + s(30), true, Some(false), false, 0),
            Access::Resting
        );
    }

    #[test]
    fn other_cards_are_always_read_until_one_is_seen_asleep() {
        let t = Instant::now();
        let mut r = Rest::default();
        r.answered(t, 0, false, false);
        assert_eq!(r.access(t, false, Some(false), false, 0), Access::Open);
        assert_eq!(r.access(t, false, None, false, 0), Access::Open);
        assert_eq!(r.access(t, false, Some(true), false, 0), Access::Down);
        r.answered(t, 0, false, false);
        assert_eq!(r.access(t, false, Some(false), false, 0), Access::Resting);
    }

    #[test]
    fn an_unknown_power_state_is_not_taken_for_awake() {
        let mut r = Rest::default();
        let t = Instant::now();
        assert_eq!(r.access(t, true, None, false, 0), Access::Unsure);
        assert_eq!(r.access(t, true, None, true, 0), Access::Open);
        assert_eq!(is_low_power(0), None);
        assert_eq!(is_low_power(1), Some(false));
        assert_eq!(is_low_power(4), Some(true));
    }

    /// The graphics kernel and the Plug and Play manager must mean the same
    /// card by an address. Says nothing on a PC without a PCI graphics card.
    #[test]
    fn every_graphics_card_has_a_power_state() {
        for adapter in super::super::gpu::enum_adapters() {
            if let Some(pci) = super::super::kmt::pci_address(adapter.luid) {
                // A driver that is just being installed has none.
                let Some(device) = Device::display_adapter(pci) else {
                    eprintln!("{} has no device", adapter.name);
                    continue;
                };
                assert!(device.powered_down().is_some());
            }
        }
        assert_eq!(Device::display_adapter((u32::MAX, 0, 0)), None);
    }
}
