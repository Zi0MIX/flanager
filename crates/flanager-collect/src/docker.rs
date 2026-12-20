//! Minimal Docker Engine API client shared by the Linux and Windows providers.
//!
//! It speaks plain HTTP/1.1 over the Unix socket (`/var/run/docker.sock`) or
//! the named pipe (`\\.\pipe\docker_engine`) without an HTTP or async stack.
//! All requests run on one background thread that keeps a cache, so callers on
//! the sampling path ([`DockerMonitor::running_count`],
//! [`DockerMonitor::containers`], ...) only take a short lock and never wait on
//! the daemon.
//!
//! Polling:
//! - the container list (`/containers/json?all=1`) every 2 s while detail is
//!   active, otherwise every 5 s;
//! - per-container stats (`/containers/{id}/stats?stream=false&one-shot=true`)
//!   for running containers, only while detail is active
//!   ([`DockerMonitor::mark_detail_active`] was called in the last 5 s);
//! - after a failed request the daemon is treated as unreachable and probed
//!   again at most every 60 s.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use flanager_proto::types::ContainerRow;
use parking_lot::{Condvar, Mutex};
use serde_json::Value;

use crate::DockerEndpoint;

const LIST_EVERY_ACTIVE: Duration = Duration::from_secs(2);
const LIST_EVERY_IDLE: Duration = Duration::from_secs(5);
const STATS_EVERY: Duration = Duration::from_secs(2);
const DETAIL_WINDOW: Duration = Duration::from_secs(5);
const REPROBE_EVERY: Duration = Duration::from_secs(60);
#[cfg(unix)]
const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// Responses larger than this are rejected (a container list of a few
/// thousand entries is well below it).
const MAX_BODY: usize = 32 * 1024 * 1024;
/// Longest status, header or chunk-size line accepted.
const MAX_LINE: u64 = 16 * 1024;
const MAX_HEADERS: usize = 200;
/// A whole request must finish within this time, however slowly the peer
/// trickles bytes (the per-read timeout alone would allow it to drip forever).
const REQUEST_DEADLINE: Duration = Duration::from_secs(15);
/// Stats polling may keep the daemon busy for at most this fraction of the
/// time: each container's stats request costs dockerd real work, and hosts
/// can run hundreds of containers.
const STATS_DUTY_DIVISOR: u32 = 10;

#[cfg(unix)]
const DEFAULT_SOCKET: &str = "/var/run/docker.sock";
#[cfg(windows)]
const DEFAULT_PIPE: &str = r"\\.\pipe\docker_engine";

/// A resolved local transport to the Docker Engine API.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Transport {
    #[cfg(unix)]
    Unix(PathBuf),
    #[cfg(windows)]
    Pipe(PathBuf),
}

trait Stream: Read + Write + Send {}
impl<T: Read + Write + Send> Stream for T {}

impl Transport {
    fn resolve(endpoint: &DockerEndpoint) -> Option<Self> {
        let t = match endpoint {
            DockerEndpoint::Disabled => return None,
            DockerEndpoint::Default => Self::platform_default(),
            DockerEndpoint::Custom(s) => Self::parse_custom(s)?,
        };
        t.exists().then_some(t)
    }

    #[cfg(unix)]
    fn platform_default() -> Self {
        Transport::Unix(PathBuf::from(DEFAULT_SOCKET))
    }

    #[cfg(windows)]
    fn platform_default() -> Self {
        Transport::Pipe(PathBuf::from(DEFAULT_PIPE))
    }

    /// Accepts a bare path or a `DOCKER_HOST`-style `unix://` / `npipe://` URL.
    fn parse_custom(s: &str) -> Option<Self> {
        let s = s.trim();
        if s.starts_with("tcp://") || s.starts_with("http://") || s.starts_with("https://") {
            tracing::warn!("docker endpoint {s:?}: only local sockets/pipes are supported");
            return None;
        }
        #[cfg(unix)]
        {
            if s.starts_with("npipe://") {
                tracing::warn!("docker endpoint {s:?}: named pipes exist only on Windows");
                return None;
            }
            let path = s.strip_prefix("unix://").unwrap_or(s);
            (!path.is_empty()).then(|| Transport::Unix(PathBuf::from(path)))
        }
        #[cfg(windows)]
        {
            if s.starts_with("unix://") {
                tracing::warn!("docker endpoint {s:?}: Unix sockets are not supported on Windows");
                return None;
            }
            // DOCKER_HOST form: npipe:////./pipe/docker_engine
            let path = s
                .strip_prefix("npipe://")
                .or_else(|| s.strip_prefix("npipe:"))
                .unwrap_or(s)
                .replace('/', "\\");
            (!path.is_empty()).then(|| Transport::Pipe(PathBuf::from(path)))
        }
    }

