//! Temperature and power of a graphics adapter from the Windows graphics
//! kernel (`D3DKMTQueryAdapterInfo`, the source of Task Manager's GPU
//! temperature). These are system calls: no vendor code is loaded, for any
//! vendor.

use windows::Wdk::Graphics::Direct3D::{
    D3DKMT_ADAPTER_PERFDATA, D3DKMT_ADAPTERADDRESS, D3DKMT_CLOSEADAPTER,
    D3DKMT_OPENADAPTERFROMLUID, D3DKMT_QUERYADAPTERINFO, D3DKMTCloseAdapter,
    D3DKMTOpenAdapterFromLuid, D3DKMTQueryAdapterInfo, KMTQAITYPE_ADAPTERADDRESS,
    KMTQAITYPE_ADAPTERPERFDATA, KMTQUERYADAPTERINFOTYPE,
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
        let mut data = T::default();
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

/// The LUID to pass to [`temperature_and_power`].
impl crate::device::Request for u64 {}

pub fn pci_address(luid: u64) -> Option<PciAddress> {
    // SAFETY: the structure documented for this query.
    let a: D3DKMT_ADAPTERADDRESS = unsafe { Handle::open(luid)?.query(KMTQAITYPE_ADAPTERADDRESS) }?;
    // All ones: not a PCI device.
    (a.BusNumber != u32::MAX).then_some((a.BusNumber, a.DeviceNumber, a.FunctionNumber))
}

/// `(temperature in °C, power in percent of the board's limit)`.
pub fn temperature_and_power(luid: u64) -> (Option<f32>, Option<f32>) {
    // SAFETY: the structure documented for this query. Its first field, the
    // index in a linked adapter, stays 0.
    let data: Option<D3DKMT_ADAPTER_PERFDATA> =
        Handle::open(luid).and_then(|h| unsafe { h.query(KMTQAITYPE_ADAPTERPERFDATA) });
    data.map_or((None, None), |d| interpret(d.Temperature, d.Power))
}

/// Both are in tenths, and 0 where the driver does not measure them (Intel).
fn interpret(temperature: u32, power: u32) -> (Option<f32>, Option<f32>) {
    let tenths = |v: u32, max: u32| (1..=max).contains(&v).then_some(v as f32 / 10.0);
    (tenths(temperature, 1500), tenths(power, 5000))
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
        assert_eq!(interpret(451, 65), (Some(45.1), Some(6.5)));
        assert_eq!(interpret(0, 0), (None, None));
        assert_eq!(interpret(u32::MAX, u32::MAX), (None, None));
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
        assert_eq!(temperature_and_power(gone), (None, None));
    }
}
