//! The agent: a sampler thread feeding a ring buffer and per-client sessions.
//!
//! Collection tiers:
//! - **Idle**: no client, or no client in Detail mode. The sampler calls
//!   `sample_summary` at 1 Hz into the ring buffer; processes are not
//!   enumerated.
//! - **Overview**: sessions forward the 1 Hz summaries.
//! - **Detail**: at least one session wants detail; the sampler calls
//!   `sample_detail` at the fastest requested interval, encodes each frame
//!   once and shares it between sessions. The ring buffer still gets exactly
//!   one summary per second.

use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use flanager_proto::tokio_rustls::TlsAcceptor;
use parking_lot::{Condvar, Mutex};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};
use tracing::{debug, error, info, warn};

use crate::restart::{Restarter, Viewer};
use flanager_collect::{Collector, kill_process};
use flanager_proto::codec::{self, CodecError};
use flanager_proto::find;
use flanager_proto::ring::HistoryRing;
use flanager_proto::{
    ClientMsg, HostStaticInfo, PROTOCOL_VERSION, ServerMsg, SubscriptionMode, UpdateReply,
    clamp_interval_ms, error_code,
};

const SUMMARY_PERIOD: Duration = Duration::from_millis(1000);
/// Ring buffer samples closer together than this are dropped (keeps 1 Hz).
const RING_MIN_SPACING: Duration = Duration::from_millis(900);
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
const TLS_TIMEOUT: Duration = Duration::from_secs(10);
/// Detail samples are never taken closer together than this.
const MIN_DETAIL_SPACING: Duration = Duration::from_millis(flanager_proto::MIN_INTERVAL_MS as u64);
/// Clients ping every 10 s; a silent client is dropped after this long.
const CLIENT_SILENCE_LIMIT: Duration = Duration::from_secs(35);
/// A client that stops reading (hung, suspended) is dropped after a frame
/// could not be written for this long, instead of holding a slot forever.
const WRITE_TIMEOUT: Duration = Duration::from_secs(20);
/// A restart that was started ends this process within this time. Shorter
/// than `CLIENT_SILENCE_LIMIT`, so that the viewer still hears about it.
const RESTART_LIMIT: Duration = Duration::from_secs(25);
/// Authenticated sessions.
const MAX_SESSIONS: usize = 64;
/// Unauthenticated connections still in the TLS handshake, in total and per
/// source address, so that anyone who can reach the port cannot use up the
/// session slots.
const MAX_HANDSHAKES: usize = 32;
const MAX_HANDSHAKES_PER_IP: u32 = 4;
/// Client messages are a few bytes; anything bigger is a broken client.
const MAX_CLIENT_FRAME: u32 = 64 * 1024;
/// Consecutive collector panics after which the process exits so that the
/// service manager restarts it with fresh state.
const MAX_SAMPLER_PANICS: u32 = 5;
/// The watchdog looks at the sampler this often. It counts its own checks
/// rather than wall time, so a suspended machine is not mistaken for a
/// stuck sampler.
const WATCHDOG_TICK: Duration = Duration::from_secs(10);
/// Checks without progress before warning (about a minute) and before
/// exiting so the service manager restarts the agent (about 5 minutes).
const WATCHDOG_WARN_TICKS: u32 = 6;
const WATCHDOG_EXIT_TICKS: u32 = 30;
/// How long shutdown waits for a sampler that may be stuck in a system call.
const SAMPLER_JOIN_WAIT: Duration = Duration::from_secs(5);
/// At most this many connection-level log lines per minute; the rest are
/// counted and summarized (port scanners must not flood the log).
const CONN_LOG_BURST: u32 = 20;

/// A pre-encoded frame shared by every session that sends it.
#[derive(Debug)]
pub struct Frame {
    pub seq: u64,
    pub at: Instant,
    pub bytes: Vec<u8>,
}

/// State shared between the sampler thread and sessions.
pub struct Shared {
    /// Kept current by the sampler, see `Collector::static_info`.
    info: Mutex<HostStaticInfo>,
    allow_actions: bool,
    /// Handles updates sent by viewers; unset until the agent opts in.
    updates: std::sync::OnceLock<Arc<crate::update::Receiver>>,
    /// The listener, once viewers may be told how to reach this agent.
    listen: std::sync::OnceLock<SocketAddr>,
    /// Restarts this agent for viewers; unset in tests.
    restarter: std::sync::OnceLock<Arc<Restarter>>,
    ring: Mutex<HistoryRing>,
    /// Detail interval (ms) requested by each session in Detail mode.
    demand: Mutex<HashMap<u64, u32>>,
    wake: Condvar,
    wake_lock: Mutex<bool>,
    stop: AtomicBool,
    next_session: AtomicU64,
    /// Bumped by the sampler on every pass, watched by the watchdog.
    progress: AtomicU64,
    summary_tx: watch::Sender<Option<Arc<Frame>>>,
    detail_tx: watch::Sender<Option<Arc<Frame>>>,
}