    fn exists(&self) -> bool {
        match self {
            #[cfg(unix)]
            Transport::Unix(p) => p.exists(),
            #[cfg(windows)]
            Transport::Pipe(p) => pipe_exists(p),
        }
    }

    fn connect(&self) -> io::Result<Box<dyn Stream>> {
        match self {
            #[cfg(unix)]
            Transport::Unix(p) => {
                let s = std::os::unix::net::UnixStream::connect(p)?;
                s.set_read_timeout(Some(IO_TIMEOUT))?;
                s.set_write_timeout(Some(IO_TIMEOUT))?;
                Ok(Box::new(s))
            }
            #[cfg(windows)]
            Transport::Pipe(p) => {
                // All pipe instances can be busy for a moment; retry briefly.
                const ERROR_PIPE_BUSY: i32 = 231;
                let mut tries = 0;
                loop {
                    use std::os::windows::fs::OpenOptionsExt;
                    // The agent runs as SYSTEM. If another user created a pipe
                    // with this name (Docker not running), the identification
                    // level keeps that server from impersonating the agent.
                    const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
                    match std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .security_qos_flags(SECURITY_IDENTIFICATION)
                        .open(p)
                    {
                        Ok(f) => return Ok(Box::new(f)),
                        Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && tries < 10 => {
                            tries += 1;
                            std::thread::sleep(Duration::from_millis(50));
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
        }
    }

    /// `GET path`, returning the body on a 2xx status.
    fn get(&self, path: &str) -> io::Result<Vec<u8>> {
        let mut stream = self.connect()?;
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: docker\r\nUser-Agent: flanager\r\n\
             Accept: application/json\r\nConnection: close\r\n\r\n"
        )?;
        stream.flush()?;
        let reader = Deadline {
            inner: stream,
            until: Instant::now() + REQUEST_DEADLINE,
        };
        let (status, body) = read_response(&mut BufReader::new(reader))?;
        if (200..300).contains(&status) {
            Ok(body)
        } else {
            Err(io::Error::other(format!("GET {path}: HTTP {status}")))
        }
    }

    fn get_json(&self, path: &str) -> io::Result<Value> {
        let body = self.get(path)?;
        serde_json::from_slice(&body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
}

/// Named pipes cannot be probed with `metadata` without consuming an
/// instance, so look for the name in the pipe namespace listing instead.
#[cfg(windows)]
fn pipe_exists(path: &std::path::Path) -> bool {
    let s = path.to_string_lossy();
    let lower = s.to_ascii_lowercase();
    let Some(name) = lower.strip_prefix(r"\\.\pipe\") else {
        return path.exists();
    };
    match std::fs::read_dir(r"\\.\pipe\") {
        Ok(entries) => entries
            .flatten()
            .any(|e| e.file_name().to_string_lossy().eq_ignore_ascii_case(name)),
        Err(_) => false,
    }
}

/// A reader that fails once its deadline has passed.
struct Deadline<R> {
    inner: R,
    until: Instant,
}

impl<R: Read> Read for Deadline<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if Instant::now() > self.until {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "docker response took too long",
            ));
        }
        self.inner.read(buf)
    }
}

/// `read_line` with a length cap: an endless line must not grow memory.
fn read_line_capped<R: BufRead>(r: &mut R, line: &mut String) -> io::Result<usize> {
    let n = r.by_ref().take(MAX_LINE).read_line(line)?;
    if n as u64 >= MAX_LINE && !line.ends_with('\n') {
        return Err(bad_data("line too long"));
    }
    Ok(n)
}

fn bad_data(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

/// Parse an HTTP/1.1 response: status line, headers, then a body delimited by
/// `Content-Length`, chunked transfer-encoding, or connection close.
fn read_response<R: BufRead>(r: &mut R) -> io::Result<(u16, Vec<u8>)> {
    let mut line = String::new();
    read_line_capped(r, &mut line)?;
    let status: u16 = line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| bad_data(format!("bad status line {:?}", line.trim_end())))?;

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for i in 0.. {
        if i > MAX_HEADERS {
            return Err(bad_data("too many headers"));
        }
        line.clear();
        if read_line_capped(r, &mut line)? == 0 {
            return Err(bad_data("eof in headers"));
        }
        let h = line.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            let v = v.trim();
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.parse().ok();
            } else if k.eq_ignore_ascii_case("transfer-encoding") {
                chunked = v.to_ascii_lowercase().contains("chunked");
            }
        }
    }

    let mut body = Vec::new();
    if chunked {
        loop {
            line.clear();
            if read_line_capped(r, &mut line)? == 0 {
                return Err(bad_data("eof in chunk size"));
            }
            let size_str = line.trim().split(';').next().unwrap_or("");
            let size = usize::from_str_radix(size_str, 16)
                .map_err(|_| bad_data(format!("bad chunk size {size_str:?}")))?;
            if size == 0 {
                // Optional trailers, then the final CRLF.
                loop {
                    line.clear();
                    if read_line_capped(r, &mut line)? == 0 || line.trim_end().is_empty() {
                        break;
                    }
                }
                break;
            }
            let start = body.len();
            let end = start
                .checked_add(size)
                .filter(|e| *e <= MAX_BODY)
                .ok_or_else(|| bad_data("response too large"))?;
            body.resize(end, 0);
            r.read_exact(&mut body[start..])?;
            line.clear();
            read_line_capped(r, &mut line)?; // CRLF after the chunk data
        }
    } else if let Some(n) = content_length {
        if n > MAX_BODY {
            return Err(bad_data("response too large"));
        }
        body.resize(n, 0);
        r.read_exact(&mut body)?;
    } else {
        r.take(MAX_BODY as u64 + 1).read_to_end(&mut body)?;
        if body.len() > MAX_BODY {
            return Err(bad_data("response too large"));
        }
    }
    Ok((status, body))
}

