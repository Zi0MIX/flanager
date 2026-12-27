//! End-to-end: real TCP + mTLS, fake collector, protocol client.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use flanager_agent::server::{AgentCore, serve};
use flanager_collect::Collector;
use flanager_proto::client::{ConnectError, connect_any, connect_one};
use flanager_proto::codec;
use flanager_proto::keygen;
use flanager_proto::tls::{TlsPaths, client_config, server_config};
use flanager_proto::tokio_rustls::TlsAcceptor;
use flanager_proto::*;
use tokio::net::TcpListener;

struct Fake {
    host_id: &'static str,
    summaries: Arc<AtomicU32>,
    details: Arc<AtomicU32>,
}

impl Collector for Fake {
    fn static_info(&self) -> HostStaticInfo {
        HostStaticInfo {
            host_id: self.host_id.into(),
            hostname: "test".into(),
            os_kind: OsKind::Linux,
            os_version: "Test OS".into(),
            kernel_version: "1.0".into(),
            cpu_model: "Fake CPU".into(),
            physical_cores: 2,
            logical_cores: 4,
            total_mem_bytes: 8 << 30,
            total_swap_bytes: 0,
            gpu_names: vec![],
            agent_version: "test".into(),
            update: None,
            addresses: vec![],
            restart: None,
        }
    }

    fn sample_summary(&mut self) -> HostSummary {
        let n = self.summaries.fetch_add(1, Ordering::SeqCst);
        HostSummary {
            timestamp_unix_ms: n as u64,
            cpu_total_pct: 10.0,
            ..Default::default()
        }
    }

    fn sample_detail(&mut self) -> HostDetail {
        let n = self.details.fetch_add(1, Ordering::SeqCst);
        HostDetail {
            summary: HostSummary {
                timestamp_unix_ms: 1_000_000 + n as u64,
                ..Default::default()
            },
            cpu_per_core_pct: vec![1.0, 2.0, 3.0, 4.0],
            ..Default::default()
        }
    }
}

struct Env {
    dir: PathBuf,
    addr: String,
    shared: Arc<flanager_agent::server::Shared>,
    summaries: Arc<AtomicU32>,
    details: Arc<AtomicU32>,
    _core: AgentCore,
    _stop: tokio::sync::oneshot::Sender<()>,
}

fn tls_paths(dir: &Path, stem: &str) -> TlsPaths {
    TlsPaths {
        ca_cert: dir.join("ca.crt"),
        cert: dir.join(format!("{stem}.crt")),
        key: dir.join(format!("{stem}.key")),
    }
}

async fn start(tag: &str, allow_actions: bool) -> Env {
    let summaries = Arc::new(AtomicU32::new(0));
    let details = Arc::new(AtomicU32::new(0));
    let fake = Box::new(Fake {
        host_id: "test-agent",
        summaries: summaries.clone(),
        details: details.clone(),
    });
    start_with(tag, allow_actions, fake, summaries, details).await
}

