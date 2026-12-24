//! OS-native providers layered on top of the `sysinfo` baseline.
//!
//! Each platform module exposes an `OsProvider` with the same inherent API:
//!
//! ```ignore
//! impl OsProvider {
//!     fn new(cfg: &CollectorConfig) -> Self;
//!     /// Fill in or correct static host info (GPU names, OS version string).
//!     fn refine_static(&mut self, info: &mut HostStaticInfo);
//!     /// True when the provider supplies NIC totals and the interface list
//!     /// itself; the baseline then skips its own network refresh. Asked once,
//!     /// right after `new`.
//!     fn native_network(&self) -> bool;
//!     /// The full process table, or `None` to let the baseline use sysinfo.
//!     /// Called at the start of each detail sample (twice, 300 ms apart, when
//!     /// the previous call is over 3 s old, so CPU% has a fresh base). Rows
//!     /// carry CPU% of one core and I/O rates over the time since the
//!     /// previous call, `start_time_unix` equal to what
//!     /// `sysinfo::Process::start_time` reports (the kill path checks it),
//!     /// and `ProcessContext::Host`; `detail` refines the context. Once it
//!     /// returns `None` the baseline stops asking and uses sysinfo for good.
//!     fn native_processes(&mut self) -> Option<Vec<ProcessRow>>;
//!     /// Called on every sample, summary or detail. Must be cheap (no process
//!     /// enumeration). Fills disk totals, CPU temperature, GPU max, running
//!     /// container count, and `process_count` when `procs_fresh` is false.
//!     /// `elapsed` is seconds since the previous sample (`None` on the first).
//!     /// With `detail_follows` the GPU figures may be left to `detail`.
//!     fn summary(&mut self, s: &mut HostSummary, elapsed: Option<f64>, procs_fresh: bool, detail_follows: bool);
//!     /// Called after `summary` on detail samples, with `d` pre-filled by the
//!     /// baseline (processes from `native_processes` or sysinfo). Adds
//!     /// devices, GPUs, sensors, process provenance, per-process GPU and
//!     /// thread counts, containers and notes; corrects baseline guesses.
//!     fn detail(&mut self, d: &mut HostDetail, elapsed: Option<f64>);
//! }
//! ```
//!
//! On Windows the module also exports `terminate_process(pid, start_time_unix)`,
//! which [`crate::kill_process`] uses instead of sysinfo.

#[cfg(target_os = "linux")]
pub(crate) mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::OsProvider;

#[cfg(windows)]
pub(crate) mod windows;
#[cfg(windows)]
pub(crate) use windows::{OsProvider, terminate_process};

#[cfg(not(any(target_os = "linux", windows)))]
mod other;
#[cfg(not(any(target_os = "linux", windows)))]
pub(crate) use other::OsProvider;
