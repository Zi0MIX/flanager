//! GPU providers shared across platforms.
//!
//! [`nvml`] wraps NVIDIA's NVML (loaded dynamically, so hosts without the
//! driver simply report no NVIDIA data) and [`worker`] runs it in a process
//! of its own, so a driver update cannot take the agent down. It is used only
//! for what the operating system does not tell. The helpers here implement the
//! "honest attribution" rule used by every GPU source: device load that no
//! verified native host process accounts for is reported as *unattributed*
//! (typically WSL2/VM paravirtualized compute) instead of being pinned on an
//! unrelated host process.

pub(crate) mod nvml;
pub mod worker;

/// Shown while a device does not answer, `since` some time.
pub(crate) fn silent_note(name: &str, since: std::time::Instant) -> String {
    let showing = if since.elapsed() < crate::device::HOLD {
        "showing the last readings"
    } else {
        "there are no readings"
    };
    format!(
        "{name}: the graphics driver is not answering (it may be restarting or updating); {showing}."
    )
}

const ASLEEP: &str =
    " is powered down; it is not read until it wakes, so the agent does not keep it awake.";

/// Why a card that is powered down has no temperature and the like.
pub(crate) fn asleep_note(name: &str) -> String {
    format!("{name}{ASLEEP}")
}

/// Whether `note` is an agent's [`asleep_note`], so that a viewer can show
/// such a card as asleep and not as one without readings.
pub fn is_asleep_note(note: &str) -> bool {
    note.ends_with(ASLEEP)
}

/// Device utilization not owned by any verified native host process.
///
/// `device` is the device-level utilization. `host_procs` is the per-process
/// utilization of every verified native host PID on that device, or `None`
/// when the per-process source is unavailable. Returns `None` unless both
/// sides are known; the result is clamped to `0.0..=100.0`.
pub fn unattributed_util<I>(device: Option<f32>, host_procs: Option<I>) -> Option<f32>
where
    I: IntoIterator<Item = f32>,
{
    let device = device?;
    let host: f32 = host_procs?.into_iter().map(|v| v.max(0.0)).sum();
    Some((device - host).clamp(0.0, 100.0))
}

/// Device memory not owned by any verified native host process.
///
/// `host_procs` yields each verified native host PID's usage on that device;
/// a single unknown (`None`) value makes the host side unknown, because a
/// partial sum would overstate the unattributed share. Returns `None` unless
/// both sides are known; never negative.
pub fn unattributed_vram<I>(device: Option<u64>, host_procs: Option<I>) -> Option<u64>
where
    I: IntoIterator<Item = Option<u64>>,
{
    let device = device?;
    let mut host = 0u64;
    for v in host_procs? {
        host = host.saturating_add(v?);
    }
    Some(device.saturating_sub(host))
}

/// Host-level dedicated VRAM for `HostSummary`: `(used, total)` summed over
/// the GPUs that report both values with a non-zero total. A GPU missing
/// either side is left out of both sums, so used never counts memory whose
/// capacity is unknown. `(None, None)` when no GPU qualifies.
pub fn vram_totals<I>(gpus: I) -> (Option<u64>, Option<u64>)
where
    I: IntoIterator<Item = (Option<u64>, Option<u64>)>,
{
    let mut sum: Option<(u64, u64)> = None;
    for (used, total) in gpus {
        if let (Some(u), Some(t)) = (used, total.filter(|t| *t > 0)) {
            let (su, st) = sum.unwrap_or((0, 0));
            sum = Some((su.saturating_add(u), st.saturating_add(t)));
        }
    }
    match sum {
        Some((u, t)) => (Some(u), Some(t)),
        None => (None, None),
    }
}

/// Host-level GPU memory: dedicated VRAM when any GPU reports it;
/// otherwise the memory of integrated GPUs (carve-out plus shared system
/// memory), so a laptop's discrete card is not diluted by the iGPU's share
/// of system RAM.
pub fn host_gpu_memory<D, S>(dedicated: D, integrated: S) -> (Option<u64>, Option<u64>)
where
    D: IntoIterator<Item = (Option<u64>, Option<u64>)>,
    S: IntoIterator<Item = (Option<u64>, Option<u64>)>,
{
    match vram_totals(dedicated) {
        (None, None) => vram_totals(integrated),
        t => t,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vram_totals_sum_only_complete_gpus() {
        const G: u64 = 1 << 30;
        assert_eq!(vram_totals([]), (None, None));
        // Integrated GPUs and unknown readings report nothing.
        assert_eq!(
            vram_totals([(None, None), (Some(G), None), (None, Some(8 * G))]),
            (None, None)
        );
        // A zero capacity is not dedicated memory.
        assert_eq!(vram_totals([(Some(0), Some(0))]), (None, None));
        assert_eq!(
            vram_totals([(Some(0), Some(8 * G))]),
            (Some(0), Some(8 * G))
        );
        // Two discrete cards add up; the incomplete one is skipped on both sides.
        assert_eq!(
            vram_totals([
                (Some(3 * G), Some(12 * G)),
                (Some(G), Some(8 * G)),
                (Some(5 * G), None),
            ]),
            (Some(4 * G), Some(20 * G))
        );
    }

    #[test]
    fn host_memory_prefers_dedicated() {
        const G: u64 = 1 << 30;
        let igpu = [(Some(G), Some(16 * G))];
        assert_eq!(
            host_gpu_memory([(Some(2 * G), Some(8 * G))], igpu),
            (Some(2 * G), Some(8 * G))
        );
        assert_eq!(host_gpu_memory([], igpu), (Some(G), Some(16 * G)));
        // A discrete GPU with unknown usage falls back to the iGPU.
        assert_eq!(
            host_gpu_memory([(None, Some(8 * G))], igpu),
            (Some(G), Some(16 * G))
        );
        assert_eq!(host_gpu_memory([], []), (None, None));
    }

    #[test]
    fn util_needs_both_sides() {
        assert_eq!(unattributed_util(None, Some([10.0])), None);
        assert_eq!(unattributed_util(Some(50.0), None::<[f32; 0]>), None);
    }

    #[test]
    fn util_subtracts_and_clamps() {
        // A WSL2 CUDA job: device busy, no host process owns it.
        assert_eq!(unattributed_util(Some(97.0), Some([0.0, 2.0])), Some(95.0));
        // No host processes at all still counts as a known (empty) side.
        assert_eq!(
            unattributed_util(Some(40.0), Some(Vec::<f32>::new())),
            Some(40.0)
        );
        // Sampling skew can make the per-process sum exceed the device value.
        assert_eq!(unattributed_util(Some(30.0), Some([20.0, 25.0])), Some(0.0));
        // Negative noise in a source is ignored rather than inflating the result.
        assert_eq!(unattributed_util(Some(30.0), Some([-5.0])), Some(30.0));
    }

    #[test]
    fn vram_unknown_process_makes_host_unknown() {
        assert_eq!(
            unattributed_vram(Some(8 << 30), Some([Some(1 << 30), None])),
            None
        );
        assert_eq!(unattributed_vram(None, Some([Some(1)])), None);
        assert_eq!(unattributed_vram(Some(1), None::<[Option<u64>; 0]>), None);
    }

    #[test]
    fn vram_subtracts_and_saturates() {
        assert_eq!(
            unattributed_vram(Some(8 << 30), Some([Some(1 << 30), Some(1 << 30)])),
            Some(6 << 30)
        );
        assert_eq!(unattributed_vram(Some(100), Some([Some(500)])), Some(0));
        assert_eq!(unattributed_vram(Some(100), Some([])), Some(100));
    }
}
