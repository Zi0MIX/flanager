//! Per-host state shared between network tasks and the UI thread.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use parking_lot::RwLock;
use tokio::sync::mpsc;

use flanager_proto::config::HostEntry;
use flanager_proto::{HostDetail, HostStaticInfo, HostSummary, SubscriptionMode};

/// A sample this much older than the newest one means the agent's clock was
/// set back, not a replay overlap.
const CLOCK_JUMP_MS: u64 = 10_000;

#[derive(Debug, Clone, PartialEq)]
pub enum ConnState {
    /// The machine running this UI, sampled in-process.
    Local,
    Online {
        endpoint: String,
    },
    Connecting,
    Offline,
    AuthFailed {
        message: String,
    },
}

impl ConnState {
    pub fn is_live(&self) -> bool {
        matches!(self, ConnState::Local | ConnState::Online { .. })
    }
}

/// Whether the numbers on screen are current.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    /// Connected and samples arrive on schedule.
    Live,
    /// Connected, no sample yet this session (for this many seconds).
    Waiting(u64),
    /// Connected, but no sample for this many seconds.
    Stale(u64),
    /// Not connected.
    Down,
}

/// Floor for the stale deadline, whatever the sample interval.
const STALE_MIN: Duration = Duration::from_secs(5);

/// Commands from the UI to a host's data source.
#[derive(Debug)]
pub enum HostCommand {
    Subscribe {
        mode: SubscriptionMode,
        interval_ms: u32,
    },
    Inspect {
        pid: u32,
        start_time_unix: u64,
        reply: tokio::sync::oneshot::Sender<Result<flanager_proto::ProcessInspection, String>>,
    },
    Kill {
        pid: u32,
        start_time_unix: u64,
        force: bool,
    },
    /// Skip the rest of the retry backoff and connect now. Ignored unless
    /// the host is waiting to retry.
    Reconnect,
    Shutdown,
}

#[derive(Debug, Clone)]

pub struct ActionOutcome {
    pub ok: bool,
    pub message: String,
    pub at: Instant,
}

#[derive(Debug)]
pub struct HostState {
    pub entry: HostEntry,
    pub is_local: bool,
    pub conn: ConnState,
    pub info: Option<HostStaticInfo>,
    pub allow_actions: bool,
    pub history: VecDeque<HostSummary>,
    pub history_secs: usize,
    pub latest: Option<HostSummary>,
    pub detail: Option<Arc<HostDetail>>,
    /// When the current detail arrived (live receipt, this session).
    pub detail_at: Option<Instant>,
    /// When the last live summary arrived this session. History replayed at
    /// connect time does not count: it says nothing about the link now.
    pub summary_at: Option<Instant>,
    /// When the current session (or local sampling) started.
    pub session_at: Option<Instant>,
    /// How often samples are expected: 1 s, or the detail interval while the
    /// host streams detail.
    pub expected_interval: Duration,
    /// Wall-clock time of the last live sample (for "last seen").
    pub last_seen: Option<SystemTime>,
    pub last_error: Option<String>,
    pub action: Option<ActionOutcome>,
    /// True while a remote host waits out its retry backoff, the only time
    /// [`HostCommand::Reconnect`] does anything.
    pub retry_pending: bool,
    pub tls_blocked: bool,
    /// Bumped whenever `history` changes, so views can cache what they
    /// derive from it.
    pub revision: u64,
}

impl HostState {
    pub fn new(entry: HostEntry, is_local: bool, history_secs: usize) -> Self {
        Self {
            entry,
            is_local,
            conn: if is_local {
                ConnState::Local
            } else {
                ConnState::Connecting
            },
            info: None,
            allow_actions: false,
            history: VecDeque::with_capacity(history_secs.min(4096)),
            history_secs: history_secs.max(1),
            latest: None,
            detail: None,
            detail_at: None,
            summary_at: None,
            session_at: None,
            expected_interval: Duration::from_secs(1),
            last_seen: None,
            last_error: None,
            action: None,
            retry_pending: false,
            tls_blocked: false,
            revision: 0,
        }
    }

    pub fn supports_inspection(&self) -> bool {
        self.is_local
            || self
                .info
                .as_ref()
                .is_some_and(HostStaticInfo::supports_inspection)
    }

