//! What deserves attention: sustained capacity pressure, sustained busy
//! devices, stale data and failures, one reason per host.
//!
//! Utilization alone is never a fault (a build box at 100% GPU is working),
//! so busy CPU or GPU is informational. Capacity (RAM, GPU memory, mounts)
//! warns. Flags need the condition to hold for [`HOLD_MS`] and clear only
//! after [`CLEAR_MS`] at least [`MARGIN`] points below the threshold, so a
//! value hovering at the line does not flicker. Evaluated once per new
//! sample, never per frame.

use std::collections::VecDeque;

use flanager_proto::{HostDetail, HostSummary};

use crate::model::{ConnState, Freshness};

const HOLD_MS: u64 = 30_000;
const CLEAR_MS: u64 = 10_000;
const MARGIN: f32 = 3.0;

pub const RAM_WARN: f32 = 90.0;
pub const RAM_BAD: f32 = 97.0;
pub const GPU_MEM_WARN: f32 = 90.0;
pub const BUSY: f32 = 90.0;
pub const MOUNT_WARN: f32 = 90.0;
pub const MOUNT_BAD: f32 = 97.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Info,
    Warn,
    Bad,
}

/// Which part of the UI a finding points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Connection,
    Cpu,
    Ram,
    Gpu,
    GpuMem,
    Storage,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Finding {
    pub severity: Severity,
    pub target: Target,
    pub text: String,
    /// The same without naming the part, for that part's own heading.
    pub brief: String,
}

/// What a part of the host is marked with: how serious, and a few words.
pub type Mark = (Severity, String);

/// The findings about the parts in `targets` as one mark for their heading,
/// as serious as the worst of them. Mounts are counted: each has its own
/// line below the heading.
pub fn mark(found: &[Finding], targets: &[Target]) -> Option<Mark> {
    let mine = || found.iter().filter(|f| targets.contains(&f.target));
    let severity = mine().map(|f| f.severity).max()?;
    let mounts = mine().filter(|f| f.target == Target::Storage).count();
    let mut parts: Vec<String> = mine()
        .filter(|f| f.target != Target::Storage)
        .map(|f| f.brief.clone())
        .collect();
    if mounts > 0 {
        parts.push(format!("{mounts} nearly full"));
    }
    Some((severity, parts.join(" · ")))
}

/// Findings about the host as a whole, which no part of it can carry.
pub fn general(found: &[Finding]) -> impl Iterator<Item = &Finding> {
    found.iter().filter(|f| f.target == Target::Connection)
}

/// A condition that must hold for a while to count, with hysteresis.
#[derive(Debug, Default, Clone)]
struct Sustained {
    above_since: Option<u64>,
    below_since: Option<u64>,
    active: bool,
}

impl Sustained {
    fn update(&mut self, ts: u64, value: Option<f32>, enter: f32) {
        let Some(v) = value else {
            *self = Self::default();
            return;
        };
        if v >= enter {
            self.below_since = None;
            let since = *self.above_since.get_or_insert(ts);
            if ts.saturating_sub(since) >= HOLD_MS {
                self.active = true;
            }
        } else {
            self.above_since = None;
            if v < enter - MARGIN {
                let since = *self.below_since.get_or_insert(ts);
                if ts.saturating_sub(since) >= CLEAR_MS {
                    self.active = false;
                }
            } else {
                self.below_since = None;
            }
        }
    }

    /// Seconds the value has been at or above the threshold, while active.
    fn active_for(&self, now_ts: u64) -> Option<u64> {
        self.active
            .then(|| self.above_since.map(|s| now_ts.saturating_sub(s) / 1000))
            .flatten()
    }
}

/// Per-host evaluation state, fed with each new summary.
#[derive(Debug, Default, Clone)]
pub struct HostWatch {
    last_ts: Option<u64>,
    last_revision: Option<u64>,
    ram_warn: Sustained,
    ram_bad: Sustained,
    gpu_mem: Sustained,
    cpu_busy: Sustained,
    gpu_busy: Sustained,
    ram_pct: Option<f32>,
    gpu_mem_pct: Option<f32>,
}

fn pct(used: u64, total: u64) -> Option<f32> {
    (total > 0).then_some(used as f32 / total as f32 * 100.0)
}

