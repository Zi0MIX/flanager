//! NVML in a process of its own.
//!
//! NVIDIA's library can crash its host process: replacing or restarting the
//! driver under a loaded `nvml.dll` ends in an access violation, which cannot
//! be caught. So the agent and the desktop never load NVML themselves. They
//! start this program again as `gpu-worker` and exchange JSON lines with it
//! over its stdin and stdout. When the worker crashes, hangs or loses the
//! driver, [`NvmlMonitor`] keeps the devices and their last readings for
//! [`HOLD`] and starts a new worker, which loads the current driver.
//!
//! On Linux the worker is the source of all NVIDIA readings. On Windows the
//! system itself supplies them, except for what NVML alone knows: the load of
//! CUDA programs, which the system's counters can miss entirely, and a card's
//! rated power.
//!
//! The worker is also replaced when the installed driver changes, and one is
//! started when a driver appears later than the agent. Without a driver no
//! worker runs.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::nvml::{self, DeviceInfo, Nvml, NvmlSample, Quick, RawDevice};
use crate::device::{ANSWER_WAIT, FIRST_WAIT, HOLD, helpers_enabled};

/// The hidden subcommand the program must route to [`serve`].
pub const COMMAND: &str = "gpu-worker";

/// How often the installed driver is compared with the one in use.
const DRIVER_CHECK: Duration = Duration::from_secs(5);
/// Pause before a new worker: doubled on every failure up to the maximum, so
/// a driver that is still being installed is picked up soon and one that
/// never works costs next to nothing.
const RETRY_MIN: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(600);
/// A worker that ran this long was healthy; its end starts at `RETRY_MIN`.
const STABLE: Duration = Duration::from_secs(60);
/// Time for NVML to initialize. It can take seconds on Linux without the
/// persistence daemon.
const START_TIMEOUT: Duration = Duration::from_secs(20);
/// Longest answer to a request. A sleeping GPU takes a second or two.
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
/// Grace for a worker to exit before and after it is killed.
const EXIT_WAIT: Duration = Duration::from_millis(500);

#[derive(Debug, Serialize, Deserialize)]
enum Request {
    /// Cheap background reading of these devices.
    Quick(Vec<usize>),
    /// Full reading of every device not marked asleep.
    Sample { asleep: Vec<bool> },
}

#[derive(Debug, Serialize, Deserialize)]
enum Reply {
    /// First line: NVML is loaded.
    Ready(Vec<DeviceInfo>),
    /// First and only line: there is nothing to read.
    Unavailable(String),
    Quick(Vec<Quick>),
    Sample(Vec<RawDevice>),
}

/// The worker: answer requests until the parent closes the pipe, which also
/// happens when it dies.
pub fn serve() -> Result<(), String> {
    quiet_crashes();
    let mut nvml = match Nvml::load() {
        Ok(n) => n,
        Err(why) => return send(&Reply::Unavailable(why)),
    };
    send(&Reply::Ready(nvml.devices()))?;
    for line in std::io::stdin().lock().lines() {
        let line = line.map_err(|e| e.to_string())?;
        let reply = match serde_json::from_str(&line).map_err(|e| e.to_string())? {
            Request::Quick(devices) => nvml.quick(&devices).map(Reply::Quick),
            Request::Sample { asleep } => nvml.sample(&asleep).map(Reply::Sample),
        };
        // The parent starts a worker that loads the driver afresh.
        send(&reply.map_err(|_| "the NVIDIA driver stopped answering")?)?;
    }
    Ok(())
}

fn send(reply: &Reply) -> Result<(), String> {
    let mut line = serde_json::to_vec(reply).map_err(|e| e.to_string())?;
    line.push(b'\n');
    let mut out = std::io::stdout().lock();
    out.write_all(&line)
        .and_then(|()| out.flush())
        .map_err(|e| e.to_string())
}