impl Shared {
    fn min_detail_interval(&self) -> Option<Duration> {
        self.demand
            .lock()
            .values()
            .min()
            .map(|ms| Duration::from_millis(*ms as u64))
    }

    fn set_demand(&self, session: u64, interval_ms: Option<u32>) {
        {
            let mut d = self.demand.lock();
            match interval_ms {
                Some(ms) => {
                    d.insert(session, ms);
                }
                None => {
                    d.remove(&session);
                }
            }
        }
        self.notify();
    }

    fn notify(&self) {
        let mut woken = self.wake_lock.lock();
        *woken = true;
        self.wake.notify_one();
    }

    /// Tell viewers about, and handle, updates. Call before serving.
    pub fn accept_updates(&self, receiver: crate::update::Receiver) {
        let _ = self.updates.set(Arc::new(receiver));
    }

    /// Tell viewers the addresses of this agent. Call before serving.
    pub fn report_addresses(&self, listen: SocketAddr) {
        let _ = self.listen.set(listen);
    }

    /// Let viewers restart this agent. Call before serving.
    pub fn accept_restarts(&self, restarter: Restarter) {
        let _ = self.restarter.set(Arc::new(restarter));
    }

    pub fn history(&self, max: usize) -> Vec<flanager_proto::HostSummary> {
        self.ring.lock().last_n(max)
    }

    pub fn ring_len(&self) -> usize {
        self.ring.lock().len()
    }

    pub fn detail_demand(&self) -> usize {
        self.demand.lock().len()
    }
}

/// A running agent core (sampler + shared state), independent of the network.
pub struct AgentCore {
    pub shared: Arc<Shared>,
    sampler: Option<std::thread::JoinHandle<()>>,
    watchdog: Option<std::thread::JoinHandle<()>>,
}

impl AgentCore {
    pub fn start(collector: Box<dyn Collector>, ring_secs: u32, allow_actions: bool) -> Self {
        let (summary_tx, _) = watch::channel(None);
        let (detail_tx, _) = watch::channel(None);
        let shared = Arc::new(Shared {
            info: Mutex::new(collector.static_info()),
            allow_actions,
            updates: std::sync::OnceLock::new(),
            listen: std::sync::OnceLock::new(),
            restarter: std::sync::OnceLock::new(),
            ring: Mutex::new(HistoryRing::new(ring_secs as usize)),
            demand: Mutex::new(HashMap::new()),
            wake: Condvar::new(),
            wake_lock: Mutex::new(false),
            stop: AtomicBool::new(false),
            next_session: AtomicU64::new(1),
            progress: AtomicU64::new(0),
            summary_tx,
            detail_tx,
        });
        let s = shared.clone();
        let sampler = std::thread::Builder::new()
            .name("flanager-sampler".into())
            .spawn(move || sampler_loop(collector, s))
            .expect("spawn sampler thread");
        let s = shared.clone();
        let watchdog = std::thread::Builder::new()
            .name("flanager-watchdog".into())
            .spawn(move || watchdog_loop(&s))
            .map_err(|e| warn!("sampler watchdog not running: {e}"))
            .ok();
        Self {
            shared,
            sampler: Some(sampler),
            watchdog,
        }
    }

    pub fn stop(&mut self) {
        self.stop_within(SAMPLER_JOIN_WAIT);
    }

    /// Stop, but give a sampler stuck in a system call only `wait` to end.
    pub fn stop_within(&mut self, wait: Duration) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.shared.notify();
        if let Some(h) = self.watchdog.take() {
            h.thread().unpark();
            let _ = h.join();
        }
        if let Some(h) = self.sampler.take() {
            let give_up = Instant::now() + wait;
            while !h.is_finished() && Instant::now() < give_up {
                std::thread::sleep(Duration::from_millis(20));
            }
            if h.is_finished() {
                let _ = h.join();
            } else {
                warn!("the sampler did not stop; exiting without it");
            }
        }
    }
}

#[derive(Debug, PartialEq)]
enum Watch {
    Fine,
    Warn,
    Resumed { checks: u32 },
    Exit,
}

/// Progress check of the sampler, one call per watchdog tick.
#[derive(Default)]
struct Watchdog {
    last: u64,
    stuck: u32,
}

