//! One isolated PawnIO worker publishes a 1 Hz cache. Polling the cache
//! never waits for hardware.
mod pawnio;
mod shared;
pub use shared::SensorService;

use flanager_proto::{HostDetail, HostSummary, PawnIoStats, RyzenStats};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use crate::device::{HOLD, helpers_enabled};
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows::Win32::System::Threading::{CREATE_NO_WINDOW, CreateMutexW};
use windows::core::w;

const TICK: Duration = Duration::from_secs(1);
const STALE: Duration = Duration::from_secs(4);
const RETRY: Duration = Duration::from_secs(15);
/// A reader that says nothing for this long is ended.
const SILENT: Duration = Duration::from_secs(12);

fn elevated() -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let mut token = HANDLE::default();
    let mut elevation = TOKEN_ELEVATION::default();
    let mut len = 0;
    // SAFETY: query our own token into a fixed-size TOKEN_ELEVATION and
    // release the handle on both success and failure.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let result = GetTokenInformation(
            token,
            TokenElevation,
            Some(std::ptr::addr_of_mut!(elevation).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        );
        let _ = CloseHandle(token);
        result.is_ok() && elevation.TokenIsElevated != 0
    }
}

/// Used by the Windows service when sizing its job object.
pub fn installed() -> bool {
    pawnio::installed()
}

fn verified(path: &std::path::Path, expected: &str) -> Option<Vec<u8>> {
    use ring::digest::{SHA256, digest};
    let bytes = std::fs::read(path).ok()?;
    let hash = digest(&SHA256, &bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    (hash == expected).then_some(bytes)
}

#[derive(Default, Serialize, Deserialize)]
struct Snapshot {
    #[serde(flatten)]
    data: RyzenStats,
    pawnio: PawnIoStats,
}

type Sample = Result<Snapshot, String>;

/// CLI worker. EOF on the parent-owned pipe also handles abrupt parent exit.
pub fn worker(once: bool) -> Result<(), String> {
    if once && let Some(mut cache) = shared::read() {
        let start = Instant::now();
        // Give a newly started worker a second observation for energy rates.
        let mut first = None;
        while start.elapsed() < Duration::from_secs(12) {
            if cache.id != 0 {
                let value = cache.sample.as_ref().map_err(Clone::clone)?;
                if value.pawnio.package_watts.is_some()
                    || cache.id != *first.get_or_insert(cache.id)
                {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(200));
            cache = shared::read().ok_or("sensor service stopped")?;
        }
        let value = cache.sample.as_ref().map_err(Clone::clone)?;
        eprintln!("Local sensor service, sample {}", cache.id);
        println!(
            "{}",
            serde_json::to_string(&Result::<_, String>::Ok(value)).map_err(|e| e.to_string())?
        );
        return Ok(());
    }
    // A service and a desktop can coexist. Only one Flanager process may
    // poll the same CPU. The OS closes the handle when this worker exits.
    // SAFETY: NUL-terminated fixed name, default security, no ownership.
    unsafe {
        let _handle = CreateMutexW(None, false, w!("Global\\Flanager.Ryzen.Reader"))
            .map_err(|_| "cannot open Ryzen reader lock. Check for another Flanager instance")?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return Err("another Flanager instance is already reading Ryzen sensors".into());
        }
    }
    let mut reader = pawnio::Reader::open()?;
    let mut sample = reader.sample();
    // The energy counters need two samples to produce a rate.
    if once && sample.is_ok() {
        std::thread::sleep(TICK);
        sample = reader.sample();
    }
    let (tx, rx) = mpsc::channel::<()>();
    if !once {
        std::thread::spawn(move || {
            let _ = std::io::stdin().read_exact(&mut [0]);
            drop(tx);
        });
    }
    loop {
        let mut out = std::io::stdout().lock();
        serde_json::to_writer(&mut out, &sample).map_err(|e| e.to_string())?;
        out.write_all(b"\n")
            .and_then(|_| out.flush())
            .map_err(|e| e.to_string())?;
        if once {
            return sample.map(|_| ());
        }
        drop(out);
        if rx.recv_timeout(TICK) != Err(mpsc::RecvTimeoutError::Timeout) {
            return Ok(());
        }
        sample = reader.sample();
    }
}

struct Cached {
    at: Instant,
    sample: Sample,
    id: u64,
}

impl Cached {
    fn new(reason: String) -> Self {
        Self {
            at: Instant::now(),
            sample: Err(reason),
            id: 0,
        }
    }

    /// Whether this is a real reading, new enough to stay on screen while
    /// its source is being restarted.
    fn holds(&self) -> bool {
        self.sample.is_ok() && self.at.elapsed() < HOLD
    }
}

pub(super) struct Monitor {
    child: Option<Child>,
    started: Instant,
    from_service: bool,
    retry_at: Option<Instant>,
    latest: Arc<Mutex<Cached>>,
}

impl Drop for Monitor {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            // Let the worker release the reader mutex before another launch.
            drop(child.stdin.take());
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            let _ = child.kill();
            let _ = child.try_wait();
        }
    }
}