#[derive(Debug, Clone, PartialEq)]
struct Container {
    id: String,
    name: String,
    image: String,
    state: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Stats {
    cpu_pct: f32,
    mem_used: u64,
    mem_limit: u64,
}

fn parse_container_list(v: &Value) -> Vec<Container> {
    let Some(arr) = v.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|c| {
            let id = c.get("Id")?.as_str()?.to_ascii_lowercase();
            let name = c
                .get("Names")
                .and_then(|n| n.as_array())
                .and_then(|n| n.first())
                .and_then(|n| n.as_str())
                .map(|n| n.trim_start_matches('/').to_string())
                .unwrap_or_else(|| short_id(&id).to_string());
            Some(Container {
                name,
                image: c
                    .get("Image")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                state: c
                    .get("State")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                id,
            })
        })
        .collect()
}

/// Raw counters from one `/containers/{id}/stats` response.
#[derive(Debug, Clone, Copy, PartialEq)]
struct RawStats {
    /// Cumulative CPU time in nanoseconds.
    cpu_total_ns: Option<u64>,
    mem_used: u64,
    mem_limit: u64,
}

fn parse_stats(v: &Value, windows_daemon: bool) -> RawStats {
    let u = |p: &str| v.pointer(p).and_then(Value::as_u64);
    // Windows daemons report CPU time in 100 ns units.
    let cpu_total_ns = u("/cpu_stats/cpu_usage/total_usage").map(|t| {
        if windows_daemon {
            t.saturating_mul(100)
        } else {
            t
        }
    });
    let (mem_used, mem_limit) = if let Some(ws) = u("/memory_stats/privateworkingset") {
        (ws, u("/memory_stats/limit").unwrap_or(0))
    } else {
        // Same as `docker stats`: usage minus inactive page cache
        // (cgroup v2 `inactive_file`, v1 `total_inactive_file`).
        let usage = u("/memory_stats/usage").unwrap_or(0);
        let inactive = u("/memory_stats/stats/inactive_file")
            .or_else(|| u("/memory_stats/stats/total_inactive_file"))
            .unwrap_or(0);
        (
            usage.saturating_sub(inactive),
            u("/memory_stats/limit").unwrap_or(0),
        )
    };
    RawStats {
        cpu_total_ns,
        mem_used,
        mem_limit,
    }
}

fn short_id(id: &str) -> &str {
    &id[..id.len().min(12)]
}