/// A crash here is expected and handled: no error dialog or crash report.
fn quiet_crashes() {
    #[cfg(windows)]
    // SAFETY: sets flags of this process only.
    unsafe {
        use windows::Win32::System::Diagnostics::Debug::{
            SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode,
        };
        SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
    }
    #[cfg(target_os = "linux")]
    // SAFETY: a NUL-terminated name and a zeroed limit, both for this process.
    unsafe {
        // Started through /proc/self/exe, the process would be called "exe".
        libc::prctl(libc::PR_SET_NAME, c"flanager-gpu".as_ptr());
        let none: libc::rlimit = std::mem::zeroed();
        libc::setrlimit(libc::RLIMIT_CORE, &none);
    }
}

/// This program again, as a worker.
fn own_command() -> Command {
    // The running file, even when an update has just replaced it on disk.
    #[cfg(target_os = "linux")]
    let mut cmd = Command::new("/proc/self/exe");
    #[cfg(not(target_os = "linux"))]
    let mut cmd = Command::new(std::env::current_exe().unwrap_or_default());
    cmd.arg(COMMAND);
    cmd
}

struct Worker {
    child: Child,
    stdin: Option<ChildStdin>,
    replies: mpsc::Receiver<Reply>,
    since: Instant,
}

impl Worker {
    fn spawn(mut cmd: Command) -> std::io::Result<Self> {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("piped worker stdout");
        let (tx, replies) = mpsc::channel();
        // Owns the child from here on, so it is ended if the thread fails.
        let worker = Self {
            child,
            stdin,
            replies,
            since: Instant::now(),
        };
        std::thread::Builder::new()
            .name("gpu-reader".into())
            .spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if let Ok(reply) = serde_json::from_str(&line)
                        && tx.send(reply).is_err()
                    {
                        break;
                    }
                }
            })?;
        Ok(worker)
    }

    fn send(&mut self, request: &Request) -> Option<()> {
        let mut line = serde_json::to_vec(request).ok()?;
        line.push(b'\n');
        self.stdin.as_mut()?.write_all(&line).ok()
    }

    fn exited_within(&mut self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        loop {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Closing the pipe ends a healthy worker. The waits are bounded: a
        // process stuck in the driver may not even die when killed.
        drop(self.stdin.take());
        if !self.exited_within(EXIT_WAIT) {
            let _ = self.child.kill();
            self.exited_within(EXIT_WAIT);
        }
    }
}

enum State {
    /// Disabled, or no NVIDIA driver installed.
    Off,
    /// Start a worker at this time.
    Waiting(Instant),
    Starting(Worker),
    Ready(Worker),
}

/// The parent's side: the NVIDIA devices and their latest readings.
pub struct NvmlMonitor {
    command: fn() -> Command,
    driver_id: fn() -> Option<String>,
    /// How long a sample waits for an answer.
    answer_wait: Duration,
    state: State,
    devices: Vec<DeviceInfo>,
    /// Parallel to `devices`.
    last: Vec<RawDevice>,
    /// Since when `last` is all there is: the worker stopped then.
    lost: Option<Instant>,
    /// The request that is still unanswered: when it was sent, and the
    /// devices of a `Quick` one.
    asked: Option<(Instant, Vec<usize>)>,
    /// How many requests have been answered.
    answers: u64,
    generation: u64,
    driver: Option<String>,
    next_check: Option<Instant>,
    retry: Duration,
}

impl NvmlMonitor {
    /// Start reading if there is a driver, waiting briefly for the devices.
    #[cfg_attr(windows, allow(dead_code))]
    pub fn start() -> Self {
        let mut m = Self::new(own_command, installed_driver);
        m.wait_ready(FIRST_WAIT);
        m
    }