impl Monitor {
    pub fn start() -> Option<Self> {
        if cfg!(test) || !installed() {
            return None;
        }
        if let Some(cache) = shared::read() {
            return Some(Self {
                child: None,
                started: Instant::now(),
                from_service: true,
                retry_at: None,
                latest: Arc::new(Mutex::new(cache)),
            });
        }
        helpers_enabled().then(|| Self::spawn().unwrap_or_else(Self::failed_start))
    }

    fn failed_start(error: std::io::Error) -> Self {
        Self {
            from_service: false,
            child: None,
            started: Instant::now(),
            retry_at: elevated().then(|| Instant::now() + RETRY),
            latest: Arc::new(Mutex::new(Cached::new(format!(
                "cannot start reader: {error}"
            )))),
        }
    }

    fn retry(&mut self, now: Instant, spawn: impl FnOnce() -> std::io::Result<Self>) {
        if self.retry_at.is_some_and(|at| now >= at) {
            let old = std::mem::replace(self, spawn().unwrap_or_else(Self::failed_start));
            // The last readings stay until the new reader has its first.
            let mut old = old.latest.lock();
            let mut new = self.latest.lock();
            if old.holds() && new.sample.is_err() {
                std::mem::swap(&mut *old, &mut *new);
            }
        }
    }

