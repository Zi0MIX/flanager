//! One async task per remote host: connect (endpoints in order), fetch
//! history, stream summaries/detail, reconnect with backoff. A dead host never
//! blocks the UI or other hosts.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tracing::debug;

use flanager_proto::client::{ConnectError, connect_any};
use flanager_proto::codec::{self, CodecError};
use flanager_proto::{ClientMsg, ServerMsg, SubscriptionMode};

use crate::model::{ActionOutcome, ConnState, HostCommand, SharedHost};
use crate::repaint::Repainter;

const BACKOFF_MIN: Duration = Duration::from_secs(2);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
const PING_EVERY: Duration = Duration::from_secs(10);
/// No frame at all for this long means the link is dead.
const SILENCE_LIMIT: Duration = Duration::from_secs(25);
/// A write that cannot complete in this time means the link is dead.
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);

pub struct RemoteTask {
    pub state: SharedHost,
    pub endpoints: Vec<String>,
    pub host_id: String,
    pub tls: Arc<flanager_proto::tokio_rustls::rustls::ClientConfig>,
    pub client_name: String,
    pub repaint: Repainter,
}

enum Exit {
    Shutdown,
    Lost(String),
}

impl RemoteTask {
    pub async fn run(self, mut rx: mpsc::UnboundedReceiver<HostCommand>) {
        let mut mode = SubscriptionMode::Overview;
        let mut interval_ms = 1000u32;
        let mut backoff = BACKOFF_MIN;

        loop {
            {
                let mut s = self.state.write();
                if !matches!(s.conn, ConnState::AuthFailed { .. }) {
                    s.conn = ConnState::Connecting;
                }
            }
            self.repaint.request();

            let attempt = connect_any(
                &self.endpoints,
                &self.host_id,
                self.tls.clone(),
                &self.client_name,
            );
            tokio::pin!(attempt);
            let result = loop {
                tokio::select! {
                    r = &mut attempt => break Some(r),
                    cmd = rx.recv() => match cmd {
                        None | Some(HostCommand::Shutdown) => return,
                        Some(HostCommand::Subscribe { mode: m, interval_ms: i }) => { mode = m; interval_ms = i; }
                        Some(HostCommand::Inspect { reply, .. }) => {
                            let _ = reply.send(Err("Host is not connected".into()));
                            self.repaint.request();
                        }
                        Some(HostCommand::Kill { .. }) => self.action_failed("host is not connected"),
                        Some(HostCommand::Reconnect) => {}
                    }
                }
            };
            match result {
                Some(Ok(conn)) => {
                    backoff = BACKOFF_MIN;
                    match self
                        .session(conn, &mut rx, &mut mode, &mut interval_ms)
                        .await
                    {
                        Exit::Shutdown => return,
                        Exit::Lost(why) => {
                            debug!("{}: connection lost: {why}", self.host_id);
                            let mut s = self.state.write();
                            s.conn = ConnState::Offline;
                            s.last_error = Some(why);
                            s.detail = None;
                        }
                    }
                }
                Some(Err(e)) => {
                    let mut s = self.state.write();
                    s.last_error = Some(e.to_string());
                    s.conn = match &e {
                        ConnectError::Auth { .. }
                        | ConnectError::Tls(_)
                        | ConnectError::Agent {
                            code: flanager_proto::error_code::PROTOCOL_MISMATCH,
                            ..
                        }
                        | ConnectError::VersionMismatch { .. } => ConnState::AuthFailed {
                            message: e.to_string(),
                        },
                        _ => ConnState::Offline,
                    };
                }
                None => {}
            }
            self.repaint.request();

            // Backoff, still answering commands.
            self.state.write().retry_pending = true;
            self.repaint.request();
            let sleep = tokio::time::sleep(backoff);
            tokio::pin!(sleep);
            let mut skipped = false;
            loop {
                tokio::select! {
                    _ = &mut sleep => break,
                    cmd = rx.recv() => match cmd {
                        None | Some(HostCommand::Shutdown) => return,
                        Some(HostCommand::Subscribe { mode: m, interval_ms: i }) => { mode = m; interval_ms = i; }
                        Some(HostCommand::Inspect { reply, .. }) => {
                            let _ = reply.send(Err("Host is not connected".into()));
                            self.repaint.request();
                        }
                        Some(HostCommand::Kill { .. }) => self.action_failed("host is not connected"),
                        Some(HostCommand::Reconnect) => {
                            skipped = true;
                            break;
                        }
                    }
                }
            }
            self.state.write().retry_pending = false;
            backoff = if skipped {
                BACKOFF_MIN
            } else {
                (backoff * 2).min(BACKOFF_MAX)
            };
        }
    }

    fn action_failed(&self, msg: &str) {
        self.state.write().action = Some(ActionOutcome {
            ok: false,
            message: msg.to_string(),
            at: Instant::now(),
        });
        self.repaint.request();
    }