    /// The worker as a second source: it starts in the background, and no
    /// sample waits long for it.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn supplement() -> Self {
        let mut m = Self::new(own_command, installed_driver);
        m.answer_wait = ANSWER_WAIT / 4;
        m
    }

    fn new(command: fn() -> Command, driver_id: fn() -> Option<String>) -> Self {
        Self {
            command,
            driver_id,
            answer_wait: ANSWER_WAIT,
            state: State::Off,
            devices: Vec::new(),
            last: Vec::new(),
            lost: None,
            asked: None,
            answers: 0,
            generation: 0,
            driver: None,
            next_check: None,
            retry: RETRY_MIN,
        }
    }

    fn wait_ready(&mut self, limit: Duration) {
        let deadline = Instant::now() + limit;
        self.tick(Instant::now(), false, true);
        while matches!(self.state, State::Starting(_)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            self.tick(Instant::now(), false, true);
        }
    }

    /// The devices in NVML index order.
    pub fn devices(&self) -> &[DeviceInfo] {
        &self.devices
    }

    /// Changes whenever the device list does.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The driver is not answering; readings are the last ones it gave.
    #[cfg_attr(windows, allow(dead_code))]
    pub fn frozen(&self) -> bool {
        self.lost.is_some() || self.asked.is_some()
    }

    /// Call once per sample. Notices a stopped worker and a changed driver
    /// and starts the next worker when it is due; never waits for NVML.
    /// `restart` asks for a fresh worker (the adapters have changed). Unless
    /// `wanted`, no worker runs, so that nothing holds on to the devices.
    pub fn tick(&mut self, now: Instant, restart: bool, wanted: bool) {
        if self.lost.is_some_and(|t| now >= t + HOLD) {
            self.lost = None;
            self.devices.clear();
            self.last.clear();
            self.generation += 1;
        }
        if restart || self.next_check.is_none_or(|t| now >= t) {
            self.next_check = Some(now + DRIVER_CHECK);
            let driver = (self.driver_id)();
            if restart || driver != self.driver {
                self.replace(
                    match driver {
                        Some(_) => State::Waiting(now),
                        None => State::Off,
                    },
                    now,
                );
                self.driver = driver;
                self.retry = RETRY_MIN;
            }
        }
        if !wanted && matches!(self.state, State::Ready(_)) && self.asked.is_none() {
            // What it last said will be out of date when it is needed again.
            self.last = self.devices.iter().map(RawDevice::unread).collect();
            self.state = State::Waiting(now);
        }
        if wanted && matches!(self.state, State::Waiting(at) if now >= at) {
            match Worker::spawn((self.command)()) {
                Ok(w) => self.state = State::Starting(w),
                Err(e) => return self.fail(&format!("cannot start: {e}")),
            }
        }
        match &self.state {
            State::Off | State::Waiting(_) => {}
            State::Starting(w) => match w.replies.try_recv() {
                Ok(Reply::Ready(devices)) => self.loaded(devices),
                Ok(Reply::Unavailable(why)) => self.fail(&why),
                Ok(_) => self.fail("unexpected answer"),
                Err(TryRecvError::Disconnected) => self.fail("it stopped while loading NVML"),
                Err(TryRecvError::Empty) if w.since.elapsed() > START_TIMEOUT => {
                    self.fail("loading NVML took too long")
                }
                Err(TryRecvError::Empty) => {}
            },
            State::Ready(w) => match w.replies.try_recv() {
                Ok(late) => self.absorb(late),
                Err(TryRecvError::Disconnected) => self.fail("it stopped"),
                Err(TryRecvError::Empty) => {
                    if matches!(&self.asked, Some((at, _)) if at.elapsed() > REPLY_TIMEOUT) {
                        self.fail("it stopped responding");
                    }
                }
            },
        }
    }

    fn loaded(&mut self, devices: Vec<DeviceInfo>) {
        tracing::info!(devices = devices.len(), "NVML loaded");
        // The same cards again: their last readings stay until the first new
        // ones, and callers need not rebuild anything.
        if devices != self.devices {
            self.last = devices.iter().map(RawDevice::unread).collect();
            self.devices = devices;
            self.generation += 1;
        }
        self.lost = None;
        self.state = match std::mem::replace(&mut self.state, State::Off) {
            State::Starting(w) => State::Ready(w),
            other => other,
        };
    }

    /// Utilization and memory of the listed devices, in the same order.
    #[cfg_attr(windows, allow(dead_code))]
    pub fn quick(&mut self, devices: &[usize]) -> Vec<Quick> {
        if !devices.is_empty() {
            self.ask(&Request::Quick(devices.to_vec()), devices);
        }
        devices
            .iter()
            .map(|&i| {
                let s = self.last.get(i).map(|d| &d.stats);
                Quick {
                    util_pct: s.and_then(|s| s.util_pct),
                    memory: s.and_then(|s| s.vram_used_bytes.zip(s.vram_total_bytes)),
                    compute: self.computing(i),
                }
            })
            .collect()
    }

    /// Read every device except those marked in `asleep`. See
    /// [`nvml::attribute`] for `is_host_pid`.
    #[cfg_attr(windows, allow(dead_code))]
    pub fn sample(&mut self, is_host_pid: &dyn Fn(u32) -> bool, asleep: &[bool]) -> NvmlSample {
        self.ask(
            &Request::Sample {
                asleep: asleep.to_vec(),
            },
            &[],
        );
        nvml::attribute(self.last.clone(), is_host_pid)
    }

    /// Read the devices not marked in `asleep`, with their processes if
    /// `full`, for [`Self::load`].
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn refresh(&mut self, full: bool, asleep: &[bool]) {
        let awake: Vec<usize> = (0..self.devices.len()).filter(|&i| !asleep[i]).collect();
        if awake.is_empty() {
            return;
        }
        if full {
            let asleep = asleep.to_vec();
            self.ask(&Request::Sample { asleep }, &[]);
        } else {
            self.ask(&Request::Quick(awake.clone()), &awake);
        }
    }

    /// The last known load of a device and of its processes.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn load(&self, device: usize) -> (Option<f32>, impl Iterator<Item = (u32, f32)>) {
        let last = self.last.get(device);
        (
            last.and_then(|d| d.stats.util_pct),
            last.into_iter().flat_map(RawDevice::process_load),
        )
    }

    /// Whether a program had the device open for compute alone.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn computing(&self, device: usize) -> bool {
        self.last.get(device).is_some_and(|d| d.compute)
    }

    /// Goes up with every answer from the worker.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn answers(&self) -> u64 {
        self.answers
    }

    /// Whether there is a driver to load NVML from.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn available(&self) -> bool {
        !matches!(self.state, State::Off)
    }

    /// Since when the worker has not answered.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn silent_since(&self) -> Option<Instant> {
        self.lost.or(self.asked.as_ref().map(|(at, _)| *at))
    }

    /// Bring `last` up to date if the worker answers in time. If not, the
    /// answer is taken in by a later [`Self::tick`].
    fn ask(&mut self, request: &Request, quick: &[usize]) {
        let State::Ready(w) = &mut self.state else {
            return;
        };
        if self.asked.is_some() {
            return;
        }
        if w.send(request).is_none() {
            return self.fail("it stopped");
        }
        self.asked = Some((Instant::now(), quick.to_vec()));
        match w.replies.recv_timeout(self.answer_wait) {
            Ok(reply) => self.absorb(reply),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => self.fail("it stopped"),
        }
    }

    fn absorb(&mut self, reply: Reply) {
        self.answers += 1;
        match (reply, self.asked.take()) {
            (Reply::Quick(v), Some((_, asked))) if v.len() == asked.len() => {
                for (i, q) in asked.into_iter().zip(v) {
                    if let Some(d) = self.last.get_mut(i) {
                        d.compute = q.compute;
                        d.stats.util_pct = q.util_pct;
                        d.stats.vram_used_bytes = q.memory.map(|m| m.0);
                        d.stats.vram_total_bytes = q.memory.map(|m| m.1);
                    }
                }
            }
            (Reply::Sample(raw), Some(_)) if raw.len() == self.devices.len() => self.last = raw,
            _ => self.fail("unexpected answer"),
        }
    }

    /// End the current worker, if any, and schedule the next one.
    fn fail(&mut self, why: &str) {
        let mut was_ready = false;
        if let State::Ready(w) = &mut self.state {
            was_ready = true;
            if w.since.elapsed() >= STABLE {
                self.retry = RETRY_MIN;
            }
            // Not worth waiting for: it crashed, hangs or lost the driver.
            let _ = w.child.kill();
        }
        let retry = self.retry;
        if was_ready {
            tracing::warn!("NVML worker: {why}; starting another in {retry:?}");
        } else {
            tracing::debug!("NVML worker: {why}; next attempt in {retry:?}");
        }
        let now = Instant::now();
        self.replace(State::Waiting(now + retry), now);
        self.retry = (retry * 2).min(RETRY_MAX);
    }

    fn replace(&mut self, state: State, now: Instant) {
        self.asked = None;
        if !self.devices.is_empty() {
            self.lost.get_or_insert(now);
        }
        // Ends the old worker before the next one starts.
        self.state = state;
    }
}