async fn start_with(
    tag: &str,
    allow_actions: bool,
    collector: Box<dyn Collector>,
    summaries: Arc<AtomicU32>,
    details: Arc<AtomicU32>,
) -> Env {
    let dir = std::env::temp_dir().join(format!("flanager-agent-it-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    keygen::init_ca(&dir, false).unwrap();
    keygen::issue_node(&dir, "test-agent", &dir, "node", keygen::Role::Agent, false).unwrap();
    keygen::issue_node(&dir, "desk", &dir, "client", keygen::Role::Client, false).unwrap();

    let core = AgentCore::start(collector, 120, allow_actions);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let acceptor = TlsAcceptor::from(server_config(&tls_paths(&dir, "node")).unwrap());
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let shared = core.shared.clone();
    tokio::spawn(serve(listener, acceptor, shared.clone(), async {
        let _ = rx.await;
    }));
    Env {
        dir,
        addr,
        shared,
        summaries,
        details,
        _core: core,
        _stop: tx,
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn recv_until<F: Fn(&ServerMsg) -> bool>(
    conn: &mut flanager_proto::client::Connection,
    pred: F,
) -> ServerMsg {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let m = conn.recv().await.unwrap();
            if pred(&m) {
                return m;
            }
        }
    })
    .await
    .expect("expected message within 5 s")
}

async fn detail_demand_ends(env: &Env) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while env.shared.detail_demand() > 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("nobody asks for details any more");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_session_flow() {
    let started = std::time::Instant::now();
    let env = start("flow", false).await;
    let cfg = client_config(&tls_paths(&env.dir, "client")).unwrap();
    // First endpoint is dead: the client must fail over to the second.
    let endpoints = vec!["127.0.0.1:1".to_string(), env.addr.clone()];
    let mut conn = connect_any(&endpoints, "test-agent", cfg, "it")
        .await
        .unwrap();
    assert_eq!(conn.endpoint, env.addr);
    assert_eq!(conn.host_info.host_id, "test-agent");
    assert!(!conn.allow_actions);

    tokio::time::timeout(Duration::from_secs(5), async {
        while env.shared.ring_len() == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("an idle agent keeps history");
    conn.send(&ClientMsg::RequestHistory { max_samples: 1800 })
        .await
        .unwrap();
    let ServerMsg::History { samples } =
        recv_until(&mut conn, |m| matches!(m, ServerMsg::History { .. })).await
    else {
        unreachable!()
    };
    assert!(
        !samples.is_empty() && samples.len() <= 3,
        "{} samples",
        samples.len()
    );
    assert_eq!(
        env.details.load(Ordering::SeqCst),
        0,
        "idle agent must not sample detail"
    );

    conn.send(&ClientMsg::SetSubscription {
        mode: SubscriptionMode::Overview,
        interval_ms: 1000,
    })
    .await
    .unwrap();
    recv_until(&mut conn, |m| matches!(m, ServerMsg::Summary(_))).await;

    conn.send(&ClientMsg::SetSubscription {
        mode: SubscriptionMode::Detail,
        interval_ms: 250,
    })
    .await
    .unwrap();
    let ServerMsg::Detail(d) = recv_until(&mut conn, |m| matches!(m, ServerMsg::Detail(_))).await
    else {
        unreachable!()
    };
    assert_eq!(d.cpu_per_core_pct.len(), 4);
    assert_eq!(env.shared.detail_demand(), 1);
    // A 250 ms subscription yields several frames per second. At one per second
    // these would take four, so a busy machine has time to spare.
    let before = env.details.load(Ordering::SeqCst);
    tokio::time::timeout(Duration::from_millis(2500), async {
        while env.details.load(Ordering::SeqCst) < before + 4 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("detail rate too low");

    // Ring buffer stays ~1 Hz even while detail runs at 4 Hz.
    let ring = env.shared.ring_len();
    let secs = started.elapsed().as_secs_f64();
    assert!(
        ring as f64 <= secs + 2.0,
        "ring grew to {ring} in {secs:.1} s"
    );

    conn.send(&ClientMsg::SetSubscription {
        mode: SubscriptionMode::Overview,
        interval_ms: 1000,
    })
    .await
    .unwrap();
    detail_demand_ends(&env).await;

    // A read-only session can inspect a live process without enabling actions.
    let pid = std::process::id();
    let mut system = sysinfo::System::new();
    let me = sysinfo::Pid::from_u32(pid);
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[me]), true);
    let start_time_unix = system.process(me).unwrap().start_time();
    conn.send(&ClientMsg::InspectProcess {
        pid,
        start_time_unix,
    })
    .await
    .unwrap();
    let live = recv_until(&mut conn, |m| matches!(m, ServerMsg::ProcessInspection(_))).await;
    assert!(
        matches!(live, ServerMsg::ProcessInspection(Ok(_))),
        "{live:?}"
    );

    // Inspection is read-only and a stale target must fail without
    // disconnecting the session or granting process actions.
    conn.send(&ClientMsg::InspectProcess {
        pid: std::process::id(),
        start_time_unix: 1,
    })
    .await
    .unwrap();
    let report = recv_until(&mut conn, |m| matches!(m, ServerMsg::ProcessInspection(_))).await;
    assert!(matches!(report, ServerMsg::ProcessInspection(Err(_))));
    conn.send(&ClientMsg::Ping(7)).await.unwrap();
    let pong = recv_until(&mut conn, |m| matches!(m, ServerMsg::Pong(_))).await;
    assert_eq!(pong, ServerMsg::Pong(7));

    conn.send(&ClientMsg::KillProcess {
        pid: 1234,
        start_time_unix: 1,
        force: false,
    })
    .await
    .unwrap();
    let ServerMsg::ActionResult { ok, message } =
        recv_until(&mut conn, |m| matches!(m, ServerMsg::ActionResult { .. })).await
    else {
        unreachable!()
    };
    assert!(!ok);
    assert!(message.contains("allow_actions"), "{message}");
    assert!(env.summaries.load(Ordering::SeqCst) >= 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_detail_keeps_overview_live_and_can_speed_up() {
    let env = start("cadence", false).await;
    let cfg = client_config(&tls_paths(&env.dir, "client")).unwrap();
    let mut detail = connect_one(&env.addr, "test-agent", cfg.clone(), "detail")
        .await
        .unwrap();
    let mut overview = connect_one(&env.addr, "test-agent", cfg, "overview")
        .await
        .unwrap();
    detail
        .send(&ClientMsg::SetSubscription {
            mode: SubscriptionMode::Detail,
            interval_ms: 5000,
        })
        .await
        .unwrap();
    recv_until(&mut detail, |m| matches!(m, ServerMsg::Detail(_))).await;
    overview
        .send(&ClientMsg::SetSubscription {
            mode: SubscriptionMode::Overview,
            interval_ms: 1000,
        })
        .await
        .unwrap();
    let initial = env.shared.ring_len();
    tokio::time::timeout(Duration::from_secs(3), async {
        while env.shared.ring_len() < initial + 2 {
            recv_until(&mut overview, |m| matches!(m, ServerMsg::Summary(_))).await;
        }
    })
    .await
    .expect("overview starved by slow detail");
    assert_eq!(env.details.load(Ordering::SeqCst), 1);
    assert!(env.summaries.load(Ordering::SeqCst) <= 5);
    detail
        .send(&ClientMsg::SetSubscription {
            mode: SubscriptionMode::Detail,
            interval_ms: 250,
        })
        .await
        .unwrap();
    // The first frame is sent again at once; the old deadline is 3 s away.
    tokio::time::timeout(
        Duration::from_secs(2),
        recv_until(
            &mut detail,
            |m| matches!(m, ServerMsg::Detail(d) if d.summary.timestamp_unix_ms > 1_000_000),
        ),
    )
    .await
    .expect("new interval must replace the old deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_releases_demand() {
    let env = start("drop", false).await;
    let cfg = client_config(&tls_paths(&env.dir, "client")).unwrap();
    let mut conn = connect_one(&env.addr, "test-agent", cfg, "it")
        .await
        .unwrap();
    conn.send(&ClientMsg::SetSubscription {
        mode: SubscriptionMode::Detail,
        interval_ms: 1000,
    })
    .await
    .unwrap();
    recv_until(&mut conn, |m| matches!(m, ServerMsg::Detail(_))).await;
    assert_eq!(env.shared.detail_demand(), 1);
    drop(conn);
    detail_demand_ends(&env).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kill_with_actions_enabled_checks_identity() {
    let env = start("kill", true).await;
    let cfg = client_config(&tls_paths(&env.dir, "client")).unwrap();
    let mut conn = connect_one(&env.addr, "test-agent", cfg, "it")
        .await
        .unwrap();
    assert!(conn.allow_actions);
    let mut child = if cfg!(windows) {
        std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", "Start-Sleep -Seconds 30"])
            .spawn()
            .unwrap()
    } else {
        std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap()
    };
    // Wrong start time: refused.
    conn.send(&ClientMsg::KillProcess {
        pid: child.id(),
        start_time_unix: 5,
        force: true,
    })
    .await
    .unwrap();
    let ServerMsg::ActionResult { ok, message } =
        recv_until(&mut conn, |m| matches!(m, ServerMsg::ActionResult { .. })).await
    else {
        unreachable!()
    };
    assert!(!ok, "{message}");
    assert!(
        child.try_wait().unwrap().is_none(),
        "process must still be alive"
    );
    let _ = child.kill();
    let _ = child.wait();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_protocol_mismatch() {
    let env = start("ver", false).await;
    let cfg = client_config(&tls_paths(&env.dir, "client")).unwrap();
    let tcp = tokio::net::TcpStream::connect(&env.addr).await.unwrap();
    let tls = flanager_proto::tokio_rustls::TlsConnector::from(cfg)
        .connect(tls::server_name("test-agent").unwrap(), tcp)
        .await
        .unwrap();
    let (mut rd, mut wr) = tokio::io::split(tls);
    codec::write_client(
        &mut wr,
        &ClientMsg::Hello {
            protocol_version: 99,
            client_name: "old".into(),
        },
    )
    .await
    .unwrap();
    let reply: ServerMsg = codec::read_msg(&mut rd).await.unwrap();
    assert!(
        matches!(
            reply,
            ServerMsg::Error {
                code: error_code::PROTOCOL_MISMATCH,
                ..
            }
        ),
        "{reply:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_valid_certificate_with_conflicting_welcome_id() {
    let fake = Fake {
        host_id: "other-host",
        summaries: Default::default(),
        details: Default::default(),
    };
    let env = start_with(
        "wrong-id",
        true,
        Box::new(fake),
        Default::default(),
        Default::default(),
    )
    .await;
    let cfg = client_config(&tls_paths(&env.dir, "client")).unwrap();
    let err = connect_any(
        &[env.addr.clone(), "127.0.0.1:1".into()],
        "test-agent",
        cfg,
        "it",
    )
    .await
    .err()
    .expect("mismatched welcome must not grant an action-capable session");
    assert!(
        err.is_auth() && err.to_string().contains("other-host"),
        "{err}"
    );
}

/// An address that now belongs to another agent of the fleet must not hide the
/// right one further down the list.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_address_taken_over_by_another_host_is_passed_over() {
    let env = start("moved", false).await;
    keygen::issue_node(
        &env.dir,
        "other",
        &env.dir,
        "other",
        keygen::Role::Agent,
        false,
    )
    .unwrap();
    let other = TlsAcceptor::from(server_config(&tls_paths(&env.dir, "other")).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let taken = listener.local_addr().unwrap().to_string();
    tokio::spawn(serve(
        listener,
        other,
        env.shared.clone(),
        std::future::pending(),
    ));
    let cfg = client_config(&tls_paths(&env.dir, "client")).unwrap();
    let conn = connect_any(
        &[taken.clone(), env.addr.clone()],
        "test-agent",
        cfg.clone(),
        "it",
    )
    .await
    .unwrap();
    assert_eq!(conn.endpoint, env.addr);
    // The host looks offline, not as if it had refused this viewer.
    let err = connect_any(&[taken], "test-agent", cfg, "it")
        .await
        .err()
        .unwrap();
    assert!(matches!(err, ConnectError::OtherHost { .. }), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_key_cannot_open_a_viewer_session() {
    let env = start("roles", true).await;
    let agent = client_config(&tls_paths(&env.dir, "node")).unwrap();
    let err = connect_one(&env.addr, "test-agent", agent, "it")
        .await
        .err()
        .expect("agent was accepted as viewer");
    assert!(err.is_auth(), "{err}");
    assert!(flanager_proto::tls::check_own_cert(&tls_paths(&env.dir, "client"), "desk").is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_untrusted_client() {
    let env = start("rogue", false).await;
    let rogue = env.dir.join("rogue");
    keygen::init_ca(&rogue, false).unwrap();
    keygen::issue_node(
        &rogue,
        "intruder",
        &rogue,
        "client",
        keygen::Role::Client,
        false,
    )
    .unwrap();
    // Trust the real CA so the server cert verifies, but present a rogue cert.
    let cfg = client_config(&TlsPaths {
        ca_cert: env.dir.join("ca.crt"),
        cert: rogue.join("client.crt"),
        key: rogue.join("client.key"),
    })
    .unwrap();
    let err = connect_one(&env.addr, "test-agent", cfg, "it")
        .await
        .err()
        .expect("must fail");
    assert!(err.is_auth(), "expected auth failure, got {err}");
    assert!(matches!(err, ConnectError::Auth { .. }));
}

/// Pseudo-random printable text that zstd cannot shrink much.
fn noise(seed: &mut u64, len: usize) -> String {
    (0..len)
        .map(|_| {
            *seed ^= *seed << 13;
            *seed ^= *seed >> 7;
            *seed ^= *seed << 17;
            (b'!' + (*seed % 90) as u8) as char
        })
        .collect()
}

fn row(pid: u32, cmdline: String) -> ProcessRow {
    ProcessRow {
        pid,
        ppid: Some(1),
        start_time_unix: 1,
        name: format!("p{pid}"),
        context: ProcessContext::Host,
        user: Some("u".into()),
        state: ProcState::Running,
        cpu_pct: (pid % 100) as f32,
        gpu_pct: None,
        gpu_vram_bytes: None,
        mem_rss_bytes: pid as u64,
        disk_read_bps: None,
        disk_write_bps: None,
        threads: Some(1),
        cmdline,
    }
}

#[test]
fn oversized_detail_is_degraded_not_dropped() {
    let mut seed = 0x9e37_79b9_7f4a_7c15;
    // 3000 processes with 2 KiB incompressible command lines: ~6 MiB raw.
    let detail = HostDetail {
        processes: (0..3000).map(|i| row(i, noise(&mut seed, 2048))).collect(),
        ..Default::default()
    };
    assert!(matches!(
        codec::encode_server(&ServerMsg::Detail(detail.clone())),
        Err(codec::CodecError::FrameTooLarge(_))
    ));
    let frame = flanager_agent::server::encode_detail_bounded(detail).unwrap();
    assert!(frame.len() <= codec::MAX_FRAME_LEN as usize + 5);
    let (flags, payload) = (frame[4], &frame[5..]);
    let ServerMsg::Detail(d) = codec::decode_payload::<ServerMsg>(flags, payload).unwrap() else {
        panic!("not a detail frame")
    };
    assert!(!d.processes.is_empty());
    assert!(
        d.notes.iter().any(|n| n.contains("3000 processes")),
        "{:?}",
        d.notes
    );

    // A normal frame passes through untouched.
    let small = HostDetail {
        processes: (0..300)
            .map(|i| row(i, format!("/usr/bin/p{i} --flag")))
            .collect(),
        ..Default::default()
    };
    let frame = flanager_agent::server::encode_detail_bounded(small.clone()).unwrap();
    let ServerMsg::Detail(d) = codec::decode_payload::<ServerMsg>(frame[4], &frame[5..]).unwrap()
    else {
        panic!()
    };
    assert_eq!(d, small);
}

/// Open a TLS session and complete Hello by hand, returning the raw halves.
async fn raw_session(
    env: &Env,
) -> (
    tokio::io::ReadHalf<flanager_proto::tokio_rustls::client::TlsStream<tokio::net::TcpStream>>,
    tokio::io::WriteHalf<flanager_proto::tokio_rustls::client::TlsStream<tokio::net::TcpStream>>,
) {
    let cfg = client_config(&tls_paths(&env.dir, "client")).unwrap();
    let tcp = tokio::net::TcpStream::connect(&env.addr).await.unwrap();
    let tls = flanager_proto::tokio_rustls::TlsConnector::from(cfg)
        .connect(tls::server_name("test-agent").unwrap(), tcp)
        .await
        .unwrap();
    let (mut rd, mut wr) = tokio::io::split(tls);
    codec::write_client(
        &mut wr,
        &ClientMsg::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "x".repeat(10_000),
        },
    )
    .await
    .unwrap();
    let welcome: ServerMsg = codec::read_msg(&mut rd).await.unwrap();
    assert!(matches!(welcome, ServerMsg::Welcome { .. }));
    (rd, wr)
}

async fn expect_closed<R: tokio::io::AsyncRead + Unpin>(rd: &mut R) {
    let r = tokio::time::timeout(Duration::from_secs(5), codec::read_msg::<ServerMsg, _>(rd))
        .await
        .expect("agent must close the session promptly");
    assert!(r.is_err(), "expected the session to end, got {r:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_oversized_and_compressed_client_frames() {
    use tokio::io::AsyncWriteExt;
    let env = start("bigframe", false).await;

    // Announce a 1 MiB frame: the agent must not wait for or buffer it.
    let (mut rd, mut wr) = raw_session(&env).await;
    let mut hdr = (1u32 << 20).to_le_bytes().to_vec();
    hdr.push(0);
    wr.write_all(&hdr).await.unwrap();
    wr.flush().await.unwrap();
    expect_closed(&mut rd).await;

    // A compressed frame (possible decompression bomb) is refused.
    let (mut rd, mut wr) = raw_session(&env).await;
    let bomb = zstd_bomb();
    let mut frame = ((bomb.len() + 1) as u32).to_le_bytes().to_vec();
    frame.push(0x01);
    frame.extend_from_slice(&bomb);
    wr.write_all(&frame).await.unwrap();
    wr.flush().await.unwrap();
    expect_closed(&mut rd).await;

    // Garbage payload.
    let (mut rd, mut wr) = raw_session(&env).await;
    let mut frame = 9u32.to_le_bytes().to_vec();
    frame.extend_from_slice(&[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]);
    wr.write_all(&frame).await.unwrap();
    wr.flush().await.unwrap();
    expect_closed(&mut rd).await;

    // The agent still serves well-behaved clients.
    let cfg = client_config(&tls_paths(&env.dir, "client")).unwrap();
    let mut conn = connect_one(&env.addr, "test-agent", cfg, "it")
        .await
        .unwrap();
    conn.send(&ClientMsg::Ping(1)).await.unwrap();
    recv_until(&mut conn, |m| matches!(m, ServerMsg::Pong(1))).await;
}

/// 64 MiB of zeros compressed to a few KiB.
fn zstd_bomb() -> Vec<u8> {
    let zeros = vec![0u8; 64 << 20];
    zstd::bulk::compress(&zeros, 19).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_connections_cannot_exhaust_slots() {
    let env = start("flood", false).await;
    // An address other than the client's opens many silent connections
    // (never starting TLS) and holds them.
    let mut idle = Vec::new();
    for _ in 0..200 {
        let sock = tokio::net::TcpSocket::new_v4().unwrap();
        sock.bind("127.0.0.2:0".parse().unwrap()).unwrap();
        if let Ok(s) = sock.connect(env.addr.parse().unwrap()).await {
            idle.push(s);
        }
    }
    assert!(idle.len() >= 100, "only {} connections opened", idle.len());
    // ...and a few more from the client's own address (shared NAT, or the
    // same machine), which stall mid-handshake.
    for _ in 0..20 {
        let s = tokio::net::TcpStream::connect(&env.addr).await.unwrap();
        s.try_write(b"\x16\x03\x01\x02\x00\x01\x00\x01\xfc\x03\x03")
            .unwrap();
        idle.push(s);
    }
    // A legitimate client from another address still gets in at once.
    let cfg = client_config(&tls_paths(&env.dir, "client")).unwrap();
    let mut conn = tokio::time::timeout(
        Duration::from_secs(3),
        connect_one(&env.addr, "test-agent", cfg, "it"),
    )
    .await
    .expect("connect must not wait behind idle connections")
    .unwrap();
    conn.send(&ClientMsg::Ping(2)).await.unwrap();
    recv_until(&mut conn, |m| matches!(m, ServerMsg::Pong(2))).await;
}

struct Panicky {
    calls: u32,
}

impl Collector for Panicky {
    fn static_info(&self) -> HostStaticInfo {
        Fake {
            host_id: "test-agent",
            summaries: Default::default(),
            details: Default::default(),
        }
        .static_info()
    }

    fn sample_summary(&mut self) -> HostSummary {
        HostSummary::default()
    }

    fn sample_detail(&mut self) -> HostDetail {
        self.calls += 1;
        if self.calls <= 2 {
            panic!("collector bug (test)");
        }
        HostDetail::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn collector_panic_skips_a_sample() {
    let env = start_with(
        "panic",
        false,
        Box::new(Panicky { calls: 0 }),
        Default::default(),
        Default::default(),
    )
    .await;
    let cfg = client_config(&tls_paths(&env.dir, "client")).unwrap();
    let mut conn = connect_one(&env.addr, "test-agent", cfg, "it")
        .await
        .unwrap();
    conn.send(&ClientMsg::SetSubscription {
        mode: SubscriptionMode::Detail,
        interval_ms: 250,
    })
    .await
    .unwrap();
    // Two panicking samples are skipped; the third arrives.
    recv_until(&mut conn, |m| matches!(m, ServerMsg::Detail(_))).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscription_churn_does_not_spin_the_sampler() {
    let env = start("churn", false).await;
    let cfg = client_config(&tls_paths(&env.dir, "client")).unwrap();
    let mut conn = connect_one(&env.addr, "test-agent", cfg, "it")
        .await
        .unwrap();
    let before = env.details.load(Ordering::SeqCst);
    let t0 = std::time::Instant::now();
    for i in 0..2000 {
        let mode = if i % 2 == 0 {
            SubscriptionMode::Detail
        } else {
            SubscriptionMode::Overview
        };
        conn.send(&ClientMsg::SetSubscription {
            mode,
            interval_ms: 250,
        })
        .await
        .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let secs = t0.elapsed().as_secs_f64();
    let samples = env.details.load(Ordering::SeqCst) - before;
    // At most one detail sample per 250 ms, plus slack.
    assert!(
        (samples as f64) <= secs * 4.0 + 3.0,
        "{samples} detail samples in {secs:.2}s"
    );
}

/// A collector whose first summary never returns, like statfs on a dead
/// mount.
struct Stuck;

impl Collector for Stuck {
    fn static_info(&self) -> HostStaticInfo {
        Fake {
            host_id: "test-agent",
            summaries: Default::default(),
            details: Default::default(),
        }
        .static_info()
    }

    fn sample_summary(&mut self) -> HostSummary {
        loop {
            std::thread::park();
        }
    }

    fn sample_detail(&mut self) -> HostDetail {
        HostDetail::default()
    }
}

#[test]
fn stuck_sampler_does_not_block_shutdown() {
    let mut core = AgentCore::start(Box::new(Stuck), 60, false);
    std::thread::sleep(Duration::from_millis(200));
    let t0 = std::time::Instant::now();
    core.stop_within(Duration::from_millis(300));
    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "stop took {:?}",
        t0.elapsed()
    );
}

#[test]
fn oversized_history_keeps_the_newest_samples() {
    let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    // Random values everywhere: ~6 MiB that zstd cannot shrink enough.
    let samples: Vec<HostSummary> = (0..80_000u64)
        .map(|i| HostSummary {
            timestamp_unix_ms: i,
            uptime_secs: next(),
            mem_used_bytes: next(),
            swap_used_bytes: next(),
            disk_read_bps: next(),
            disk_write_bps: next(),
            net_rx_bps: next(),
            net_tx_bps: next(),
            ..Default::default()
        })
        .collect();
    assert!(matches!(
        codec::encode_server(&ServerMsg::History {
            samples: samples.clone()
        }),
        Err(codec::CodecError::FrameTooLarge(_))
    ));
    let frame = flanager_agent::server::encode_history_bounded(samples).unwrap();
    let ServerMsg::History { samples: got } =
        codec::decode_payload::<ServerMsg>(frame[4], &frame[5..]).unwrap()
    else {
        panic!("not a history frame")
    };
    assert!(!got.is_empty() && got.len() < 80_000);
    assert_eq!(got.last().unwrap().timestamp_unix_ms, 79_999, "newest kept");
}

mod updates {
    use super::*;
    use ::ring::signature::{Ed25519KeyPair, KeyPair};
    use flanager_agent::update::Receiver;
    use flanager_proto::client::push_update;
    use flanager_update::installed::{Installed, Layout, target};
    use flanager_update::{Asset, Component, Manifest};
    use parking_lot::Mutex;

    struct Rig {
        env: Env,
        key: Ed25519KeyPair,
        launched: Arc<Mutex<Vec<PathBuf>>>,
        spool: PathBuf,
    }

    async fn rig(tag: &str, enabled: bool, packaged: bool) -> Rig {
        let env = start(tag, false).await;
        let doc = Ed25519KeyPair::generate_pkcs8(&::ring::rand::SystemRandom::new()).unwrap();
        let key = Ed25519KeyPair::from_pkcs8(doc.as_ref()).unwrap();
        let launched = Arc::new(Mutex::new(Vec::new()));
        let spool = env.dir.join("spool");
        let log = launched.clone();
        env.shared.accept_updates(Receiver {
            enabled,
            installed: packaged.then(|| Installed {
                format: "deb".into(),
                version: "0.2.0".parse().unwrap(),
            }),
            keys: vec![flanager_update::hex(key.public_key().as_ref())],
            spool: spool.clone(),
            launch: Arc::new(move |p| {
                log.lock().push(p.to_owned());
                Ok(())
            }),
            layout: Layout {
                bin: env.dir.clone(),
                markers: env.dir.clone(),
                work: env.dir.clone(),
            },
            busy: Arc::default(),
        });
        Rig {
            env,
            key,
            launched,
            spool,
        }
    }

    fn release(key: &Ed25519KeyPair, version: &str, package: &[u8]) -> (Vec<u8>, String) {
        let digest = ::ring::digest::digest(&::ring::digest::SHA256, package);
        let m = Manifest::new(
            version.parse().unwrap(),
            1,
            vec![Asset {
                name: "agent.deb".into(),
                component: Component::Agent,
                target: target("deb"),
                size: package.len() as u64,
                sha256: flanager_update::hex(digest.as_ref()),
            }],
        );
        let raw = serde_json::to_vec(&m).unwrap();
        let sig = key.sign(&flanager_update::manifest::signed_bytes(&raw));
        (raw, flanager_update::hex(sig.as_ref()))
    }

    async fn connect(env: &Env) -> flanager_proto::client::Connection {
        let tls = client_config(&tls_paths(&env.dir, "client")).unwrap();
        connect_one(&env.addr, "test-agent", tls, "t")
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_genuine_newer_release_is_stored_and_launched_once() {
        let r = rig("upd-ok", true, true).await;
        // Several chunks, with a partial last one.
        let package: Vec<u8> = (0..UPDATE_CHUNK * 2 + 77).map(|i| i as u8).collect();
        let (raw, sig) = release(&r.key, "0.3.0", &package);
        std::fs::create_dir_all(&r.spool).unwrap();
        std::fs::write(r.spool.join("leftover"), "x").unwrap();
        let mut conn = connect(&r.env).await;
        let u = conn.host_info.update.clone().unwrap();
        assert_eq!((u.target, u.blocked), (Some(target("deb")), None));
        let mut seen = 0;
        push_update(&mut conn, &raw, &sig, &package, |n| seen = n)
            .await
            .unwrap();
        assert_eq!(seen, package.len() as u64);
        assert_eq!(*r.launched.lock(), std::slice::from_ref(&r.spool));
        assert_eq!(std::fs::read(r.spool.join("agent.deb")).unwrap(), package);
        assert!(!r.spool.join("leftover").exists());
        // The files stay untouched until the installer has reported.
        let mut conn = connect(&r.env).await;
        let e = push_update(&mut conn, &raw, &sig, &package, |_| {})
            .await
            .unwrap_err();
        assert!(e.contains("already in progress"), "{e}");
        let failed = r#"{"version":"0.3.0","ok":false,"message":"no","finished_unix":1}"#;
        std::fs::write(r.env.dir.join("result.json"), failed).unwrap();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let mut conn = connect(&r.env).await;
        push_update(&mut conn, &raw, &sig, &package, |_| {})
            .await
            .unwrap();
        assert_eq!(r.launched.lock().len(), 2);
    }

    #[tokio::test]
    async fn forged_old_or_altered_releases_never_launch() {
        let r = rig("upd-bad", true, true).await;
        let package = b"genuine package".to_vec();
        let (raw, sig) = release(&r.key, "0.3.0", &package);
        let doc = Ed25519KeyPair::generate_pkcs8(&::ring::rand::SystemRandom::new()).unwrap();
        let stranger = Ed25519KeyPair::from_pkcs8(doc.as_ref()).unwrap();
        let (_, forged) = release(&stranger, "0.3.0", &package);
        let (old, old_sig) = release(&r.key, "0.2.0", &package);
        for (m, s, p, want) in [
            (&raw, &forged, &package, "not signed by a trusted"),
            (&old, &old_sig, &package, "not newer"),
            (&raw, &sig, &b"genuine packagE".to_vec(), "does not match"),
            (&raw, &sig, &b"short".to_vec(), "different package"),
        ] {
            // The slot must be free again after every refusal.
            let mut conn = connect(&r.env).await;
            let e = push_update(&mut conn, m, s, p, |_| {}).await.unwrap_err();
            assert!(e.contains(want), "{e}");
        }
        // More data than promised, sent by a client that ignores the size.
        let mut conn = connect(&r.env).await;
        conn.send(&ClientMsg::UpdateBegin {
            manifest: raw.clone(),
            signature: sig.clone(),
        })
        .await
        .unwrap();
        conn.send(&ClientMsg::UpdateChunk(vec![0; 1000]))
            .await
            .unwrap();
        conn.send(&ClientMsg::UpdateFinish).await.unwrap();
        recv_until(
            &mut conn,
            |m| matches!(m, ServerMsg::Update(Err(e)) if e.contains("larger")),
        )
        .await;
        // A finish without a transfer is ignored and the session survives.
        conn.send(&ClientMsg::Ping(5)).await.unwrap();
        assert_eq!(
            recv_until(&mut conn, |m| !matches!(m, ServerMsg::Summary(_))).await,
            ServerMsg::Pong(5)
        );
        assert!(r.launched.lock().is_empty());
        let mut conn = connect(&r.env).await;
        push_update(&mut conn, &raw, &sig, &package, |_| {})
            .await
            .unwrap();
        assert_eq!(r.launched.lock().len(), 1);
    }

    #[tokio::test]
    async fn updates_need_opt_in_and_a_package() {
        for (tag, enabled, packaged, want) in [
            ("upd-off", false, true, "allow_updates"),
            ("upd-raw", true, false, "not installed from a package"),
        ] {
            let r = rig(tag, enabled, packaged).await;
            let (raw, sig) = release(&r.key, "0.3.0", b"p");
            let mut conn = connect(&r.env).await;
            let blocked = conn.host_info.update.clone().unwrap().blocked.unwrap();
            assert!(blocked.contains(want), "{blocked}");
            // Also enforced against a client that asks anyway.
            conn.send(&ClientMsg::UpdateBegin {
                manifest: raw,
                signature: sig,
            })
            .await
            .unwrap();
            recv_until(
                &mut conn,
                |m| matches!(m, ServerMsg::Update(Err(e)) if e.contains(want)),
            )
            .await;
            assert!(!r.spool.exists());
        }
    }

    #[tokio::test]
    async fn one_transfer_at_a_time() {
        let r = rig("upd-busy", true, true).await;
        let (raw, sig) = release(&r.key, "0.3.0", b"package");
        let mut first = connect(&r.env).await;
        first
            .send(&ClientMsg::UpdateBegin {
                manifest: raw.clone(),
                signature: sig.clone(),
            })
            .await
            .unwrap();
        recv_until(&mut first, |m| matches!(m, ServerMsg::Update(Ok(_)))).await;
        let mut second = connect(&r.env).await;
        let e = push_update(&mut second, &raw, &sig, b"package", |_| {})
            .await
            .unwrap_err();
        assert!(e.contains("already in progress"), "{e}");
        // An abandoned transfer frees the slot.
        drop(first);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut third = connect(&r.env).await;
        push_update(&mut third, &raw, &sig, b"package", |_| {})
            .await
            .unwrap();
    }
}

mod restart {
    use super::*;
    use flanager_agent::restart::Restarter;
    use flanager_proto::client::{Target, restart_agent};

    #[tokio::test]
    async fn an_agent_restarts_only_if_its_viewer_can_come_back() {
        // Only for its certificates.
        let env = start("restart", false).await;
        let config = env.dir.join("agent.toml");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let port = addr.rsplit_once(':').unwrap().1;
        let good = format!(
            "[agent]\nhost_id = \"test-agent\"\nlisten = \"{addr}\"\n[tls]\nca_cert = \"ca.crt\"\nserver_cert = \"node.crt\"\nserver_key = \"node.key\"\n"
        );
        drop(listener);
        // Each turn of the loop is one life of the agent process.
        let stop = Arc::new(tokio::sync::Notify::new());
        let (path, bind, tls) = (config.clone(), addr.clone(), tls_paths(&env.dir, "node"));
        let lives = std::thread::spawn(move || {
            for life in 1..=2 {
                let fake = Fake {
                    host_id: "test-agent",
                    summaries: Default::default(),
                    details: Default::default(),
                };
                let core = AgentCore::start(Box::new(fake), 60, false);
                let launch = stop.clone();
                core.shared.accept_restarts(Restarter {
                    config: path.clone(),
                    host_id: "test-agent".into(),
                    started_unix_ms: life,
                    blocked: (life == 2).then(|| "started by hand".into()),
                    launch: Arc::new(move |_| {
                        launch.notify_one();
                        Ok(())
                    }),
                });
                let rt = tokio::runtime::Runtime::new().unwrap();
                rt.block_on(async {
                    let listener = TcpListener::bind(&bind).await.unwrap();
                    let acceptor = TlsAcceptor::from(server_config(&tls).unwrap());
                    let end = async {
                        stop.notified().await;
                        // Let the answer out first, as a service manager would.
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    };
                    let limit = Duration::from_secs(20);
                    let _ = tokio::time::timeout(
                        limit,
                        serve(listener, acceptor, core.shared.clone(), end),
                    )
                    .await;
                });
                rt.shutdown_background();
            }
        });
        let target = Target {
            host_id: "test-agent".into(),
            endpoints: vec![addr.clone()],
            tls: client_config(&tls_paths(&env.dir, "client")).unwrap(),
            client_name: "t".into(),
            finder: None,
        };
        while target.connect().await.is_err() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // What would leave the machine without an agent this viewer can use.
        let other = env.dir.join("other");
        keygen::init_ca(&other, false).unwrap();
        keygen::issue_node(
            &other,
            "test-agent",
            &other,
            "node",
            keygen::Role::Agent,
            false,
        )
        .unwrap();
        let elsewhere = format!("192.0.2.15:{port}");
        for (from, to, why) in [
            ("[tls]", "nonsense = 1\n[tls]", "nonsense"),
            ("node.key", "gone.key", "gone.key"),
            ("test-agent", "renamed", "certificate"),
            (&addr, "127.0.0.1:1", "listen is"),
            (&addr, &elsewhere, "could not connect again"),
        ] {
            std::fs::write(&config, good.replacen(from, to, 1)).unwrap();
            let e = restart_agent(&target).await.unwrap_err();
            assert!(e.contains(why), "{to}: {e}");
        }
        let foreign = good
            .replace("ca.crt", "other/ca.crt")
            .replace("node.", "other/node.");
        std::fs::write(&config, foreign).unwrap();
        let e = restart_agent(&target).await.unwrap_err();
        assert!(e.contains("ca_cert"), "{e}");
        let conn = target.connect().await.unwrap();
        assert_eq!(conn.host_info.restart.unwrap().started_unix_ms, 1);

        std::fs::write(&config, &good).unwrap();
        restart_agent(&target).await.unwrap();
        let conn = target.connect().await.unwrap();
        assert_eq!(conn.host_info.restart.unwrap().started_unix_ms, 2);
        let e = restart_agent(&target).await.unwrap_err();
        assert_eq!(e, "started by hand");
        drop(lives);
    }
}