impl Watchdog {
    fn check(&mut self, progress: u64) -> Watch {
        if progress != self.last {
            self.last = progress;
            let checks = std::mem::take(&mut self.stuck);
            return if checks >= WATCHDOG_WARN_TICKS {
                Watch::Resumed { checks }
            } else {
                Watch::Fine
            };
        }
        self.stuck += 1;
        match self.stuck {
            n if n >= WATCHDOG_EXIT_TICKS => Watch::Exit,
            WATCHDOG_WARN_TICKS => Watch::Warn,
            _ => Watch::Fine,
        }
    }
}

/// Wait for a whole `tick`; `false` as soon as `stop` is set and the thread
/// unparked. `park_timeout` may return early, and on a busy Windows machine
/// often does: taken for ticks, such returns end a healthy agent within seconds.
fn wait_tick(stop: &AtomicBool, tick: Duration) -> bool {
    let started = Instant::now();
    while !stop.load(Ordering::SeqCst) {
        let left = tick.saturating_sub(started.elapsed());
        if left.is_zero() {
            return true;
        }
        std::thread::park_timeout(left);
    }
    false
}

fn watchdog_loop(shared: &Shared) {
    let mut dog = Watchdog {
        last: shared.progress.load(Ordering::Relaxed),
        stuck: 0,
    };
    while wait_tick(&shared.stop, WATCHDOG_TICK) {
        match dog.check(shared.progress.load(Ordering::Relaxed)) {
            Watch::Fine => {}
            Watch::Warn => warn!(
                "the sampler has not finished a pass in about {} s (a system call is not \
                 returning); clients get no new data",
                WATCHDOG_WARN_TICKS as u64 * WATCHDOG_TICK.as_secs()
            ),
            Watch::Resumed { checks } => info!(
                "the sampler is running again after about {} s",
                checks as u64 * WATCHDOG_TICK.as_secs()
            ),
            Watch::Exit => {
                tracing::error!("the sampler is stuck; exiting so that the agent is restarted");
                std::process::exit(1);
            }
        }
    }
}

impl Drop for AgentCore {
    fn drop(&mut self) {
        self.stop();
    }
}

fn sampler_loop(mut collector: Box<dyn Collector>, shared: Arc<Shared>) {
    let mut seq: u64 = 0;
    let mut last_ring_push: Option<Instant> = None;
    let mut next_summary = Instant::now();
    let mut next_detail = Instant::now();
    let mut detail_active = false;
    let mut last_detail: Option<Instant> = None;
    let mut panics = 0u32;

    while !shared.stop.load(Ordering::SeqCst) {
        shared.progress.fetch_add(1, Ordering::Relaxed);
        let now = Instant::now();
        let detail_interval = shared.min_detail_interval();
        // A faster subscriber must not wait for the old (up to 5s) deadline.
        if let Some(interval) = detail_interval {
            let spacing = if detail_active {
                interval
            } else {
                MIN_DETAIL_SPACING
            };
            next_detail = last_detail.map_or(now, |t| t + spacing);
        }
        detail_active = detail_interval.is_some();

        let mut summary = None;
        if let Some(interval) = detail_interval
            && now >= next_detail
        {
            last_detail = Some(now);
            let Some(detail) = guarded(&mut panics, || collector.sample_detail()) else {
                continue;
            };
            summary = Some(detail.summary.clone());
            seq += 1;
            match encode_detail_bounded(detail) {
                Ok(bytes) => {
                    shared.detail_tx.send_replace(Some(Arc::new(Frame {
                        seq,
                        at: Instant::now(),
                        bytes,
                    })));
                }
                Err(e) => warn!("cannot encode detail frame: {e}"),
            }
            next_detail = now + interval;
        } else if now >= next_summary {
            summary = guarded(&mut panics, || collector.sample_summary());
            if summary.is_none() {
                next_summary = now + SUMMARY_PERIOD;
            }
        }

        if let Some(s) = summary {
            let info = collector.static_info();
            if *shared.info.lock() != info {
                *shared.info.lock() = info;
            }
            let due = last_ring_push.is_none_or(|t| now.duration_since(t) >= RING_MIN_SPACING);
            if due {
                last_ring_push = Some(now);
                next_summary = now + SUMMARY_PERIOD;
                shared.ring.lock().push(s.clone());
                seq += 1;
                match codec::encode_server(&ServerMsg::Summary(s)) {
                    Ok(bytes) => {
                        shared.summary_tx.send_replace(Some(Arc::new(Frame {
                            seq,
                            at: Instant::now(),
                            bytes,
                        })));
                    }
                    Err(e) => warn!("cannot encode summary frame: {e}"),
                }
            }
        }

        // Sleep until the next due sample, or until demand changes.
        let now = Instant::now();
        let mut wake_at = next_summary;
        if detail_active {
            wake_at = wake_at.min(next_detail);
        }
        let wait = wake_at.saturating_duration_since(now);
        let mut woken = shared.wake_lock.lock();
        if !*woken && !wait.is_zero() {
            shared.wake.wait_for(&mut woken, wait);
        }
        *woken = false;
    }
}