/// See [`nvml::driver_id`]; `None` in programs that cannot run the worker.
fn installed_driver() -> Option<String> {
    helpers_enabled().then(nvml::driver_id)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    const ROLE: &str = "FLANAGER_TEST_GPU_WORKER";

    /// Not a test by itself: the other tests run this binary again with only
    /// this function and a role, as a stand-in for the worker. The test
    /// harness's own output lines are ignored by the parent.
    #[test]
    fn fake_worker() {
        let Ok(role) = std::env::var(ROLE) else {
            return;
        };
        quiet_crashes();
        if role == "unavailable" {
            return send(&Reply::Unavailable("no driver".into())).unwrap();
        }
        send(&Reply::Ready(vec![DeviceInfo {
            name: "Test GPU".into(),
            ..Default::default()
        }]))
        .unwrap();
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            match serde_json::from_str(&line).unwrap() {
                Request::Quick(d) => send(&quick_reply(d.len())).unwrap(),
                // A driver that takes its time, or never answers.
                Request::Sample { .. } if role == "slow" => {
                    std::thread::sleep(ANSWER_WAIT * 2);
                    send(&Reply::Sample(vec![reading(7.0)])).unwrap()
                }
                Request::Sample { .. } if role == "hang" => loop {
                    std::thread::park();
                },
                // What nvml.dll did when the driver was replaced under it.
                Request::Sample { .. } if role == "crash" => unsafe {
                    std::ptr::null_mut::<u8>().write_volatile(1)
                },
                Request::Sample { .. } => send(&Reply::Sample(vec![reading(50.0)])).unwrap(),
            }
        }
    }

    fn reading(util: f32) -> RawDevice {
        let mut raw = RawDevice::default();
        raw.stats.util_pct = Some(util);
        raw
    }

    fn quick_reply(n: usize) -> Reply {
        let one = Quick {
            util_pct: Some(42.0),
            memory: Some((1, 2)),
            compute: true,
        };
        Reply::Quick(vec![one; n])
    }

    fn fake(role: &str) -> Command {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "gpu::worker::tests::fake_worker", "--nocapture"])
            .env(ROLE, role);
        cmd
    }

    fn monitor(command: fn() -> Command) -> NvmlMonitor {
        let mut m = NvmlMonitor::new(command, || Some("driver".into()));
        m.wait_ready(START_TIMEOUT);
        m
    }

    fn retry_at(m: &NvmlMonitor) -> Instant {
        match m.state {
            State::Waiting(at) => at,
            _ => panic!("no restart scheduled"),
        }
    }

    /// Tick with a clock moved to `now` until the worker has answered.
    fn settle(m: &mut NvmlMonitor, now: Instant) {
        m.tick(now, false, true);
        let deadline = Instant::now() + START_TIMEOUT;
        while matches!(m.state, State::Starting(_)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            m.tick(now, false, true);
        }
    }

    fn util(m: &mut NvmlMonitor) -> Option<f32> {
        m.sample(&|_| true, &[]).devices.first()?.util_pct
    }

    #[test]
    fn a_crash_in_the_library_freezes_its_readings_until_the_next_worker() {
        let mut m = monitor(|| fake("crash"));
        assert_eq!(m.devices()[0].name, "Test GPU");
        assert_eq!(m.quick(&[0])[0].util_pct, Some(42.0));
        assert!(!m.frozen());
        let generation = m.generation();

        // The sample that hits the crash already has the last readings.
        assert_eq!(util(&mut m), Some(42.0));
        assert!(m.frozen());
        assert_eq!(m.quick(&[0])[0].memory, Some((1, 2)));

        let at = retry_at(&m);
        m.tick(at - Duration::from_millis(1), false, true);
        assert!(matches!(m.state, State::Waiting(_)), "restarted too early");
        assert_eq!(util(&mut m), Some(42.0));
        settle(&mut m, at);
        assert!(matches!(m.state, State::Ready(_)) && !m.frozen());
        assert_eq!(m.generation(), generation, "the same card came back");
        assert_eq!(m.quick(&[0])[0].memory, Some((1, 2)));
    }

    #[test]
    fn frozen_readings_expire() {
        let mut m = monitor(|| fake("ok"));
        assert_eq!(util(&mut m), Some(50.0));
        let generation = m.generation();
        m.driver_id = || None;
        let now = Instant::now() + DRIVER_CHECK;
        m.tick(now, false, true);
        assert!(matches!(m.state, State::Off));
        m.tick(now + HOLD - Duration::from_millis(1), false, true);
        assert_eq!(util(&mut m), Some(50.0));
        m.tick(now + HOLD, false, true);
        assert!(m.devices().is_empty() && !m.frozen());
        assert_ne!(m.generation(), generation);
        assert_eq!(util(&mut m), None);
    }

    #[test]
    fn a_slow_answer_is_used_when_it_arrives() {
        let mut m = monitor(|| fake("slow"));
        m.quick(&[0]);
        let t = Instant::now();
        assert_eq!(util(&mut m), Some(42.0));
        assert!(m.frozen());
        // Asking again meanwhile neither waits nor queues up requests.
        assert_eq!(util(&mut m), Some(42.0));
        assert!(t.elapsed() < ANSWER_WAIT * 2, "{:?}", t.elapsed());
        while m.frozen() && t.elapsed() < START_TIMEOUT {
            std::thread::sleep(Duration::from_millis(20));
            m.tick(Instant::now(), false, true);
        }
        assert!(matches!(m.state, State::Ready(_)));
        assert_eq!(m.last[0].stats.util_pct, Some(7.0));
    }

    #[test]
    fn a_hanging_worker_is_replaced() {
        let mut m = monitor(|| fake("hang"));
        m.quick(&[0]);
        assert_eq!(util(&mut m), Some(42.0));
        let past = Instant::now().checked_sub(REPLY_TIMEOUT + ANSWER_WAIT);
        m.asked = Some((past.expect("the machine just booted"), Vec::new()));
        m.tick(Instant::now(), false, true);
        retry_at(&m);
        assert_eq!(util(&mut m), Some(42.0));
    }

    #[test]
    fn refresh_leaves_sleeping_devices_alone() {
        let mut m = monitor(|| fake("ok"));
        m.refresh(true, &[true]);
        assert_eq!(m.load(0).0, None);
        m.refresh(false, &[false]);
        assert_eq!((m.load(0).0, m.computing(0)), (Some(42.0), true));
        m.refresh(true, &[false]);
        assert_eq!((m.load(0).0, m.computing(0)), (Some(50.0), false));
        assert_eq!(m.silent_since(), None);
        // Another look after the adapters changed.
        m.tick(Instant::now(), true, true);
        assert!(m.silent_since().is_some());
        assert_eq!(m.load(0).0, Some(50.0));
        settle(&mut m, Instant::now());
        assert_eq!(m.silent_since(), None);
    }

    #[test]
    fn no_worker_runs_unless_wanted() {
        let mut m = NvmlMonitor::new(|| fake("ok"), || Some("driver".into()));
        let now = Instant::now();
        m.tick(now, false, false);
        assert!(m.available() && matches!(m.state, State::Waiting(_)));
        settle(&mut m, now);
        m.refresh(true, &[false]);
        assert_eq!((m.load(0).0, m.answers()), (Some(50.0), 1));
        let generation = m.generation();

        m.tick(now, false, false);
        assert!(matches!(m.state, State::Waiting(_)));
        assert_eq!(m.silent_since(), None, "ended on purpose");
        m.refresh(true, &[false]);
        assert_eq!((m.load(0).0, m.answers()), (None, 1));

        settle(&mut m, now);
        assert_eq!(m.load(0).0, None, "nothing old passes for new");
        m.refresh(false, &[false]);
        assert_eq!(m.load(0).0, Some(42.0));
        assert_eq!(m.generation(), generation);
    }

    #[test]
    fn notices_a_worker_that_dies_between_requests() {
        let mut m = monitor(|| fake("ok"));
        let State::Ready(w) = &mut m.state else {
            panic!("not ready")
        };
        w.child.kill().unwrap();
        let deadline = Instant::now() + START_TIMEOUT;
        while !m.frozen() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            m.tick(Instant::now(), false, true);
        }
        retry_at(&m);
    }

    #[test]
    fn failed_starts_back_off_but_never_stop() {
        let mut m = monitor(|| fake("unavailable"));
        assert!(m.devices().is_empty());
        assert_eq!(m.retry, RETRY_MIN * 2);
        let at = retry_at(&m);
        settle(&mut m, at);
        assert_eq!(m.retry, RETRY_MIN * 4);
        m.retry = RETRY_MAX;
        m.fail("test");
        assert_eq!(m.retry, RETRY_MAX);
        retry_at(&m);
    }

    #[test]
    fn follows_the_installed_driver() {
        static VERSION: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let mut m = NvmlMonitor::new(
            || fake("ok"),
            || match VERSION.load(Ordering::SeqCst) {
                0 => None,
                v => Some(v.to_string()),
            },
        );
        let mut now = Instant::now();
        settle(&mut m, now);
        assert!(matches!(m.state, State::Off), "no driver, no worker");

        // Installed while the agent runs.
        VERSION.store(1, Ordering::SeqCst);
        m.tick(now, false, true);
        assert!(matches!(m.state, State::Off), "checked too often");
        now += DRIVER_CHECK;
        settle(&mut m, now);
        assert!(matches!(m.state, State::Ready(_)));
        assert_eq!(util(&mut m), Some(50.0));

        // Replaced, then changed adapters, then removed.
        VERSION.store(2, Ordering::SeqCst);
        now += DRIVER_CHECK;
        m.tick(now, false, true);
        assert!(matches!(m.state, State::Starting(_)), "a fresh worker");
        assert!(m.frozen());
        settle(&mut m, now);
        assert!(matches!(m.state, State::Ready(_)) && !m.frozen());
        m.tick(now, true, true);
        assert!(matches!(m.state, State::Starting(_)), "a fresh worker");
        settle(&mut m, now);
        assert!(matches!(m.state, State::Ready(_)));
        VERSION.store(0, Ordering::SeqCst);
        now += DRIVER_CHECK;
        settle(&mut m, now);
        assert!(matches!(m.state, State::Off));
        m.tick(now + HOLD, false, true);
        assert!(m.devices().is_empty());
    }
}