impl HostWatch {
    /// Feed samples newer than the last one seen. `gap_ms` is the longest
    /// pause between samples that still counts as continuous.
    pub fn update(
        &mut self,
        revision: u64,
        history: &VecDeque<HostSummary>,
        mem_total: Option<u64>,
        gap_ms: u64,
    ) {
        if self.last_revision == Some(revision) {
            return;
        }
        self.last_revision = Some(revision);
        let start = match self.last_ts {
            Some(last) => history
                .iter()
                .rposition(|s| s.timestamp_unix_ms <= last)
                .map_or(0, |i| i + 1),
            None => 0,
        };
        if start == 0
            && let (Some(last), Some(first)) = (self.last_ts, history.front())
            && first.timestamp_unix_ms < last
        {
            // History was replaced with an older series (clock reset).
            *self = Self {
                last_revision: Some(revision),
                ..Self::default()
            };
        }
        for s in history.iter().skip(start) {
            let ts = s.timestamp_unix_ms;
            if self.last_ts.is_some_and(|l| ts.saturating_sub(l) > gap_ms) {
                *self = Self {
                    last_revision: Some(revision),
                    ..Self::default()
                };
            }
            self.last_ts = Some(ts);
            let ram = mem_total.and_then(|t| pct(s.mem_used_bytes, t));
            let gpu_mem = s
                .gpu_vram_used_bytes
                .zip(s.gpu_vram_total_bytes)
                .and_then(|(u, t)| pct(u, t));
            self.ram_warn.update(ts, ram, RAM_WARN);
            self.ram_bad.update(ts, ram, RAM_BAD);
            self.gpu_mem.update(ts, gpu_mem, GPU_MEM_WARN);
            self.cpu_busy.update(ts, Some(s.cpu_total_pct), BUSY);
            self.gpu_busy.update(ts, s.gpu_max_pct, BUSY);
            self.ram_pct = ram;
            self.gpu_mem_pct = gpu_mem;
        }
    }

    /// Sustained RAM pressure, for colouring readings.
    pub fn ram_level(&self) -> Option<Severity> {
        if self.ram_bad.active {
            Some(Severity::Bad)
        } else if self.ram_warn.active {
            Some(Severity::Warn)
        } else {
            None
        }
    }

    /// Sustained high GPU memory allocation.
    pub fn gpu_mem_level(&self) -> Option<Severity> {
        self.gpu_mem.active.then_some(Severity::Warn)
    }

    /// Findings from the sample stream, most severe first.
    fn stream_findings(&self, out: &mut Vec<Finding>) {
        let ts = self.last_ts.unwrap_or(0);
        if self.ram_bad.active {
            out.push(Finding {
                severity: Severity::Bad,
                target: Target::Ram,
                text: format!("RAM {:.0}%", self.ram_pct.unwrap_or(0.0)),
                brief: format!("sustained {:.0}%", self.ram_pct.unwrap_or(0.0)),
            });
        } else if self.ram_warn.active {
            out.push(Finding {
                severity: Severity::Warn,
                target: Target::Ram,
                text: format!("RAM {:.0}%", self.ram_pct.unwrap_or(0.0)),
                brief: format!("sustained {:.0}%", self.ram_pct.unwrap_or(0.0)),
            });
        }
        if self.gpu_mem.active {
            out.push(Finding {
                severity: Severity::Warn,
                target: Target::GpuMem,
                text: format!("GPU memory {:.0}%", self.gpu_mem_pct.unwrap_or(0.0)),
                brief: format!("memory {:.0}%", self.gpu_mem_pct.unwrap_or(0.0)),
            });
        }
        if let Some(s) = self.gpu_busy.active_for(ts) {
            out.push(Finding {
                severity: Severity::Info,
                target: Target::Gpu,
                text: format!("GPU busy for {}", crate::ufmt::duration(s)),
                brief: format!("busy for {}", crate::ufmt::duration(s)),
            });
        }
        if let Some(s) = self.cpu_busy.active_for(ts) {
            out.push(Finding {
                severity: Severity::Info,
                target: Target::Cpu,
                text: format!("CPU busy for {}", crate::ufmt::duration(s)),
                brief: format!("busy for {}", crate::ufmt::duration(s)),
            });
        }
    }
}

/// Everything worth surfacing for one host, most important first:
/// failures, critical capacity, stale data, capacity warnings, busy.
/// Mount findings need detail and are added only for the selected host.
pub fn findings(
    conn: &ConnState,
    freshness: Freshness,
    watch: Option<&HostWatch>,
    detail: Option<&HostDetail>,
) -> Vec<Finding> {
    let mut out = Vec::new();
    if let ConnState::AuthFailed { .. } = conn {
        out.push(Finding {
            severity: Severity::Bad,
            target: Target::Connection,
            text: "Connection refused: TLS, configuration or version".into(),
            brief: String::new(),
        });
        return out;
    }
    if let Freshness::Stale(age) = freshness {
        out.push(Finding {
            severity: Severity::Warn,
            target: Target::Connection,
            text: format!("No data for {}", crate::ufmt::duration(age)),
            brief: String::new(),
        });
        // Older readings are not evidence of anything current.
        return out;
    }
    if !matches!(freshness, Freshness::Live) {
        return out;
    }
    if let Some(w) = watch {
        w.stream_findings(&mut out);
    }
    if let Some(d) = detail {
        let mut mounts: Vec<(f32, &str, u64)> = d
            .mounts
            .iter()
            .filter_map(|m| {
                pct(m.used_bytes, m.total_bytes).map(|p| {
                    (
                        p,
                        m.mount_point.as_str(),
                        m.total_bytes.saturating_sub(m.used_bytes),
                    )
                })
            })
            .filter(|(p, _, _)| *p >= MOUNT_WARN)
            .collect();
        mounts.sort_by(|a, b| b.0.total_cmp(&a.0));
        for (p, path, free) in mounts {
            out.push(Finding {
                severity: if p >= MOUNT_BAD {
                    Severity::Bad
                } else {
                    Severity::Warn
                },
                target: Target::Storage,
                text: format!("{path} {p:.0}% full, {} free", crate::ufmt::cap(free)),
                brief: String::new(),
            });
        }
    }
    out.sort_by_key(|f| std::cmp::Reverse(f.severity));
    out
}