/// Run one collector call, turning a panic into a skipped sample. The panic
/// hook has already logged it. Repeated panics mean the collector state is
/// broken: exit so the service manager restarts the agent.
fn guarded<T>(panics: &mut u32, f: impl FnOnce() -> T) -> Option<T> {
    match std::panic::catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => {
            *panics = 0;
            Some(v)
        }
        Err(_) => {
            *panics += 1;
            error!("collector panicked ({} in a row); sample skipped", *panics);
            if *panics >= MAX_SAMPLER_PANICS {
                error!("collector keeps panicking; exiting so the agent restarts");
                std::process::exit(1);
            }
            std::thread::sleep(Duration::from_millis(500));
            None
        }
    }
}

/// Encode a history reply, dropping the oldest half of the samples until it
/// fits in a frame. Failing instead would end the session, and the client
/// would reconnect and ask again.
pub fn encode_history_bounded(
    mut samples: Vec<flanager_proto::HostSummary>,
) -> Result<Vec<u8>, CodecError> {
    loop {
        let msg = ServerMsg::History { samples };
        match codec::encode_server(&msg) {
            Err(CodecError::FrameTooLarge(_)) => {}
            other => return other,
        }
        let ServerMsg::History { samples: mut s } = msg else {
            unreachable!()
        };
        if s.is_empty() {
            return codec::encode_server(&ServerMsg::History { samples: s });
        }
        s.drain(..s.len().div_ceil(2));
        samples = s;
    }
}

/// Encode a detail frame, shrinking it when it exceeds the frame limit
/// (thousands of processes with long, incompressible command lines):
/// shorter command lines first, then none, then only the busiest processes.
pub fn encode_detail_bounded(detail: flanager_proto::HostDetail) -> Result<Vec<u8>, CodecError> {
    let total = detail.processes.len();
    let mut msg = ServerMsg::Detail(detail);
    for step in 0..12 {
        match codec::encode_server(&msg) {
            Err(CodecError::FrameTooLarge(_)) => {}
            other => return other,
        }
        let ServerMsg::Detail(d) = &mut msg else {
            unreachable!()
        };
        let what = match step {
            0 => {
                for p in &mut d.processes {
                    truncate_at_char(&mut p.cmdline, 128);
                }
                "command lines are shortened".to_string()
            }
            1 => {
                d.processes.iter_mut().for_each(|p| p.cmdline.clear());
                "command lines are omitted".to_string()
            }
            _ => {
                d.processes.sort_by(|a, b| {
                    b.cpu_pct
                        .total_cmp(&a.cpu_pct)
                        .then(b.mem_rss_bytes.cmp(&a.mem_rss_bytes))
                });
                d.processes.truncate(d.processes.len() / 2);
                format!(
                    "showing the {} busiest without command lines",
                    d.processes.len()
                )
            }
        };
        let note = format!("{total} processes exceed the frame size limit; {what}");
        if step == 0 {
            d.notes.push(note);
        } else if let Some(n) = d.notes.last_mut() {
            *n = note;
        }
    }
    codec::encode_server(&msg)
}

fn truncate_at_char(s: &mut String, max: usize) {
    if s.len() > max {
        let mut cut = max;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
    }
}

/// Fixed-window limiter for connection-level log lines.
struct LogLimiter {
    window_start: Instant,
    used: u32,
    suppressed: u32,
}

impl LogLimiter {
    fn new() -> Self {
        Self {
            window_start: Instant::now(),
            used: 0,
            suppressed: 0,
        }
    }

    /// True when a line may be logged now.
    fn allow(&mut self) -> bool {
        if self.window_start.elapsed() >= Duration::from_secs(60) {
            if self.suppressed > 0 {
                info!(
                    "{} more connection messages in the last minute were not logged",
                    self.suppressed
                );
            }
            *self = Self::new();
        }
        if self.used < CONN_LOG_BURST {
            self.used += 1;
            true
        } else {
            self.suppressed += 1;
            false
        }
    }
}

static CONN_LOG: std::sync::LazyLock<Mutex<LogLimiter>> =
    std::sync::LazyLock::new(|| Mutex::new(LogLimiter::new()));

/// Log a connection-level event at info, subject to [`LogLimiter`].
macro_rules! conn_info {
    ($($arg:tt)*) => {
        if CONN_LOG.lock().allow() {
            info!($($arg)*);
        }
    };
}