#[derive(Default)]
struct State {
    stop: bool,
    /// Detail is active until this instant.
    detail_until: Option<Instant>,
    /// Set by `mark_detail_active` when detail goes from idle to active.
    kick: bool,
    running: Option<u32>,
    containers: Vec<Container>,
    stats: HashMap<String, Stats>,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

/// Background Docker poller with a non-blocking cache.
pub struct DockerMonitor {
    shared: Arc<Shared>,
}

impl DockerMonitor {
    /// None when disabled or the endpoint does not exist.
    pub fn start(endpoint: &DockerEndpoint) -> Option<Self> {
        let transport = Transport::resolve(endpoint)?;
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            wake: Condvar::new(),
        });
        let worker_shared = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("flanager-docker".into())
            .spawn(move || Worker::new(transport, worker_shared).run())
            .map_err(|e| tracing::warn!("docker: cannot start poller thread: {e}"))
            .ok()?;
        Some(Self { shared })
    }

    /// None until the first successful poll / when daemon unreachable.
    pub fn running_count(&self) -> Option<u32> {
        self.shared.state.lock().running
    }

    /// Stats wanted for the next ~5 s.
    pub fn mark_detail_active(&self) {
        let now = Instant::now();
        let mut st = self.shared.state.lock();
        let was_active = st.detail_until.is_some_and(|t| t > now);
        st.detail_until = Some(now + DETAIL_WINDOW);
        if !was_active {
            st.kick = true;
            self.shared.wake.notify_one();
        }
    }

    /// All containers (running and stopped) from the last list, with the
    /// latest stats for running ones (zero until stats arrive).
    pub fn containers(&self) -> Vec<ContainerRow> {
        let st = self.shared.state.lock();
        let mut rows: Vec<ContainerRow> = st
            .containers
            .iter()
            .map(|c| {
                let s = st.stats.get(&c.id).copied().unwrap_or_default();
                ContainerRow {
                    id_short: short_id(&c.id).to_string(),
                    name: c.name.clone(),
                    image: c.image.clone(),
                    state: c.state.clone(),
                    cpu_pct: s.cpu_pct,
                    mem_used_bytes: s.mem_used,
                    mem_limit_bytes: s.mem_limit,
                }
            })
            .collect();
        rows.sort_by(|a, b| a.name.cmp(&b.name));
        rows
    }

    /// Accepts full or short id.
    pub fn name_for_id(&self, id_prefix: &str) -> Option<String> {
        let p = id_prefix.trim().to_ascii_lowercase();
        if p.is_empty() {
            return None;
        }
        self.shared
            .state
            .lock()
            .containers
            .iter()
            .find(|c| c.id.starts_with(&p))
            .map(|c| c.name.clone())
    }

    /// Short (12-char) id -> name for every known container, for joining many
    /// rows under one lock.
    pub fn names_by_short_id(&self) -> HashMap<String, String> {
        self.shared
            .state
            .lock()
            .containers
            .iter()
            .map(|c| (short_id(&c.id).to_string(), c.name.clone()))
            .collect()
    }
}

impl Drop for DockerMonitor {
    fn drop(&mut self) {
        // The worker exits at its next wake-up; it is not joined because a
        // request in flight may take up to the I/O timeout.
        self.shared.state.lock().stop = true;
        self.shared.wake.notify_one();
    }
}

struct Worker {
    transport: Transport,
    shared: Arc<Shared>,
    windows_daemon: bool,
    reachable: bool,
    next_list: Instant,
    next_stats: Instant,
    /// Previous cumulative CPU time per container id.
    prev_cpu: HashMap<String, (u64, Instant)>,
}

impl Worker {
    fn new(transport: Transport, shared: Arc<Shared>) -> Self {
        let now = Instant::now();
        Self {
            transport,
            shared,
            windows_daemon: cfg!(windows),
            reachable: false,
            next_list: now,
            next_stats: now,
            prev_cpu: HashMap::new(),
        }
    }

