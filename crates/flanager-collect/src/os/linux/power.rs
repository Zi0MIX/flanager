//! Runtime power management awareness.
//!
//! Reading a GPU's sysfs attributes or querying it through NVML can wake it
//! from runtime suspend, and polling every second keeps resetting its
//! autosuspend timer, so a laptop's discrete GPU would never power down
//! while the agent runs. Devices with runtime PM enabled are therefore never
//! touched while suspended, and in the background tier they are read no more
//! often than twice their autosuspend delay, which leaves them time to go
//! idle. Readings while someone watches the host's detail view are not
//! throttled, but still skip a suspended device.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::{read_trim, read_u64};

/// Background poll interval when the device does not report its delay.
const MIN_BACKGROUND_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub(super) struct RuntimePm {
    status: PathBuf,
    background_interval: Duration,
    last_read: Option<Instant>,
}

impl RuntimePm {
    /// `Some` when `dev` (a sysfs device directory) has runtime PM enabled.
    pub fn probe(dev: &Path) -> Option<Self> {
        let power = dev.join("power");
        if read_trim(power.join("control")).as_deref() != Some("auto") {
            return None;
        }
        let status = power.join("runtime_status");
        read_trim(&status)?;
        let delay = read_u64(power.join("autosuspend_delay_ms"))
            .map(Duration::from_millis)
            .unwrap_or_default();
        Some(Self {
            status,
            background_interval: (delay * 2).max(MIN_BACKGROUND_INTERVAL),
            last_read: None,
        })
    }

    /// Suspended or on its way there: reading it would wake it up.
    pub fn asleep(&self) -> bool {
        matches!(
            read_trim(&self.status).as_deref(),
            Some("suspended" | "suspending")
        )
    }

    /// Whether a background (summary-tier) read may happen now. Marks the
    /// read when it does.
    pub fn may_poll(&mut self, now: Instant) -> bool {
        if self.asleep() {
            return false;
        }
        if self
            .last_read
            .is_some_and(|t| now.duration_since(t) < self.background_interval)
        {
            return false;
        }
        self.last_read = Some(now);
        true
    }

    /// Whether a read for a watching client may happen now.
    pub fn may_read_watched(&mut self, now: Instant) -> bool {
        if self.asleep() {
            return false;
        }
        self.last_read = Some(now);
        true
    }
}

/// Runtime PM state of an optional device (`None`: always readable).
pub(super) fn poll_allowed(pm: &mut Option<RuntimePm>, now: Instant, watching: bool) -> bool {
    match pm {
        None => true,
        Some(pm) if watching => pm.may_read_watched(now),
        Some(pm) => pm.may_poll(now),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(tag: &str, control: &str, status: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("flanager-pm-{tag}-{}", std::process::id()));
        let p = d.join("power");
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("control"), format!("{control}\n")).unwrap();
        std::fs::write(p.join("runtime_status"), format!("{status}\n")).unwrap();
        std::fs::write(p.join("autosuspend_delay_ms"), "5000\n").unwrap();
        d
    }

    #[test]
    fn always_on_devices_are_not_managed() {
        let d = dev("on", "on", "active");
        assert!(RuntimePm::probe(&d).is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn suspended_device_is_never_read() {
        let d = dev("sleep", "auto", "suspended");
        let mut pm = Some(RuntimePm::probe(&d).unwrap());
        let now = Instant::now();
        assert!(!poll_allowed(&mut pm, now, false));
        assert!(!poll_allowed(&mut pm, now, true));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn active_device_is_polled_slower_than_its_autosuspend_delay() {
        let d = dev("active", "auto", "active");
        let mut pm = Some(RuntimePm::probe(&d).unwrap());
        let t0 = Instant::now();
        assert!(poll_allowed(&mut pm, t0, false));
        assert!(!poll_allowed(&mut pm, t0 + Duration::from_secs(1), false));
        assert!(!poll_allowed(&mut pm, t0 + Duration::from_secs(9), false));
        assert!(poll_allowed(&mut pm, t0 + Duration::from_secs(10), false));
        // A watching client reads every time.
        assert!(poll_allowed(&mut pm, t0 + Duration::from_secs(11), true));
        assert!(poll_allowed(&mut pm, t0 + Duration::from_secs(12), true));
        let _ = std::fs::remove_dir_all(&d);
    }
}