/// Connections still in the TLS handshake. When an address, or the agent
/// as a whole, is at its limit, the oldest pending handshake is cancelled
/// to make room: a real client completes its handshake in milliseconds, so
/// only connections that stall (slowloris) lose their place, and stalled
/// connections can never lock a client out.
#[derive(Default)]
struct Pending {
    inner: Mutex<PendingInner>,
}

#[derive(Default)]
struct PendingInner {
    next_id: u64,
    /// Oldest first.
    entries: std::collections::VecDeque<(u64, IpAddr, Arc<tokio::sync::Notify>)>,
}

impl Pending {
    /// Register a new handshake, evicting older ones if needed. The returned
    /// slot's `cancelled` future resolves when it is evicted.
    fn enter(self: &Arc<Self>, ip: IpAddr) -> (PendingSlot, usize) {
        let mut g = self.inner.lock();
        let mut evicted = 0;
        let same_ip = g.entries.iter().filter(|(_, i, _)| *i == ip).count();
        if same_ip >= MAX_HANDSHAKES_PER_IP as usize
            && let Some(pos) = g.entries.iter().position(|(_, i, _)| *i == ip)
            && let Some((_, _, n)) = g.entries.remove(pos)
        {
            n.notify_one();
            evicted += 1;
        }
        if g.entries.len() >= MAX_HANDSHAKES
            && let Some((_, _, n)) = g.entries.pop_front()
        {
            n.notify_one();
            evicted += 1;
        }
        let id = g.next_id;
        g.next_id += 1;
        let cancel = Arc::new(tokio::sync::Notify::new());
        g.entries.push_back((id, ip, cancel.clone()));
        (
            PendingSlot {
                pending: self.clone(),
                id,
                cancel,
            },
            evicted,
        )
    }
}

struct PendingSlot {
    pending: Arc<Pending>,
    id: u64,
    cancel: Arc<tokio::sync::Notify>,
}

impl Drop for PendingSlot {
    fn drop(&mut self) {
        let mut g = self.pending.inner.lock();
        if let Some(pos) = g.entries.iter().position(|(id, _, _)| *id == self.id) {
            g.entries.remove(pos);
        }
    }
}

/// Serve clients on `listener` until `shutdown` resolves.
pub async fn serve<F>(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    shared: Arc<Shared>,
    shutdown: F,
) -> std::io::Result<()>
where
    F: Future<Output = ()>,
{
    let sessions = Arc::new(Semaphore::new(MAX_SESSIONS));
    let pending = Arc::new(Pending::default());
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            _ = &mut shutdown => {
                info!("shutting down");
                return Ok(());
            }
            accepted = listener.accept() => {
                let (tcp, peer) = match accepted {
                    Ok(x) => x,
                    Err(e) => {
                        // Typically EMFILE/ENFILE: back off instead of spinning.
                        conn_info!("accept failed: {e}");
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        continue;
                    }
                };
                let (slot, evicted) = pending.enter(peer.ip());
                if evicted > 0 {
                    conn_info!("{peer}: too many pending handshakes; cancelled the oldest");
                }
                let _ = tcp.set_nodelay(true);
                let acceptor = acceptor.clone();
                let shared = shared.clone();
                let sessions = sessions.clone();
                tokio::spawn(async move {
                    let accept = acceptor.accept(tcp).into_fallible();
                    let handshake = tokio::time::timeout(TLS_TIMEOUT, accept);
                    let tls = tokio::select! {
                        r = handshake => r,
                        _ = slot.cancel.notified() => {
                            debug!("{peer}: pending handshake evicted");
                            return;
                        }
                    };
                    let tls = match tls {
                        Ok(Ok(s)) => {
                            drop(slot);
                            s
                        }
                        Ok(Err((e, tcp))) => {
                            conn_info!("{peer}: TLS handshake rejected: {e}");
                            // Still counted as pending, so rejected floods
                            // cannot pile up lingering sockets.
                            tokio::select! {
                                _ = linger_close(tcp) => {}
                                _ = slot.cancel.notified() => {}
                            }
                            return;
                        }
                        Err(_) => {
                            debug!("{peer}: TLS handshake timed out");
                            return;
                        }
                    };
                    let Ok(_session) = sessions.try_acquire_owned() else {
                        conn_info!("{peer}: too many sessions ({MAX_SESSIONS}), closing");
                        return;
                    };
                    let peer_name = peer.to_string();
                    let (tcp, session) = tls.get_ref();
                    let viewer = Viewer {
                        reached: tcp.local_addr().ok(),
                        certs: session
                            .peer_certificates()
                            .unwrap_or_default()
                            .iter()
                            .map(|c| c.clone().into_owned())
                            .collect(),
                    };
                    match run_session(tls, shared, &peer_name, viewer).await {
                        Ok(()) => debug!("{peer_name}: session closed"),
                        Err(e) if e.is_disconnect() => debug!("{peer_name}: disconnected"),
                        Err(e) => conn_info!("{peer_name}: session ended: {e}"),
                    }
                });
            }
        }
    }
}