    pub fn push_summary(&mut self, s: HostSummary) {
        if let Some(last) = self.history.back()
            && s.timestamp_unix_ms <= last.timestamp_unix_ms
        {
            if last.timestamp_unix_ms - s.timestamp_unix_ms <= CLOCK_JUMP_MS {
                // Duplicate or slightly out of order (history replay overlap).
                if last.timestamp_unix_ms == s.timestamp_unix_ms {
                    self.latest = Some(s);
                }
                self.mark_live();
                return;
            }
            // The agent's clock went back: the old series no longer lines up,
            // and keeping it would freeze the charts until the clock caught up.
            self.history.clear();
        }
        self.append_history(s);
        self.mark_live();
        self.revision = self.revision.wrapping_add(1);
    }

    fn append_history(&mut self, s: HostSummary) {
        // Preserve the full cached reading for display. Only the first frame
        // carrying it contributes a temperature to the statistical series.
        let mut point = s.clone();
        if let Some(id) = s.ryzen_sample_id
            && self
                .history
                .back()
                .is_some_and(|prev| prev.ryzen_sample_id == Some(id))
        {
            point.cpu_temp_c = None;
        }
        self.history.push_back(point);
        self.trim_history();
        self.latest = Some(s);
    }

    pub fn resize_history(&mut self, secs: usize) {
        self.history_secs = secs.max(1);
        self.trim_history();
        self.revision = self.revision.wrapping_add(1);
    }

    fn trim_history(&mut self) {
        let Some(last) = self.history.back() else {
            return;
        };
        let newest = last.timestamp_unix_ms;
        let window_ms = self.history_secs as u64 * 1000;
        // Bound memory even for a peer sending many samples with tiny timestamp deltas.
        let max = window_ms / flanager_proto::MIN_INTERVAL_MS as u64;
        while self.history.len() > max as usize
            || self
                .history
                .front()
                .is_some_and(|p| newest.saturating_sub(p.timestamp_unix_ms) >= window_ms)
        {
            self.history.pop_front();
        }
    }

    fn mark_live(&mut self) {
        self.summary_at = Some(Instant::now());
        self.last_seen = Some(SystemTime::now());
    }

    /// A new connection (or local sampling) begins: nothing received yet.
    pub fn start_session(&mut self) {
        self.session_at = Some(Instant::now());
        self.summary_at = None;
        self.detail_at = None;
    }

    /// How long without a sample before the data counts as stale.
    pub fn stale_after(&self) -> Duration {
        (self.expected_interval * 3).max(STALE_MIN)
    }

    pub fn freshness(&self, now: Instant) -> Freshness {
        if !self.conn.is_live() {
            return Freshness::Down;
        }
        match (self.summary_at, self.session_at) {
            (Some(t), _) => {
                let age = now.saturating_duration_since(t);
                if age > self.stale_after() {
                    Freshness::Stale(age.as_secs())
                } else {
                    Freshness::Live
                }
            }
            (None, Some(t)) => {
                let age = now.saturating_duration_since(t);
                if age > self.stale_after() {
                    Freshness::Stale(age.as_secs())
                } else {
                    Freshness::Waiting(age.as_secs())
                }
            }
            (None, None) => Freshness::Waiting(0),
        }
    }

    /// When the freshness shown for this host next changes on its own (a
    /// live host turning stale), so the UI can repaint then and not before.
    pub fn next_freshness_change(&self, now: Instant) -> Option<Duration> {
        if !self.conn.is_live() {
            return None;
        }
        let since = self.summary_at.or(self.session_at)?;
        let deadline = since + self.stale_after();
        (deadline > now).then(|| deadline - now)
    }