    async fn session(
        &self,
        conn: flanager_proto::client::Connection,
        rx: &mut mpsc::UnboundedReceiver<HostCommand>,
        mode: &mut SubscriptionMode,
        interval_ms: &mut u32,
    ) -> Exit {
        let flanager_proto::client::Connection {
            endpoint,
            host_info,
            allow_actions,
            mut reader,
            mut writer,
        } = conn;
        {
            let mut s = self.state.write();
            s.conn = ConnState::Online { endpoint };
            s.start_session();
            s.expected_interval = expected_interval(*mode, *interval_ms);
            s.info = Some(host_info);
            s.allow_actions = allow_actions;
            s.last_error = None;
        }
        self.repaint.request();

        // Reads are not cancel-safe, so they run in their own task.
        let (msg_tx, mut msg_rx) = mpsc::channel::<Result<ServerMsg, CodecError>>(8);
        let reader_task = tokio::spawn(async move {
            loop {
                let r = codec::read_server(&mut reader).await;
                let end = r.is_err();
                if msg_tx.send(r).await.is_err() || end {
                    break;
                }
            }
        });
        struct Abort(tokio::task::JoinHandle<()>);
        impl Drop for Abort {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _abort = Abort(reader_task);

        macro_rules! send {
            ($m:expr) => {
                match tokio::time::timeout(WRITE_TIMEOUT, codec::write_client(&mut writer, &$m))
                    .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => return Exit::Lost(e.to_string()),
                    Err(_) => return Exit::Lost("agent stopped reading".into()),
                }
            };
        }
        let max_samples = self.state.read().history_secs as u32;
        send!(ClientMsg::RequestHistory { max_samples });
        send!(ClientMsg::SetSubscription {
            mode: *mode,
            interval_ms: *interval_ms
        });

        let mut ping = tokio::time::interval(PING_EVERY);
        ping.tick().await;
        let mut ping_seq = 0u64;
        let mut inspection: Option<tokio::sync::oneshot::Sender<_>> = None;
        let mut outstanding_pings = 0u32;
        let mut last_frame = Instant::now();

        loop {
            tokio::select! {
                msg = msg_rx.recv() => {
                    let msg = match msg {
                        Some(Ok(m)) => m,
                        Some(Err(e)) => return Exit::Lost(e.to_string()),
                        None => return Exit::Lost("connection closed".into()),
                    };
                    last_frame = Instant::now();
                    let data = matches!(&msg, ServerMsg::Summary(_) | ServerMsg::Detail(_) | ServerMsg::History { .. });
                    match msg {
                        ServerMsg::History { samples } => self.state.write().replace_history(samples),
                        ServerMsg::Summary(s) => self.state.write().push_summary(s),
                        ServerMsg::Detail(d) => {
                            if *mode == SubscriptionMode::Detail {
                                self.state.write().set_detail(d);
                            } else {
                                self.state.write().push_summary(d.summary);
                            }
                        }
                        ServerMsg::ProcessInspection(result) => {
                            if let Some(reply) = inspection.take() {
                                let _ = reply.send(result);
                            }
                        }
                        ServerMsg::ActionResult { ok, message } => {
                            self.state.write().action = Some(ActionOutcome { ok, message, at: Instant::now() });
                        }
                        ServerMsg::Pong(_) => { outstanding_pings = 0; continue; },
                        ServerMsg::Error { code, message } => {
                            return Exit::Lost(format!("agent error {code}: {message}"));
                        }
                        // Updates use their own connection.
                        ServerMsg::Welcome { .. } | ServerMsg::Update(_) => {}
                    }
                    if data { self.repaint.data(); } else { self.repaint.request(); }
                }
                cmd = rx.recv() => match cmd {
                    None | Some(HostCommand::Shutdown) => return Exit::Shutdown,
                    Some(HostCommand::Subscribe { mode: m, interval_ms: i }) => {
                        *mode = m;
                        *interval_ms = i;
                        {
                            let mut s = self.state.write();
                            s.expected_interval = expected_interval(m, i);
                            if m == SubscriptionMode::Overview {
                                s.detail = None;
                                s.detail_at = None;
                            }
                        }
                        send!(ClientMsg::SetSubscription { mode: m, interval_ms: i });
                    }
                    Some(HostCommand::Inspect { pid, start_time_unix, reply }) => {
                        if !self.state.read().supports_inspection() {
                            let _ = reply.send(Err("Upgrade the agent to 0.1 or newer".into()));
                            self.repaint.request();
                        } else if inspection.is_some() {
                            let _ = reply.send(Err("Previous inspection still running. Try again shortly.".into()));
                            self.repaint.request();
                        } else {
                            send!(ClientMsg::InspectProcess { pid, start_time_unix });
                            inspection = Some(reply);
                        }
                    }
                    Some(HostCommand::Kill { pid, start_time_unix, force }) => {
                        send!(ClientMsg::KillProcess { pid, start_time_unix, force });
                    }
                    Some(HostCommand::Reconnect) => {}
                },
                _ = ping.tick() => {
                    // Two consecutive unanswered pings: the link is dead.
                    if outstanding_pings >= 2 {
                        return Exit::Lost("no reply to two consecutive pings".into());
                    }
                    if last_frame.elapsed() > SILENCE_LIMIT {
                        return Exit::Lost(format!("no data for {}s", SILENCE_LIMIT.as_secs()));
                    }
                    ping_seq += 1;
                    outstanding_pings += 1;
                    send!(ClientMsg::Ping(ping_seq));
                }
            }
        }
    }
}