/// Close a connection whose handshake failed without resetting it.
///
/// The TLS layer has already queued the alert. Dropping the socket while the
/// client's first application frame is still unread makes the OS send a RST,
/// and on Windows a RST discards the alert the client had not read yet, so
/// the client sees "connection reset" instead of the certificate error.
/// Half-close and drain briefly so the alert arrives intact.
async fn linger_close(mut tcp: tokio::net::TcpStream) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let _ = tcp.shutdown().await;
    let mut buf = [0u8; 4096];
    let _ = tokio::time::timeout(Duration::from_secs(1), async {
        while matches!(tcp.read(&mut buf).await, Ok(n) if n > 0) {}
    })
    .await;
}

struct DemandGuard {
    shared: Arc<Shared>,
    id: u64,
}

impl Drop for DemandGuard {
    fn drop(&mut self) {
        self.shared.set_demand(self.id, None);
    }
}

/// Drive one authenticated connection.
pub async fn run_session<S>(
    stream: S,
    shared: Arc<Shared>,
    peer: &str,
    viewer: Viewer,
) -> Result<(), CodecError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut rd, mut wr) = tokio::io::split(stream);

    let hello = match tokio::time::timeout(HELLO_TIMEOUT, read_client_msg(&mut rd)).await {
        Ok(r) => r?,
        Err(_) => return Ok(()),
    };
    match hello {
        ClientMsg::Hello {
            protocol_version,
            client_name,
        } => {
            if protocol_version != PROTOCOL_VERSION {
                let msg = ServerMsg::Error {
                    code: error_code::PROTOCOL_MISMATCH,
                    message: format!(
                        "agent speaks protocol {PROTOCOL_VERSION}, client sent {protocol_version}"
                    ),
                };
                send(&mut wr, &codec::encode_server(&msg)?).await?;
                return Ok(());
            }
            let mut name = client_name;
            truncate_at_char(&mut name, 64);
            conn_info!("{peer}: client {name:?} connected");
        }
        _ => {
            let msg = ServerMsg::Error {
                code: error_code::BAD_REQUEST,
                message: "expected Hello".into(),
            };
            send(&mut wr, &codec::encode_server(&msg)?).await?;
            return Ok(());
        }
    }
    let mut host_info = shared.info.lock().clone();
    // Read for every session: a failed update may not restart the agent.
    host_info.update = shared.updates.get().map(|u| u.describe());
    host_info.restart = shared.restarter.get().map(|r| r.describe());
    if let Some(&listen) = shared.listen.get() {
        // Read for every session too: addresses change while the agent runs.
        let own = tokio::task::spawn_blocking(move || find::own_addresses(listen));
        host_info.addresses = own.await.unwrap_or_default();
    }
    let welcome = ServerMsg::Welcome {
        protocol_version: PROTOCOL_VERSION,
        host_info,
        allow_actions: shared.allow_actions,
    };
    send(&mut wr, &codec::encode_server(&welcome)?).await?;

    let id = shared.next_session.fetch_add(1, Ordering::Relaxed);
    let _guard = DemandGuard {
        shared: shared.clone(),
        id,
    };
    let mut summary_rx = shared.summary_tx.subscribe();
    let mut detail_rx = shared.detail_tx.subscribe();
    summary_rx.mark_unchanged();
    detail_rx.mark_unchanged();

    let mut mode: Option<SubscriptionMode> = None;
    let mut detail_interval = Duration::from_millis(1000);
    let mut last_detail_sent: Option<Instant> = None;
    let mut scan = None;
    let mut incoming: Option<crate::update::Incoming> = None;
    let mut restarting: Option<Instant> = None;
    let mut last_client_msg = Instant::now();
    let mut silence_check = tokio::time::interval(Duration::from_secs(5));

    // Reading is not cancel-safe across select! iterations, so it runs in its
    // own task and hands complete messages over a channel.
    let (msg_tx, mut msg_rx) = tokio::sync::mpsc::channel::<Result<ClientMsg, CodecError>>(16);
    let reader = tokio::spawn(async move {
        loop {
            let r = read_client_msg(&mut rd).await;
            let end = r.is_err();
            if msg_tx.send(r).await.is_err() || end {
                break;
            }
        }
    });
    let _reader_abort = AbortOnDrop(reader);

    loop {
        tokio::select! {
            msg = msg_rx.recv() => {
                let Some(msg) = msg else { return Ok(()) };
                let msg = msg?;
                last_client_msg = Instant::now();
                match msg {
                    ClientMsg::Hello { .. } => {}
                    ClientMsg::Ping(n) => send(&mut wr, &codec::encode_server(&ServerMsg::Pong(n))?).await?,
                    ClientMsg::RequestHistory { max_samples } => {
                        let samples = shared.history(max_samples as usize);
                        send(&mut wr, &encode_history_bounded(samples)?).await?;
                    }
                    ClientMsg::SetSubscription { mode: m, interval_ms } => {
                        let ms = clamp_interval_ms(interval_ms);
                        detail_interval = Duration::from_millis(ms as u64);
                        mode = Some(m);
                        match m {
                            SubscriptionMode::Detail => {
                                last_detail_sent = None;
                                shared.set_demand(id, Some(ms));
                                // Send the newest detail frame immediately if fresh.
                                detail_rx.mark_changed();
                            }
                            SubscriptionMode::Overview => {
                                shared.set_demand(id, None);
                                summary_rx.mark_changed();
                            }
                        }
                    }
                    ClientMsg::InspectProcess { pid, start_time_unix } => {
                        // Read-only, like Detail. Never block the sampler, pings or frame delivery.
                        if scan.is_some() {
                            let busy = ServerMsg::ProcessInspection(Err("An inspection is already running".into()));
                            send(&mut wr, &codec::encode_server(&busy)?).await?;
                        } else {
                            scan = Some(tokio::task::spawn_blocking(move ||
                                flanager_collect::inspect_process(pid, start_time_unix)));
                        }
                    }
                    ClientMsg::KillProcess { pid, start_time_unix, force } => {
                        let reply = if !shared.allow_actions {
                            ServerMsg::ActionResult {
                                ok: false,
                                message: "process actions are disabled on this agent (allow_actions = false)".into(),
                            }
                        } else {
                            info!("{peer}: kill request pid={pid} force={force}");
                            let r = tokio::task::spawn_blocking(move || kill_process(pid, start_time_unix, force))
                                .await
                                .unwrap_or_else(|e| Err(format!("internal error: {e}")));
                            match r {
                                Ok(message) => ServerMsg::ActionResult { ok: true, message },
                                Err(message) => ServerMsg::ActionResult { ok: false, message },
                            }
                        };
                        send(&mut wr, &codec::encode_server(&reply)?).await?;
                    }
                    ClientMsg::RestartAgent => {
                        let result = match shared.restarter.get().cloned() {
                            Some(r) => {
                                let viewer = viewer.clone();
                                tokio::task::spawn_blocking(move || r.request(&viewer))
                                    .await
                                    .unwrap_or_else(|e| Err(format!("internal error: {e}")))
                            }
                            None => Err("this agent cannot restart itself".into()),
                        };
                        match &result {
                            Ok(()) => {
                                info!("{peer}: restarting with the current configuration file");
                                restarting = Some(Instant::now());
                            }
                            Err(e) => conn_info!("{peer}: restart refused: {e}"),
                        }
                        let reply = ServerMsg::ActionResult {
                            ok: result.is_ok(),
                            message: result.err().unwrap_or_else(|| "Restarting".into()),
                        };
                        send(&mut wr, &codec::encode_server(&reply)?).await?;
                    }
                    ClientMsg::UpdateBegin { manifest, signature } => {
                        // Drop a half-finished transfer first: it holds the
                        // only slot.
                        incoming = None;
                        let begun = match shared.updates.get() {
                            Some(u) => u.begin(&manifest, &signature),
                            None => Err("this agent does not accept updates".into()),
                        };
                        let reply = begun.map(|i| {
                            info!("{peer}: receiving update {}", i.version());
                            let reply = UpdateReply::Send { asset: i.asset().name.clone(), size: i.asset().size };
                            incoming = Some(i);
                            reply
                        });
                        if let Err(e) = &reply {
                            conn_info!("{peer}: update refused: {e}");
                        }
                        send(&mut wr, &codec::encode_server(&ServerMsg::Update(reply))?).await?;
                    }
                    ClientMsg::UpdateChunk(part) => {
                        // Parts still in flight after a failure have no
                        // transfer to go to and get no second answer.
                        if let Some(i) = &mut incoming
                            && let Err(e) = i.write(&part)
                        {
                            incoming = None;
                            warn!("{peer}: update failed: {e}");
                            send(&mut wr, &codec::encode_server(&ServerMsg::Update(Err(e)))?).await?;
                        }
                    }
                    ClientMsg::UpdateFinish => {
                        if let Some(i) = incoming.take() {
                            let version = i.version().clone();
                            let result = tokio::task::spawn_blocking(move || i.finish())
                                .await
                                .unwrap_or_else(|e| Err(format!("internal error: {e}")));
                            match &result {
                                Ok(()) => info!("{peer}: installing update {version}"),
                                Err(e) => warn!("{peer}: update to {version} failed: {e}"),
                            }
                            let reply = result.map(|()| UpdateReply::Installing);
                            send(&mut wr, &codec::encode_server(&ServerMsg::Update(reply))?).await?;
                        }
                    }
                }
            }
            result = async { scan.as_mut().unwrap().await }, if scan.is_some() => {
                scan = None;
                let reply = ServerMsg::ProcessInspection(result.unwrap_or_else(|_| Err("Inspection failed".into())));
                send(&mut wr, &codec::encode_server(&reply)?).await?;
            }
            changed = summary_rx.changed() => {
                if changed.is_err() { return Ok(()); }
                if mode == Some(SubscriptionMode::Overview) {
                    let frame = summary_rx.borrow_and_update().clone();
                    if let Some(f) = frame {
                        send(&mut wr, &f.bytes).await?;
                    }
                } else {
                    summary_rx.borrow_and_update();
                }
            }
            changed = detail_rx.changed() => {
                if changed.is_err() { return Ok(()); }
                let frame = detail_rx.borrow_and_update().clone();
                if mode == Some(SubscriptionMode::Detail)
                    && let Some(f) = frame
                    && f.at.elapsed() < detail_interval + Duration::from_secs(1)
                {
                    let due = last_detail_sent.is_none_or(|t| {
                        t.elapsed() + Duration::from_millis(50) >= detail_interval
                    });
                    if due {
                        last_detail_sent = Some(Instant::now());
                        send(&mut wr, &f.bytes).await?;
                    }
                }
            }
            _ = silence_check.tick() => {
                if last_client_msg.elapsed() > CLIENT_SILENCE_LIMIT {
                    info!("{peer}: no messages for {}s, closing", CLIENT_SILENCE_LIMIT.as_secs());
                    return Ok(());
                }
                if restarting.is_some_and(|t| t.elapsed() > RESTART_LIMIT) {
                    restarting = None;
                    let message = format!(
                        "the agent was not restarted and runs with its old settings. See {}",
                        crate::service::RESTART_LOG
                    );
                    warn!("{peer}: {message}");
                    let reply = ServerMsg::ActionResult { ok: false, message };
                    send(&mut wr, &codec::encode_server(&reply)?).await?;
                }
                if let Some(why) = incoming.as_ref().and_then(|i| i.overdue()) {
                    incoming = None;
                    warn!("{peer}: update failed: {why}");
                    send(&mut wr, &codec::encode_server(&ServerMsg::Update(Err(why)))?).await?;
                }
            }
        }
    }
}

