//! Host metric collectors for flanager.
//!
//! [`SystemCollector`] uses `sysinfo` as a portable baseline and layers
//! OS-native providers (`os::linux`, `os::windows`) on top for data that
//! `sysinfo` lacks or gets wrong: per-device disk I/O, link state, GPUs,
//! temperatures, process provenance (Docker/WSL/VM) and containers.
//!
//! Every optional provider degrades to `None` instead of reporting zeros.

use std::time::{SystemTime, UNIX_EPOCH};

pub use flanager_proto::types::*;

mod baseline;
pub mod docker;
pub mod gpu;
mod inspect;
mod kill;
mod mounts;
mod os;
pub mod util;
#[cfg(windows)]
pub mod winsec;

pub use baseline::SystemCollector;
pub use inspect::inspect_process;
pub use kill::kill_process;
#[cfg(target_os = "linux")]
pub use os::linux::cpu::serve as serve_sensors;
#[cfg(all(windows, target_arch = "x86_64"))]
pub use os::windows::ryzen::{SensorService, installed as ryzen_installed, worker as ryzen_worker};

/// Where to find the Docker Engine API.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum DockerEndpoint {
    /// `/var/run/docker.sock` on Linux, `\\.\pipe\docker_engine` on Windows,
    /// used only when present.
    #[default]
    Default,
    Disabled,
    Custom(String),
}

impl DockerEndpoint {
    /// Parse the `docker_endpoint` config value: absent = default, `""` = off.
    pub fn from_config(value: Option<&str>) -> Self {
        match value {
            None => DockerEndpoint::Default,
            Some("") => DockerEndpoint::Disabled,
            Some(v) => DockerEndpoint::Custom(v.to_string()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CollectorConfig {
    pub host_id: String,
    pub docker: DockerEndpoint,
}

/// A source of host metrics.
///
/// `sample_summary` is called at 1 Hz and must stay cheap: it must not
/// enumerate processes. `sample_detail` returns the full snapshot, including
/// a fresh summary. Rates are computed over the time since the previous call
/// of either method.
pub trait Collector: Send {
    fn static_info(&self) -> HostStaticInfo;
    fn sample_summary(&mut self) -> HostSummary;
    fn sample_detail(&mut self) -> HostDetail;
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