    fn run(mut self) {
        loop {
            let now = Instant::now();
            let (active, kick) = {
                let mut st = self.shared.state.lock();
                if st.stop {
                    return;
                }
                let kick = std::mem::take(&mut st.kick);
                (st.detail_until.is_some_and(|t| t > now), kick)
            };
            if kick && self.reachable {
                self.next_list = now;
                self.next_stats = now;
            }

            if now >= self.next_list {
                self.poll_list(active);
            }
            if self.reachable && active && Instant::now() >= self.next_stats {
                let started = Instant::now();
                self.poll_stats();
                let took = started.elapsed();
                self.next_stats = Instant::now() + STATS_EVERY.max(took * STATS_DUTY_DIVISOR);
            }
            if !active && !self.prev_cpu.is_empty() {
                self.prev_cpu.clear();
                self.shared.state.lock().stats.clear();
            }

            let mut deadline = self.next_list;
            if self.reachable && active {
                deadline = deadline.min(self.next_stats);
            }
            let mut st = self.shared.state.lock();
            if !st.stop && !st.kick {
                self.shared.wake.wait_until(&mut st, deadline);
            }
        }
    }

    fn poll_list(&mut self, active: bool) {
        if !self.reachable {
            // (Re)probe: learn the daemon OS for the stats CPU units.
            match self.transport.get_json("/version") {
                Ok(v) => {
                    self.windows_daemon = v.get("Os").and_then(Value::as_str) == Some("windows");
                }
                Err(e) => return self.mark_unreachable(&e),
            }
        }
        match self.transport.get_json("/containers/json?all=1") {
            Ok(v) => {
                if !self.reachable {
                    tracing::info!("docker: connected to {:?}", self.transport);
                }
                self.reachable = true;
                let list = parse_container_list(&v);
                let running = list.iter().filter(|c| c.state == "running").count() as u32;
                let live = |id: &String| list.iter().any(|c| &c.id == id && c.state == "running");
                self.prev_cpu.retain(|id, _| live(id));
                let mut st = self.shared.state.lock();
                st.running = Some(running);
                st.stats.retain(|id, _| live(id));
                st.containers = list;
                drop(st);
                self.next_list = Instant::now()
                    + if active {
                        LIST_EVERY_ACTIVE
                    } else {
                        LIST_EVERY_IDLE
                    };
            }
            Err(e) => self.mark_unreachable(&e),
        }
    }

    fn mark_unreachable(&mut self, e: &io::Error) {
        if self.reachable {
            tracing::info!("docker: daemon unreachable ({e}); retrying every 60 s");
        } else {
            tracing::debug!("docker: probe failed ({e}); retrying in 60 s");
        }
        self.reachable = false;
        self.prev_cpu.clear();
        let mut st = self.shared.state.lock();
        st.running = None;
        st.containers.clear();
        st.stats.clear();
        self.next_list = Instant::now() + REPROBE_EVERY;
    }

    fn poll_stats(&mut self) {
        let ids: Vec<String> = self
            .shared
            .state
            .lock()
            .containers
            .iter()
            .filter(|c| c.state == "running")
            .map(|c| c.id.clone())
            .collect();
        let mut fresh = HashMap::with_capacity(ids.len());
        for id in ids {
            let path = format!("/containers/{id}/stats?stream=false&one-shot=true");
            let v = match self.transport.get_json(&path) {
                Ok(v) => v,
                Err(e) => {
                    // The container may have just stopped; skip it.
                    tracing::debug!("docker: stats for {}: {e}", short_id(&id));
                    continue;
                }
            };
            let now = Instant::now();
            let raw = parse_stats(&v, self.windows_daemon);
            let mut cpu_pct = 0.0;
            if let Some(total) = raw.cpu_total_ns {
                if let Some((prev, at)) = self.prev_cpu.get(&id) {
                    let wall = now.duration_since(*at).as_nanos() as f64;
                    if wall > 0.0 {
                        cpu_pct = (total.saturating_sub(*prev) as f64 / wall * 100.0) as f32;
                    }
                }
                self.prev_cpu.insert(id.clone(), (total, now));
            }
            fresh.insert(
                id,
                Stats {
                    cpu_pct: cpu_pct.max(0.0),
                    mem_used: raw.mem_used,
                    mem_limit: raw.mem_limit,
                },
            );
        }
        self.prev_cpu.retain(|id, _| fresh.contains_key(id));
        self.shared.state.lock().stats = fresh;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn content_length_body() {
        let raw =
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n[]";
        let (status, body) = read_response(&mut Cursor::new(&raw[..])).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"[]");
    }