    pub fn replace_history(&mut self, samples: Vec<HostSummary>) {
        self.history.clear();
        self.latest = None;
        for s in samples {
            self.append_history(s);
        }
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn set_detail(&mut self, d: HostDetail) {
        self.push_summary(d.summary.clone());
        self.detail = Some(Arc::new(d));
        self.detail_at = Some(Instant::now());
    }

    pub fn display(&self) -> &str {
        &self.entry.display
    }

    pub fn seconds_since_seen(&self) -> Option<u64> {
        self.last_seen
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .map(|d| d.as_secs())
    }

    /// Total memory, from static info when known.
    pub fn total_mem(&self) -> Option<u64> {
        self.info.as_ref().map(|i| i.total_mem_bytes)
    }
}

pub type SharedHost = Arc<RwLock<HostState>>;

/// UI-side handle to one host and its data source.
pub struct HostHandle {
    pub id: String,
    pub state: SharedHost,
    pub tx: mpsc::UnboundedSender<HostCommand>,
    pub local_thread: Option<std::thread::Thread>,
}

impl HostHandle {
    pub fn send(&self, cmd: HostCommand) {
        let _ = self.tx.send(cmd);
        if let Some(thread) = &self.local_thread {
            thread.unpark();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> HostEntry {
        HostEntry {
            id: "h".into(),
            display: "H".into(),
            tags: vec![],
            endpoints: vec![],
            linked_guests: vec![],
        }
    }

    fn s(t: u64) -> HostSummary {
        HostSummary {
            timestamp_unix_ms: t,
            ..Default::default()
        }
    }

    #[test]
    fn cached_temperature_is_counted_once_but_stays_visible() {
        for local in [true, false] {
            let mut h = HostState::new(entry(), local, 12);
            let reading = |t, id, temp| HostSummary {
                cpu_temp_c: Some(temp),
                ryzen_sample_id: id,
                cpu_total_pct: t as f32,
                ..s(t)
            };
            h.replace_history(vec![reading(1, Some(1), 40.), reading(2, Some(1), 40.)]);
            assert_eq!(h.latest.as_ref().unwrap().cpu_temp_c, Some(40.));
            h.set_detail(HostDetail {
                summary: reading(3, Some(1), 40.),
                ..Default::default()
            });
            h.push_summary(reading(4, Some(2), 40.)); // genuinely equal observation
            h.push_summary(reading(5, Some(3), 70.));
            h.push_summary(reading(6, Some(3), 70.));
            let temps: Vec<_> = h.history.iter().filter_map(|s| s.cpu_temp_c).collect();
            assert_eq!(temps, [40., 40., 70.]);
            assert_eq!(temps.iter().sum::<f32>() / temps.len() as f32, 50.);
            assert_eq!(h.latest.as_ref().unwrap().cpu_temp_c, Some(70.));
            assert_eq!(h.history.len(), 6);
            assert_eq!(h.history.back().unwrap().cpu_total_pct, 6.);
            // Legacy sources and Linux have no cache token. Don't infer one.
            h.push_summary(reading(7, None, 70.));
            h.push_summary(reading(8, None, 70.));
            assert_eq!(h.history.back().unwrap().cpu_temp_c, Some(70.));
        }
    }

    #[test]
    fn history_is_capped_and_ordered() {
        let mut h = HostState::new(entry(), false, 3);
        h.replace_history((1..=5).map(|i| s(i * 1000)).collect());
        assert_eq!(h.history.len(), 3);
        h.push_summary(s(5000)); // duplicate of last
        h.push_summary(s(6000));
        let ts: Vec<_> = h.history.iter().map(|x| x.timestamp_unix_ms).collect();
        assert_eq!(ts, vec![4000, 5000, 6000]);
        assert_eq!(h.latest.as_ref().unwrap().timestamp_unix_ms, 6000);
        for i in 1..=12 {
            h.push_summary(s(6000 + i * 250));
        }
        assert_eq!(h.history.len(), 12);
        h.resize_history(1);
        assert_eq!(h.history.front().unwrap().timestamp_unix_ms, 8250);
        assert_eq!(h.history.len(), 4);
    }

    #[test]
    fn clock_set_back_restarts_history() {
        let base = 10_000_000u64;
        let mut h = HostState::new(entry(), false, 100);
        for t in [base, base + 1000, base + 2000] {
            h.push_summary(s(t));
        }
        // Replay overlap is ignored.
        h.push_summary(s(base + 1000));
        assert_eq!(h.history.len(), 3);
        // A jump back by an hour starts a new series instead of freezing.
        let back = base - 3_600_000;
        h.push_summary(s(back));
        h.push_summary(s(back + 1000));
        let ts: Vec<_> = h.history.iter().map(|x| x.timestamp_unix_ms).collect();
        assert_eq!(ts, vec![back, back + 1000]);
        assert_eq!(h.latest.as_ref().unwrap().timestamp_unix_ms, back + 1000);
    }
}