    fn spawn() -> std::io::Result<Self> {
        let mut child = Command::new(std::env::current_exe()?)
            .arg("ryzen-worker")
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdout = child.stdout.take().expect("piped Ryzen worker stdout");
        let latest = Arc::new(Mutex::new(Cached::new("starting".to_owned())));
        let target = latest.clone();
        std::thread::Builder::new()
            .name("ryzen-reader".into())
            .spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if let Ok(result) = serde_json::from_str::<Sample>(&line) {
                        let mut cache = target.lock();
                        cache.id = cache.id.wrapping_add(1).max(1);
                        cache.at = Instant::now();
                        cache.sample = result;
                    }
                }
            })?;
        Ok(Self {
            from_service: false,
            child: Some(child),
            started: Instant::now(),
            retry_at: None,
            latest,
        })
    }

    pub fn summary(&mut self, summary: &mut HostSummary) {
        if self.child.is_none() {
            if let Some(cache) = shared::read() {
                self.from_service = true;
                self.retry_at = None;
                let mut last = self.latest.lock();
                *last = cache;
                if let Ok(snapshot) = &last.sample {
                    summary.cpu_temp_c = snapshot.data.temperature_c;
                    summary.ryzen_sample_id = snapshot.data.live_supported.then_some(last.id);
                }
            } else if self.from_service {
                let mut last = self.latest.lock();
                if !last.holds() {
                    *last = Cached::new("local sensor service unavailable".into());
                }
            } else {
                self.retry(Instant::now(), Self::spawn);
            }
            return;
        }
        let Some(child) = self.child.as_mut() else {
            return;
        };
        let mut last = self.latest.lock();
        if child.try_wait().ok().flatten().is_some() {
            let had_reading = last.sample.is_ok();
            if (last.sample.as_ref().is_ok_and(|s| s.data.live_supported) && !last.holds())
                || last.sample.as_ref().err().map(String::as_str) == Some("starting")
            {
                last.sample =
                    Err("worker stopped. Check the driver and administrator access".into());
            }
            self.child = None;
            // Retry privileged readers even when the driver was not ready at boot.
            // A non-elevated desktop cannot fix a permission error by respawning.
            self.retry_at = (had_reading || elevated()).then(|| Instant::now() + RETRY);
            return;
        }
        if last.at.max(self.started).elapsed() > SILENT {
            let _ = child.kill();
            if !last.holds() {
                last.sample = Err("sensor reader timed out".into());
            }
        }
        if last.at.elapsed() > HOLD {
            return;
        }
        if let Ok(snapshot) = &last.sample {
            summary.cpu_temp_c = snapshot.data.temperature_c;
            summary.ryzen_sample_id = snapshot.data.live_supported.then_some(last.id);
        }
    }

    pub fn fill(&self, detail: &mut HostDetail) {
        let last = self.latest.lock();
        // Detail can race a new worker result after the baseline summary.
        // Always pair temperature and identity from the same observation.
        detail.summary.cpu_temp_c = None;
        detail.summary.ryzen_sample_id = None;
        match &last.sample {
            Err(why) => detail.notes.push(format!("Ryzen: {why}")),
            Ok(snapshot) if snapshot.data.live_supported && !last.holds() => {
                detail.notes.push("Ryzen readings are stale".into())
            }
            Ok(snapshot) => {
                if snapshot.data.live_supported && last.at.elapsed() > STALE {
                    detail.notes.push(
                        "Ryzen: the sensor reader is not answering; showing the last readings."
                            .into(),
                    );
                }
                detail.summary.cpu_temp_c = snapshot.data.temperature_c;
                detail.summary.ryzen_sample_id = snapshot.data.live_supported.then_some(last.id);
                detail.local_sensor_service = self.from_service;
                detail.ryzen = Some(Box::new(snapshot.data.clone()));
                detail.pawnio = Some(Box::new(snapshot.pawnio.clone()));
            }
        }
    }
}

#[test]
fn direct_reader_recovers_after_exit_without_restarting_on_every_sample() {
    // Use a short-lived child instead of touching PawnIO or a running service.
    let mut child = Command::new("cmd.exe")
        .args(["/d", "/c", "exit 0"])
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()
        .unwrap();
    child.wait().unwrap();
    let mut reader = Monitor {
        child: Some(child),
        started: Instant::now(),
        from_service: false,
        retry_at: None,
        latest: Arc::new(Mutex::new(Cached {
            at: Instant::now(),
            sample: Ok(Default::default()),
            id: 7,
        })),
    };
    reader.summary(&mut HostSummary::default());
    let due = reader.retry_at.expect("a working reader must recover");
    reader.retry(due - TICK, || panic!("retried before deadline"));
    let restarted = || {
        Ok(Monitor {
            child: None,
            started: Instant::now(),
            from_service: false,
            retry_at: None,
            latest: Arc::new(Mutex::new(Cached::new("restarted".into()))),
        })
    };
    // The last reading stays until the new reader has one of its own.
    reader.retry(due, restarted);
    assert!(reader.latest.lock().sample.is_ok() && reader.latest.lock().id == 7);
    reader.retry(due + RETRY, || panic!("no retry pending"));
    // But not for ever.
    if let Some(old) = Instant::now().checked_sub(HOLD) {
        reader.latest.lock().at = old;
        reader.retry_at = Some(due);
        reader.retry(due, restarted);
        assert!(matches!(&reader.latest.lock().sample, Err(e) if e == "restarted"));
    }
}
