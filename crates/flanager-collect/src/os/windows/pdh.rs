//! Minimal wrapper over the Performance Data Helper (PDH) API.
//!
//! Counters are added by their English names (`PdhAddEnglishCounterW`) so the
//! agent works on localized Windows installs. Wildcard instances (`(*)`) are
//! re-enumerated by PDH on every collection, so new processes and disks show
//! up without rebuilding the query. Rate counters need two collections; the
//! first read after creating a query yields no items.

use windows::Win32::System::Performance::{
    PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT, PDH_FMT_COUNTERVALUE_ITEM_W,
    PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA, PdhAddEnglishCounterW, PdhCloseQuery,
    PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW,
};
use windows::core::{HSTRING, PCWSTR};

/// Do not clamp percentage counters at 100 (summed engine counters may
/// legitimately exceed it before we normalize).
const PDH_FMT_NOCAP100: u32 = 0x0000_8000;
const ERROR_SUCCESS: u32 = 0;

pub struct Query {
    h: PDH_HQUERY,
}

// SAFETY: PDH query handles are not tied to the creating thread; the
// collector owns the query and never shares it between threads concurrently.
unsafe impl Send for Query {}

impl Query {
    pub fn open() -> Option<Self> {
        let mut h = PDH_HQUERY::default();
        // SAFETY: out-pointer to a local handle.
        let st = unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut h) };
        (st == ERROR_SUCCESS).then_some(Self { h })
    }

    /// Add a counter by its English path, e.g. `\PhysicalDisk(*)\% Idle Time`.
    /// Returns `None` when the counter object does not exist on this host
    /// (for example GPU counters on a machine without a WDDM 2.x driver).
    pub fn add(&self, path: &str) -> Option<Counter> {
        let mut h = PDH_HCOUNTER::default();
        let wide = HSTRING::from(path);
        // SAFETY: valid query handle, NUL-terminated path, out-pointer.
        let st = unsafe { PdhAddEnglishCounterW(self.h, &wide, 0, &mut h) };
        if st != ERROR_SUCCESS {
            tracing::debug!("PDH counter {path} unavailable (0x{st:08X})");
            return None;
        }
        Some(Counter { h, buf: Vec::new() })
    }

    /// Collect a new sample for every counter in the query.
    pub fn collect(&self) -> bool {
        // SAFETY: valid query handle.
        unsafe { PdhCollectQueryData(self.h) == ERROR_SUCCESS }
    }
}

impl Drop for Query {
    fn drop(&mut self) {
        // SAFETY: handle owned by us; closing also frees its counters.
        unsafe {
            PdhCloseQuery(self.h);
        }
    }
}

/// A counter inside a [`Query`]. It must not outlive its query; the provider
/// keeps both in the same struct and drops them together.
pub struct Counter {
    h: PDH_HCOUNTER,
    /// Reused result buffer (`u64` for 8-byte alignment of the item array).
    buf: Vec<u64>,
}

// SAFETY: see `Query`.
unsafe impl Send for Counter {}

impl Counter {
    /// Visit every instance with valid data from the last collection as
    /// `(instance name, value)`. Returns `false` when no data is available.
    pub fn for_each(&mut self, mut f: impl FnMut(&[u16], f64)) -> bool {
        let fmt = PDH_FMT(PDH_FMT_DOUBLE.0 | PDH_FMT_NOCAP100);
        for _ in 0..3 {
            let mut size = 0u32;
            let mut count = 0u32;
            // SAFETY: size query with no buffer.
            let st =
                unsafe { PdhGetFormattedCounterArrayW(self.h, fmt, &mut size, &mut count, None) };
            if st != PDH_MORE_DATA {
                return false;
            }
            let words = (size as usize).div_ceil(8) + 1;
            if self.buf.len() < words {
                self.buf.resize(words, 0);
            }
            let mut size = (self.buf.len() * 8) as u32;
            let items = self.buf.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
            // SAFETY: the buffer holds `size` bytes, aligned for the item type.
            let st = unsafe {
                PdhGetFormattedCounterArrayW(self.h, fmt, &mut size, &mut count, Some(items))
            };
            if st == PDH_MORE_DATA {
                // Instances appeared between the two calls; size again.
                continue;
            }
            if st != ERROR_SUCCESS {
                return false;
            }
            // SAFETY: PDH wrote `count` items at the start of the buffer; their
            // name pointers point into the same buffer, which we do not touch
            // until the loop ends.
            let items = unsafe { std::slice::from_raw_parts(items, count as usize) };
            for item in items {
                let status = item.FmtValue.CStatus;
                if status != PDH_CSTATUS_VALID_DATA && status != PDH_CSTATUS_NEW_DATA {
                    continue;
                }
                if item.szName.is_null() {
                    continue;
                }
                // SAFETY: NUL-terminated string inside the buffer; the union
                // holds a double because we asked for PDH_FMT_DOUBLE.
                let (name, value) =
                    unsafe { (item.szName.as_wide(), item.FmtValue.Anonymous.doubleValue) };
                if value.is_finite() {
                    f(name, value);
                }
            }
            return true;
        }
        false
    }
}

/// Lossy UTF-16 to `String`, for instance names that are kept.
pub fn to_string(w: &[u16]) -> String {
    String::from_utf16_lossy(w)
}
