//! The local machine, sampled in-process with the same collector the agents
//! use, so local and remote views are identical.

use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use flanager_collect::{Collector, CollectorConfig, DockerEndpoint, SystemCollector, kill_process};
use flanager_proto::SubscriptionMode;

use crate::model::{ActionOutcome, HostCommand, SharedHost};
use crate::repaint::Repainter;

pub fn local_host_id() -> (String, String) {
    let hostname = sysinfo::System::host_name().unwrap_or_else(|| "localhost".into());
    let id: String = hostname
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let id = id.trim_matches('-').to_string();
    let id = if id.is_empty() {
        "localhost".to_string()
    } else {
        id
    };
    (id, hostname)
}

pub fn spawn(
    state: SharedHost,
    mut rx: mpsc::UnboundedReceiver<HostCommand>,
    repaint: Repainter,
) -> std::thread::Thread {
    let host_id = state.read().entry.id.clone();
    std::thread::Builder::new()
        .name("flanager-local".into())
        .spawn(move || {
            let mut collector = SystemCollector::new(CollectorConfig {
                host_id,
                docker: DockerEndpoint::Default,
            });
            {
                let mut s = state.write();
                s.info = Some(collector.static_info());
                // The local machine is the user's own: allow actions (with the
                // same confirmation prompt as remote ones).
                s.allow_actions = true;
                s.start_session();
            }
            let mut mode = SubscriptionMode::Overview;
            let mut interval = Duration::from_millis(1000);
            let mut load = crate::repaint::LoadWatch::default();
            let mut next_summary = Instant::now();
            let mut next_detail = Instant::now();
            loop {
                loop {
                    match rx.try_recv() {
                        Ok(HostCommand::Shutdown)
                        | Err(mpsc::error::TryRecvError::Disconnected) => {
                            repaint.set_loaded(false);
                            return;
                        }
                        Ok(HostCommand::Subscribe {
                            mode: m,
                            interval_ms,
                        }) => {
                            if m == SubscriptionMode::Detail
                                && (mode != SubscriptionMode::Detail
                                    || interval.as_millis() != interval_ms as u128)
                            {
                                next_detail = Instant::now();
                            }
                            {
                                let mut s = state.write();
                                s.expected_interval = if m == SubscriptionMode::Detail {
                                    Duration::from_millis(interval_ms.max(1000) as u64)
                                } else {
                                    Duration::from_secs(1)
                                };
                                if m == SubscriptionMode::Overview {
                                    s.detail = None;
                                    s.detail_at = None;
                                }
                            }
                            mode = m;
                            interval = Duration::from_millis(interval_ms as u64);
                        }
                        Ok(HostCommand::Inspect {
                            pid,
                            start_time_unix,
                            reply,
                        }) => {
                            let repaint = repaint.clone();
                            std::thread::spawn(move || {
                                let _ = reply
                                    .send(flanager_collect::inspect_process(pid, start_time_unix));
                                repaint.request();
                            });
                        }
                        Ok(HostCommand::Kill {
                            pid,
                            start_time_unix,
                            force,
                        }) => {
                            let r = kill_process(pid, start_time_unix, force);
                            let (ok, message) = match r {
                                Ok(m) => (true, m),
                                Err(m) => (false, m),
                            };
                            state.write().action = Some(ActionOutcome {
                                ok,
                                message,
                                at: Instant::now(),
                            });
                            repaint.request();
                        }
                        Ok(HostCommand::Reconnect) => {}
                        Err(mpsc::error::TryRecvError::Empty) => break,
                    }
                }
                let now = Instant::now();
                if mode == SubscriptionMode::Detail && now >= next_detail {
                    let d = collector.sample_detail();
                    repaint.set_loaded(load.observe(now, d.summary.cpu_total_pct));
                    state.write().set_detail(d);
                    repaint.data();
                    next_detail = now + interval;
                    next_summary = now + Duration::from_secs(1);
                } else if now >= next_summary {
                    let s = collector.sample_summary();
                    repaint.set_loaded(load.observe(now, s.cpu_total_pct));
                    state.write().push_summary(s);
                    repaint.data();
                    next_summary = now + Duration::from_secs(1);
                }
                let due = if mode == SubscriptionMode::Detail {
                    next_detail.min(next_summary)
                } else {
                    next_summary
                };
                // HostHandle unparks us after enqueueing a command.
                std::thread::park_timeout(due.saturating_duration_since(Instant::now()));
            }
        })
        .expect("spawn local collector thread")
        .thread()
        .clone()
}