    #[test]
    fn chunked_body_with_extension_and_trailer() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                    4\r\n{\"a\"\r\nA;ext=1\r\n:1234567}\n\r\n0\r\nX-Trailer: y\r\n\r\n";
        let (status, body) = read_response(&mut Cursor::new(&raw[..])).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"{\"a\":1234567}\n");
    }

    #[test]
    fn hostile_responses_fail_cleanly() {
        // Chunk size that overflows usize arithmetic.
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                    1\r\na\r\nffffffffffffffff\r\nabc";
        assert!(read_response(&mut Cursor::new(&raw[..])).is_err());
        // An endless header line.
        let mut raw = b"HTTP/1.1 200 OK\r\nX: ".to_vec();
        raw.extend(std::iter::repeat_n(b'a', 1 << 20));
        assert!(read_response(&mut Cursor::new(&raw[..])).is_err());
        // An endless status line.
        let raw = vec![b'H'; 1 << 20];
        assert!(read_response(&mut Cursor::new(&raw[..])).is_err());
        // Endless headers.
        let mut raw = b"HTTP/1.1 200 OK\r\n".to_vec();
        for _ in 0..10_000 {
            raw.extend_from_slice(b"X-A: b\r\n");
        }
        assert!(read_response(&mut Cursor::new(&raw[..])).is_err());
        // Content-Length beyond the cap is refused before allocating.
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 99999999999\r\n\r\n";
        assert!(read_response(&mut Cursor::new(&raw[..])).is_err());
    }

    #[test]
    fn deadline_reader_stops() {
        let mut r = Deadline {
            inner: Cursor::new(vec![1u8; 10]),
            until: Instant::now() - Duration::from_secs(1),
        };
        let mut buf = [0u8; 4];
        assert_eq!(
            r.read(&mut buf).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[test]
    fn body_until_close_and_error_status() {
        let raw = b"HTTP/1.0 404 Not Found\r\nServer: x\r\n\r\nnope";
        let (status, body) = read_response(&mut Cursor::new(&raw[..])).unwrap();
        assert_eq!(status, 404);
        assert_eq!(body, b"nope");
    }

    #[test]
    fn rejects_garbage() {
        assert!(read_response(&mut Cursor::new(&b"garbage\r\n\r\n"[..])).is_err());
        let bad_chunk = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n";
        assert!(read_response(&mut Cursor::new(&bad_chunk[..])).is_err());
    }

    #[test]
    fn parses_container_list() {
        let v: Value = serde_json::from_str(
            r#"[{"Id":"ABCDEF0123456789aaaa","Names":["/web"],"Image":"nginx:1","State":"running"},
                {"Id":"1111222233334444","Names":[],"Image":"alpine","State":"exited"},
                {"Names":["/broken"]}]"#,
        )
        .unwrap();
        let list = parse_container_list(&v);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "abcdef0123456789aaaa");
        assert_eq!(list[0].name, "web");
        assert_eq!(list[0].state, "running");
        assert_eq!(list[1].name, "111122223333");
    }

    #[test]
    fn parses_linux_and_windows_stats() {
        let linux: Value = serde_json::from_str(
            r#"{"cpu_stats":{"cpu_usage":{"total_usage":5000}},
                "memory_stats":{"usage":1000,"limit":4000,"stats":{"inactive_file":300}}}"#,
        )
        .unwrap();
        assert_eq!(
            parse_stats(&linux, false),
            RawStats {
                cpu_total_ns: Some(5000),
                mem_used: 700,
                mem_limit: 4000
            }
        );
        let windows: Value = serde_json::from_str(
            r#"{"cpu_stats":{"cpu_usage":{"total_usage":7}},
                "memory_stats":{"privateworkingset":123,"commitbytes":999}}"#,
        )
        .unwrap();
        assert_eq!(
            parse_stats(&windows, true),
            RawStats {
                cpu_total_ns: Some(700),
                mem_used: 123,
                mem_limit: 0
            }
        );
    }

    #[test]
    fn endpoint_resolution() {
        assert_eq!(Transport::resolve(&DockerEndpoint::Disabled), None);
        assert!(Transport::parse_custom("tcp://1.2.3.4:2375").is_none());
        assert!(
            Transport::resolve(&DockerEndpoint::Custom("/definitely/not/here.sock".into()))
                .is_none()
        );
        #[cfg(unix)]
        assert_eq!(
            Transport::parse_custom("unix:///run/user/1000/docker.sock"),
            Some(Transport::Unix("/run/user/1000/docker.sock".into()))
        );
        #[cfg(windows)]
        assert_eq!(
            Transport::parse_custom("npipe:////./pipe/docker_engine"),
            Some(Transport::Pipe(r"\\.\pipe\docker_engine".into()))
        );
    }

    /// End to end against a fake daemon on a Unix socket: chunked list,
    /// stats while detail is active, name lookup by short/full id.
    #[cfg(unix)]
    #[test]
    fn monitor_against_fake_daemon() {
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicU64, Ordering};

        let dir = std::env::temp_dir().join(format!("flanager-docker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("docker.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let id = format!("{}{}", "0123456789ab", "f".repeat(52));
        let list = format!(
            r#"[{{"Id":"{id}","Names":["/probe"],"Image":"alpine","State":"running"}},
                {{"Id":"{}","Names":["/old"],"Image":"x","State":"exited"}}]"#,
            "e".repeat(64)
        );
        let cpu = Arc::new(AtomicU64::new(0));
        let cpu_srv = Arc::clone(&cpu);
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut conn) = conn else { break };
                let mut req = Vec::new();
                let mut buf = [0u8; 1024];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match conn.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                }
                let req = String::from_utf8_lossy(&req);
                let path = req.split_whitespace().nth(1).unwrap_or("").to_string();
                let resp = if path == "/version" {
                    let b = r#"{"Os":"linux"}"#;
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{b}", b.len())
                } else if path.starts_with("/containers/json") {
                    let (a, b) = list.split_at(10);
                    format!(
                        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                         {:x}\r\n{a}\r\n{:x}\r\n{b}\r\n0\r\n\r\n",
                        a.len(),
                        b.len()
                    )
                } else if path.contains("/stats") {
                    // 1 s of CPU per request: shows up as a large busy value.
                    let t = cpu_srv.fetch_add(1_000_000_000, Ordering::SeqCst);
                    let b = format!(
                        r#"{{"cpu_stats":{{"cpu_usage":{{"total_usage":{t}}}}},
                            "memory_stats":{{"usage":2048,"limit":8192,"stats":{{"inactive_file":1024}}}}}}"#
                    );
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{b}", b.len())
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_string()
                };
                let _ = conn.write_all(resp.as_bytes());
            }
        });

        let m = DockerMonitor::start(&DockerEndpoint::Custom(format!(
            "unix://{}",
            sock.display()
        )))
        .expect("socket exists");
        let deadline = Instant::now() + Duration::from_secs(5);
        while m.running_count().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(m.running_count(), Some(1));
        assert_eq!(m.name_for_id("0123456789ab").as_deref(), Some("probe"));
        assert_eq!(m.name_for_id(&id.to_uppercase()).as_deref(), Some("probe"));
        assert_eq!(m.name_for_id("eeee").as_deref(), Some("old"));
        assert_eq!(m.name_for_id("9999"), None);
        assert_eq!(m.names_by_short_id()["0123456789ab"], "probe");

        // Stats arrive only while detail is active; CPU needs two polls.
        m.mark_detail_active();
        let deadline = Instant::now() + Duration::from_secs(8);
        let probe = loop {
            let rows = m.containers();
            let p = rows.iter().find(|c| c.name == "probe").cloned().unwrap();
            if p.cpu_pct > 0.0 || Instant::now() > deadline {
                break p;
            }
            m.mark_detail_active();
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(probe.id_short, "0123456789ab");
        assert_eq!(probe.state, "running");
        assert_eq!(probe.mem_used_bytes, 1024);
        assert_eq!(probe.mem_limit_bytes, 8192);
        assert!(probe.cpu_pct > 0.0, "{probe:?}");
        drop(m);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An endpoint that exists but does not speak HTTP is treated as
    /// unreachable: the count stays unknown rather than zero.
    #[cfg(unix)]
    #[test]
    fn unreachable_daemon_reports_none() {
        let dir = std::env::temp_dir().join(format!("flanager-docker-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let not_a_socket = dir.join("docker.sock");
        std::fs::write(&not_a_socket, b"").unwrap();
        let m = DockerMonitor::start(&DockerEndpoint::Custom(not_a_socket.display().to_string()))
            .expect("path exists");
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(m.running_count(), None);
        assert!(m.containers().is_empty());
        drop(m);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_endpoint_does_not_start() {
        assert!(
            DockerMonitor::start(&DockerEndpoint::Custom("/nonexistent/docker.sock".into()))
                .is_none()
        );
        assert!(DockerMonitor::start(&DockerEndpoint::Disabled).is_none());
    }
}