/// Summaries arrive every second; detail frames (which carry the summary)
/// at the subscribed interval.
fn expected_interval(mode: SubscriptionMode, interval_ms: u32) -> Duration {
    match mode {
        SubscriptionMode::Overview => Duration::from_secs(1),
        SubscriptionMode::Detail => Duration::from_millis(interval_ms.max(1000) as u64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::HostState;
    use flanager_proto::{
        HostStaticInfo, OsKind, PROTOCOL_VERSION, config::HostEntry, keygen, tls,
        tokio_rustls::TlsAcceptor,
    };
    use tokio::net::TcpListener;

    // Script the peer so we can drop a live session and change its advertised
    // identity while keeping the same endpoint and valid TLS certificate.
    #[tokio::test]
    async fn disconnect_clears_detail_and_reconnect_checks_identity_and_resubscribes() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        keygen::init_ca(dir, false).unwrap();
        keygen::issue_node(dir, "server", dir, "node", keygen::Role::Agent, false).unwrap();
        keygen::issue_node(dir, "desk", dir, "client", keygen::Role::Client, false).unwrap();
        let paths = |stem: &str| tls::TlsPaths {
            ca_cert: dir.join("ca.crt"),
            cert: dir.join(format!("{stem}.crt")),
            key: dir.join(format!("{stem}.key")),
        };
        let acceptor = TlsAcceptor::from(tls::server_config(&paths("node")).unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let entry = HostEntry {
            id: "server".into(),
            display: "Server".into(),
            tags: vec![],
            endpoints: vec![listener.local_addr().unwrap().to_string()],
            linked_guests: vec![],
        };
        let state = Arc::new(parking_lot::RwLock::new(HostState::new(
            entry.clone(),
            false,
            60,
        )));
        let remote = RemoteTask {
            state: state.clone(),
            endpoints: entry.endpoints,
            host_id: entry.id,
            tls: tls::client_config(&paths("client")).unwrap(),
            client_name: "test".into(),
            repaint: Repainter::new(Default::default()),
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(remote.run(rx));
        let welcome = async |id: &'static str| {
            let (socket, _) = listener.accept().await.unwrap();
            let mut peer = acceptor.accept(socket).await.unwrap();
            assert!(matches!(
                codec::read_msg::<ClientMsg, _>(&mut peer).await.unwrap(),
                ClientMsg::Hello { .. }
            ));
            codec::write_server(
                &mut peer,
                &ServerMsg::Welcome {
                    protocol_version: PROTOCOL_VERSION,
                    allow_actions: false,
                    host_info: HostStaticInfo {
                        host_id: id.into(),
                        hostname: "box".into(),
                        os_kind: OsKind::Linux,
                        os_version: String::new(),
                        kernel_version: String::new(),
                        cpu_model: String::new(),
                        physical_cores: 1,
                        logical_cores: 1,
                        total_mem_bytes: 0,
                        total_swap_bytes: 0,
                        gpu_names: vec![],
                        agent_version: env!("CARGO_PKG_VERSION").into(),
                        update: None,
                    },
                },
            )
            .await
            .unwrap();
            peer
        };
        let wait_for = async |predicate: fn(&HostState) -> bool| {
            while !predicate(&state.read()) {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(8), async {
            tx.send(HostCommand::Subscribe {
                mode: SubscriptionMode::Detail,
                interval_ms: 500,
            })
            .unwrap();
            let mut first = welcome("server").await;
            loop {
                if matches!(
                    codec::read_msg::<ClientMsg, _>(&mut first).await.unwrap(),
                    ClientMsg::SetSubscription {
                        mode: SubscriptionMode::Detail,
                        ..
                    }
                ) {
                    break;
                }
            }
            codec::write_server(&mut first, &ServerMsg::Detail(Default::default()))
                .await
                .unwrap();
            wait_for(|s| s.detail.is_some()).await;
            drop(first);
            wait_for(|s| s.conn == ConnState::Offline && s.retry_pending && s.detail.is_none())
                .await;
            tx.send(HostCommand::Reconnect).unwrap();
            let wrong = welcome("wrong").await;
            wait_for(|s| matches!(s.conn, ConnState::AuthFailed { .. }) && s.retry_pending).await;
            drop(wrong);
            tx.send(HostCommand::Reconnect).unwrap();
            let mut next = welcome("server").await;
            assert_eq!(
                codec::read_msg::<ClientMsg, _>(&mut next).await.unwrap(),
                ClientMsg::RequestHistory { max_samples: 60 }
            );
            assert_eq!(
                codec::read_msg::<ClientMsg, _>(&mut next).await.unwrap(),
                ClientMsg::SetSubscription {
                    mode: SubscriptionMode::Detail,
                    interval_ms: 500
                }
            );
            wait_for(|s| s.conn.is_live() && s.last_error.is_none()).await;
            tx.send(HostCommand::Shutdown).unwrap();
            task.await.unwrap();
        })
        .await
        .expect("remote task failed to reconnect");
    }
}