/// Whether a capacity percentage deserves colour right now (unsustained,
/// for meters and cells): `None` when fine.
pub fn capacity_level(pct: f32, warn: f32, bad: f32) -> Option<Severity> {
    if pct >= bad {
        Some(Severity::Bad)
    } else if pct >= warn {
        Some(Severity::Warn)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const G: u64 = 1 << 30;

    fn sample(ts_s: u64, ram_g: u64) -> HostSummary {
        HostSummary {
            timestamp_unix_ms: ts_s * 1000,
            mem_used_bytes: ram_g * G,
            cpu_total_pct: 10.0,
            ..Default::default()
        }
    }

    fn run(samples: &[HostSummary]) -> HostWatch {
        let mut w = HostWatch::default();
        let mut h = VecDeque::new();
        for (i, s) in samples.iter().enumerate() {
            h.push_back(s.clone());
            w.update(i as u64, &h, Some(100 * G), 5000);
        }
        w
    }

    fn texts(w: &HostWatch) -> Vec<String> {
        findings(&ConnState::Local, Freshness::Live, Some(w), None)
            .into_iter()
            .map(|f| f.text)
            .collect()
    }

    #[test]
    fn ram_must_hold_for_thirty_seconds() {
        let s: Vec<_> = (0..29).map(|t| sample(t, 95)).collect();
        assert!(texts(&run(&s)).is_empty());
        let s: Vec<_> = (0..=30).map(|t| sample(t, 95)).collect();
        assert_eq!(texts(&run(&s)), ["RAM 95%"]);
    }

    #[test]
    fn hysteresis_keeps_the_flag_near_the_line() {
        let mut s: Vec<_> = (0..=30).map(|t| sample(t, 95)).collect();
        // Just under the threshold, but within the margin: stays.
        s.extend((31..60).map(|t| sample(t, 89)));
        assert_eq!(texts(&run(&s)), ["RAM 89%"]);
        // Clearly below for ten seconds: clears.
        s.extend((60..=70).map(|t| sample(t, 80)));
        assert!(texts(&run(&s)).is_empty());
    }

    #[test]
    fn a_gap_resets_the_evidence() {
        let mut s: Vec<_> = (0..20).map(|t| sample(t, 95)).collect();
        s.extend((40..55).map(|t| sample(t, 95)));
        assert!(texts(&run(&s)).is_empty());
    }

    #[test]
    fn busy_is_information_not_a_fault() {
        let s: Vec<_> = (0..=40)
            .map(|t| HostSummary {
                gpu_max_pct: Some(100.0),
                ..sample(t, 10)
            })
            .collect();
        let f = findings(&ConnState::Local, Freshness::Live, Some(&run(&s)), None);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].severity, Severity::Info);
        assert_eq!(f[0].text, "GPU busy for 40s");
    }

    #[test]
    fn a_part_carries_its_own_findings_in_few_words() {
        let s: Vec<_> = (0..=40)
            .map(|t| HostSummary {
                gpu_max_pct: Some(100.0),
                gpu_vram_used_bytes: Some(95),
                gpu_vram_total_bytes: Some(100),
                ..sample(t, 10)
            })
            .collect();
        let d = HostDetail {
            mounts: [("/a", 99), ("/b", 91), ("/c", 10)]
                .into_iter()
                .map(|(path, used)| flanager_proto::MountStats {
                    mount_point: path.into(),
                    used_bytes: used,
                    total_bytes: 100,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let f = findings(&ConnState::Local, Freshness::Live, Some(&run(&s)), Some(&d));
        assert_eq!(
            mark(&f, &[Target::Gpu, Target::GpuMem]),
            Some((Severity::Warn, "memory 95% · busy for 40s".into()))
        );
        assert_eq!(
            mark(&f, &[Target::Storage]),
            Some((Severity::Bad, "2 nearly full".into()))
        );
        assert_eq!(mark(&f, &[Target::Cpu]), None);
        assert_eq!(general(&f).count(), 0);
    }

    #[test]
    fn stale_data_hides_older_findings() {
        let s: Vec<_> = (0..=30).map(|t| sample(t, 99)).collect();
        let f = findings(
            &ConnState::Local,
            Freshness::Stale(12),
            Some(&run(&s)),
            None,
        );
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].text, "No data for 12s");
    }
}