/// Read one client message: small, never compressed.
async fn read_client_msg<R: AsyncRead + Unpin>(r: &mut R) -> Result<ClientMsg, CodecError> {
    let (flags, payload) = codec::read_frame_max(r, MAX_CLIENT_FRAME).await?;
    if flags != 0 {
        return Err(CodecError::UnknownFlags(flags));
    }
    codec::decode_payload(0, &payload)
}

/// Write one frame, giving up when the client stops reading.
async fn send<W: AsyncWrite + Unpin>(w: &mut W, frame: &[u8]) -> Result<(), CodecError> {
    match tokio::time::timeout(WRITE_TIMEOUT, codec::write_frame(w, frame)).await {
        Ok(r) => r,
        Err(_) => Err(CodecError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "client stopped reading",
        ))),
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn early_wakeups_are_not_watchdog_ticks() {
        let tick = Duration::from_millis(200);
        let started = Instant::now();
        let waiter = std::thread::spawn(move || {
            assert!(wait_tick(&AtomicBool::new(false), tick));
            started.elapsed()
        });
        while !waiter.is_finished() {
            waiter.thread().unpark();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(waiter.join().unwrap() >= tick);
    }

    #[test]
    fn watchdog_warns_then_exits_and_notices_recovery() {
        let mut dog = Watchdog::default();
        assert_eq!(dog.check(1), Watch::Fine);
        for _ in 1..WATCHDOG_WARN_TICKS {
            assert_eq!(dog.check(1), Watch::Fine);
        }
        assert_eq!(dog.check(1), Watch::Warn);
        assert_eq!(dog.check(1), Watch::Fine, "warns once");
        assert_eq!(
            dog.check(2),
            Watch::Resumed {
                checks: WATCHDOG_WARN_TICKS + 1
            }
        );
        for _ in 1..WATCHDOG_EXIT_TICKS {
            assert_ne!(dog.check(2), Watch::Exit);
        }
        assert_eq!(dog.check(2), Watch::Exit);
    }
}
