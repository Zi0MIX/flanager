//! Temperature, power, fan and clocks of a graphics adapter from the Windows
//! graphics kernel (`D3DKMTQueryAdapterInfo`, the source of Task Manager's
//! GPU temperature). These are system calls: no vendor code is loaded, for
//! any vendor.

use windows::Wdk::Graphics::Direct3D::{
    D3DKMT_ADAPTER_PERFDATA, D3DKMT_ADAPTERADDRESS, D3DKMT_CLOSEADAPTER, D3DKMT_NODE_PERFDATA,
    D3DKMT_OPENADAPTERFROMLUID, D3DKMT_QUERYADAPTERINFO, D3DKMTCloseAdapter,
    D3DKMTOpenAdapterFromLuid, D3DKMTQueryAdapterInfo, KMTQAITYPE_ADAPTERADDRESS,
    KMTQAITYPE_ADAPTERPERFDATA, KMTQAITYPE_NODEPERFDATA, KMTQUERYADAPTERINFOTYPE,
};
use windows::Win32::Foundation::LUID;

/// PCI bus, device and function.
pub type PciAddress = (u32, u32, u32);

/// An open adapter. Only held for the length of a query, so it is never in
/// the way of a driver that wants to go.
struct Handle(u32);

impl Handle {
    fn open(luid: u64) -> Option<Self> {
        let mut open = D3DKMT_OPENADAPTERFROMLUID {
            AdapterLuid: LUID {
                LowPart: luid as u32,
                HighPart: (luid >> 32) as i32,
            },
            hAdapter: 0,
        };
        // SAFETY: in/out pointer to a local struct.
        unsafe { D3DKMTOpenAdapterFromLuid(&mut open) }
            .is_ok()
            .then_some(Self(open.hAdapter))
    }

    /// # Safety
    /// `T` must be the plain-data structure documented for `kind`.
    unsafe fn query<T: Default>(&self, kind: KMTQUERYADAPTERINFOTYPE) -> Option<T> {
        // SAFETY: as for this function.
        unsafe { self.query_with(kind, T::default()) }
    }

    /// [`Self::query`] for a structure that also says what is asked.
    ///
    /// # Safety
    /// `T` must be the plain-data structure documented for `kind`.
    unsafe fn query_with<T>(&self, kind: KMTQUERYADAPTERINFOTYPE, mut data: T) -> Option<T> {
        let mut query = D3DKMT_QUERYADAPTERINFO {
            hAdapter: self.0,
            Type: kind,
            pPrivateDriverData: (&raw mut data).cast(),
            PrivateDriverDataSize: size_of::<T>() as u32,
        };
        // SAFETY: the buffer is `T`, whose size is passed along.
        unsafe { D3DKMTQueryAdapterInfo(&mut query) }
            .is_ok()
            .then_some(data)
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let close = D3DKMT_CLOSEADAPTER { hAdapter: self.0 };
        // SAFETY: closes the handle opened above.
        let _ = unsafe { D3DKMTCloseAdapter(&close) };
    }
}

/// The LUID to pass to [`sensors`].
impl crate::device::Request for u64 {}

pub fn pci_address(luid: u64) -> Option<PciAddress> {
    // SAFETY: the structure documented for this query.
    let a: D3DKMT_ADAPTERADDRESS = unsafe { Handle::open(luid)?.query(KMTQAITYPE_ADAPTERADDRESS) }?;
    // All ones: not a PCI device.
    (a.BusNumber != u32::MAX).then_some((a.BusNumber, a.DeviceNumber, a.FunctionNumber))
}

/// What the graphics kernel knows of an adapter's sensors. A driver that
/// does not measure something reports 0 for it, which is `None` here.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Sensors {
    pub temp_c: Option<f32>,
    /// In percent of the board's limit.
    pub power_pct: Option<f32>,
    /// `None` also for a fan that stands still.
    pub fan_rpm: Option<u32>,
    /// Clock of the 3D engine.
    pub core_mhz: Option<f32>,
    pub mem_mhz: Option<f32>,
}

impl Sensors {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

pub fn sensors(luid: u64) -> Sensors {
    let Some(adapter) = Handle::open(luid) else {
        return Sensors::default();
    };
    // SAFETY: the structures documented for these queries. The index in a
    // linked adapter stays 0, and so does the node: the 3D engine.
    let (perf, node) = unsafe {
        (
            adapter.query::<D3DKMT_ADAPTER_PERFDATA>(KMTQAITYPE_ADAPTERPERFDATA),
            adapter.query_with(KMTQAITYPE_NODEPERFDATA, D3DKMT_NODE_PERFDATA::default()),
        )
    };
    let perf = perf.unwrap_or_default();
    interpret(
        perf.Temperature,
        perf.Power,
        perf.FanRPM,
        node.map_or(0, |n| n.Frequency),
        perf.MemoryFrequency,
    )
}

/// Temperature and power are in tenths, the clocks in Hz.
fn interpret(temperature: u32, power: u32, fan: u32, core_hz: u64, mem_hz: u64) -> Sensors {
    let tenths = |v: u32, max: u32| (1..=max).contains(&v).then_some(v as f32 / 10.0);
    let mhz = |hz: u64| {
        (1..=100_000_000_000)
            .contains(&hz)
            .then_some(hz as f32 / 1e6)
    };
    Sensors {
        temp_c: tenths(temperature, 1500),
        power_pct: tenths(power, 5000),
        fan_rpm: (1..=100_000).contains(&fan).then_some(fan),
        core_mhz: mhz(core_hz),
        mem_mhz: mhz(mem_hz),
    }
}

/// NVML's bus id (`00000000:25:00.0`, hexadecimal) as an address.
pub fn parse_bus_id(id: &str) -> Option<PciAddress> {
    let (rest, function) = id.trim().rsplit_once('.')?;
    let mut parts = rest.rsplit(':');
    let device = parts.next()?;
    let bus = parts.next()?;
    let hex = |s| u32::from_str_radix(s, 16).ok();
    Some((hex(bus)?, hex(device)?, hex(function)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_and_unsupported_values() {
        assert_eq!(
            interpret(451, 65, 1200, 210_000_000, 405_000_000),
            Sensors {
                temp_c: Some(45.1),
                power_pct: Some(6.5),
                fan_rpm: Some(1200),
                core_mhz: Some(210.0),
                mem_mhz: Some(405.0),
            }
        );
        assert!(interpret(0, 0, 0, 0, 0).is_empty());
        assert!(interpret(u32::MAX, u32::MAX, u32::MAX, u64::MAX, u64::MAX).is_empty());
    }

    #[test]
    fn bus_ids() {
        assert_eq!(parse_bus_id("00000000:25:00.0"), Some((0x25, 0, 0)));
        assert_eq!(parse_bus_id("0000:0a:1f.3"), Some((10, 31, 3)));
        assert_eq!(parse_bus_id("nonsense"), None);
    }

    #[test]
    fn an_adapter_that_is_gone_has_no_readings() {
        let gone = 0x7fff_ffff_ffff_fff0;
        assert_eq!(pci_address(gone), None);
        assert!(sensors(gone).is_empty());
    }
}
