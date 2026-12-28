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
//! worker runs. NVML wakes the cards it opens, so the worker is told which
//! ones are awake and is replaced when another one wakes up.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Mutex;
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::nvml::{self, Awake, DeviceInfo, Nvml, NvmlSample, Quick, RawDevice};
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
/// Start no worker while this many old ones will not die.
const MAX_STUCK: usize = 2;

/// Workers that were killed but are stuck in the driver.
static STUCK: Mutex<Vec<Child>> = Mutex::new(Vec::new());

/// How many of them are still there.
fn stuck_workers() -> usize {
    let mut stuck = STUCK.lock().unwrap_or_else(|e| e.into_inner());
    stuck.retain_mut(|c| matches!(c.try_wait(), Ok(None)));
    stuck.len()
}

#[derive(Debug, Serialize, Deserialize)]
enum Request {
    /// First line, not answered: load NVML and open these cards.
    Open(Awake),
    /// Cheap background reading of these devices.
    Quick(Vec<usize>),
    /// Full reading of every device not marked asleep.
    Sample { asleep: Vec<bool> },
}

#[derive(Debug, Serialize, Deserialize)]
enum Reply {
    /// First line: NVML is loaded.
    Ready {
        devices: Vec<DeviceInfo>,
        /// Not all cards could be opened; another worker may do better.
        incomplete: bool,
    },
    /// First and only line: there is nothing to read.
    Unavailable(String),
    Quick(Vec<Quick>),
    Sample(Vec<RawDevice>),
}

/// The worker: answer requests until the parent closes the pipe, which also
/// happens when it dies.
pub fn serve() -> Result<(), String> {
    quiet_crashes();
    let mut nvml = None;
    for line in std::io::stdin().lock().lines() {
        let line = line.map_err(|e| e.to_string())?;
        let request = serde_json::from_str(&line).map_err(|e| e.to_string())?;
        let Some(nvml) = &mut nvml else {
            let Request::Open(awake) = request else {
                return Err("NVML is not loaded yet".into());
            };
            match Nvml::load(&awake) {
                Ok(n) => {
                    let n = nvml.insert(n);
                    send(&Reply::Ready {
                        devices: n.devices(),
                        incomplete: n.incomplete,
                    })?
                }
                Err(why) => return send(&Reply::Unavailable(why)),
            }
            continue;
        };
        let reply = match request {
            Request::Open(_) => return Err("NVML is already loaded".into()),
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
    /// `None` only while being dropped.
    child: Option<Child>,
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
            child: Some(child),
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

    fn kill(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
        }
    }
}

fn exited_within(child: &mut Child, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if !matches!(child.try_wait(), Ok(None)) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Closing the pipe ends a healthy worker. The waits are bounded: a
        // process stuck in the driver may not even die when killed.
        drop(self.stdin.take());
        let Some(mut child) = self.child.take() else {
            return;
        };
        if exited_within(&mut child, EXIT_WAIT) {
            return;
        }
        let _ = child.kill();
        if !exited_within(&mut child, EXIT_WAIT) {
            STUCK.lock().unwrap_or_else(|e| e.into_inner()).push(child);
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
    /// Parallel to `devices`, like the next two.
    last: Vec<RawDevice>,
    /// Since when a device has not answered, or had no worker to ask.
    silent: Vec<Option<Instant>>,
    /// Devices read since the last [`Self::take_fresh`].
    fresh: Vec<bool>,
    /// The cards the current worker was allowed to open.
    opened: Awake,
    /// Since when there has been no worker with these devices, although one is
    /// wanted.
    lost: Option<Instant>,
    /// The worker could not open every card.
    incomplete: bool,
    /// The request that is still unanswered: when it was sent, and for which
    /// devices.
    asked: Option<(Instant, Vec<usize>)>,
    generation: u64,
    driver: Option<String>,
    next_check: Option<Instant>,
    /// Pause before the next worker after one failed.
    retry: Duration,
    /// How long a worker that could not open every card may go on before
    /// another one tries.
    reopen: Duration,
}

impl NvmlMonitor {
    /// Start reading if there is a driver, waiting briefly for the devices.
    #[cfg_attr(windows, allow(dead_code))]
    pub fn start(awake: &Awake) -> Self {
        let mut m = Self::new(own_command, installed_driver);
        m.wait_ready(FIRST_WAIT, awake);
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
            silent: Vec::new(),
            fresh: Vec::new(),
            opened: Awake::All,
            lost: None,
            incomplete: false,
            asked: None,
            generation: 0,
            driver: None,
            next_check: None,
            retry: RETRY_MIN,
            reopen: RETRY_MIN,
        }
    }

    fn wait_ready(&mut self, limit: Duration, awake: &Awake) {
        let deadline = Instant::now() + limit;
        self.tick(Instant::now(), false, awake);
        while matches!(self.state, State::Starting(_)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            self.tick(Instant::now(), false, awake);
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

    /// Call once per sample. Notices a stopped worker and a changed driver
    /// and starts the next worker when it is due; never waits for NVML.
    /// `restart` asks for a fresh worker (the adapters have changed). With no
    /// card `awake`, no worker runs, so that nothing holds on to the devices.
    pub fn tick(&mut self, now: Instant, restart: bool, awake: &Awake) {
        if self.lost.is_some_and(|t| now >= t + HOLD) {
            self.lost = None;
            self.set_devices(Vec::new());
        }
        for (i, silent) in self.silent.iter().enumerate() {
            if silent.is_some_and(|t| now.saturating_duration_since(t) >= HOLD) {
                self.last[i] = RawDevice::unread(&self.devices[i]);
            }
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
                self.reopen = RETRY_MIN;
            }
        }
        let running = matches!(self.state, State::Starting(_) | State::Ready(_));
        if running && !awake.any() && self.asked.is_none() {
            // What it last said will be out of date when it is needed again.
            self.last = self.devices.iter().map(RawDevice::unread).collect();
            self.silent.fill(None);
            self.fresh.fill(false);
            if matches!(self.state, State::Ready(_)) {
                self.retry = RETRY_MIN;
                self.reopen = RETRY_MIN;
            }
            self.state = State::Waiting(now);
        } else if running && !self.opened.covers(awake) {
            self.replace(State::Waiting(now), now);
        } else if self.incomplete
            && matches!(&self.state, State::Ready(w) if w.since.elapsed() >= self.reopen)
            && stuck_workers() == 0
        {
            // A card that was not ready yet, or one that hangs: hence the
            // growing pauses, and not while the last attempt is still stuck.
            self.replace(State::Waiting(now), now);
            self.reopen = (self.reopen * 2).min(RETRY_MAX);
        }
        if awake.any()
            && matches!(self.state, State::Waiting(at) if now >= at)
            && stuck_workers() < MAX_STUCK
        {
            match Worker::spawn((self.command)()) {
                Ok(mut w) => {
                    self.opened = awake.clone();
                    // A worker that is already gone is noticed below.
                    let _ = w.send(&Request::Open(awake.clone()));
                    self.state = State::Starting(w);
                }
                Err(e) => return self.fail(&format!("cannot start: {e}")),
            }
        }
        match &self.state {
            State::Off | State::Waiting(_) => {}
            State::Starting(w) => match w.replies.try_recv() {
                Ok(Reply::Ready {
                    devices,
                    incomplete,
                }) => {
                    self.incomplete = incomplete;
                    self.loaded(devices)
                }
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
        // The same cards again: their last readings stay until the first new
        // ones, and callers need not rebuild anything. On a laptop that is
        // every minute, so not worth a line in the log.
        if devices == self.devices {
            tracing::debug!("NVML loaded again");
        } else {
            tracing::info!(devices = devices.len(), "NVML loaded");
            self.set_devices(devices);
        }
        self.lost = None;
        self.state = match std::mem::replace(&mut self.state, State::Off) {
            State::Starting(w) => State::Ready(w),
            other => other,
        };
    }

    /// Cards that were there before keep what they showed.
    fn set_devices(&mut self, devices: Vec<DeviceInfo>) {
        let before = |new| self.devices.iter().position(|old| old == new);
        let before: Vec<_> = devices.iter().map(before).collect();
        self.last = devices
            .iter()
            .zip(&before)
            .map(|(new, i)| i.map_or_else(|| RawDevice::unread(new), |i| self.last[i].clone()))
            .collect();
        self.silent = before.iter().map(|i| self.silent[(*i)?]).collect();
        self.fresh = vec![false; devices.len()];
        self.devices = devices;
        self.generation += 1;
    }

    /// Utilization and memory of the listed devices, in the same order.
    #[cfg_attr(windows, allow(dead_code))]
    pub fn quick(&mut self, devices: &[usize]) -> Vec<Quick> {
        if !devices.is_empty() {
            self.ask(&Request::Quick(devices.to_vec()), devices.to_vec());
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
        self.refresh(true, asleep);
        let mut raw = self.last.clone();
        for (d, _) in raw.iter_mut().zip(asleep).filter(|(_, asleep)| **asleep) {
            d.idle();
        }
        nvml::attribute(raw, is_host_pid)
    }

    /// Read the devices not marked in `asleep`, with their processes if
    /// `full`, for [`Self::load`].
    pub fn refresh(&mut self, full: bool, asleep: &[bool]) {
        let awake: Vec<usize> = (0..self.devices.len())
            .filter(|&i| !asleep.get(i).copied().unwrap_or(false))
            .collect();
        if awake.is_empty() {
            return;
        }
        let request = if full {
            Request::Sample {
                asleep: asleep.to_vec(),
            }
        } else {
            Request::Quick(awake.clone())
        };
        self.ask(&request, awake);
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

    /// The last known memory use of a device's processes.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn process_vram(&self, device: usize) -> impl Iterator<Item = (u32, u64)> {
        let last = self.last.get(device);
        last.into_iter().flat_map(RawDevice::process_vram)
    }

    /// Whether [`Self::load`] and [`Self::process_vram`] leave nothing out.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn processes_known(&self, device: usize) -> bool {
        let last = self.last.get(device);
        last.is_some_and(RawDevice::processes_known)
    }

    /// The last known readings of a device.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn stats(&self, device: usize) -> Option<&flanager_proto::GpuStats> {
        self.last.get(device).map(|d| &d.stats)
    }

    /// Fan, clocks and power limit of a device, as last read.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn extra(&self, device: usize) -> Option<flanager_proto::GpuExtra> {
        self.last.get(device).map(|d| d.extra)
    }

    /// How long until the next worker is started, if one is due at all.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn next_start(&self, now: Instant) -> Option<Duration> {
        match self.state {
            State::Waiting(at) if stuck_workers() < MAX_STUCK => {
                Some(at.saturating_duration_since(now))
            }
            _ => None,
        }
    }

    /// Whether a program had the device open for compute alone.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn computing(&self, device: usize) -> bool {
        self.last.get(device).is_some_and(|d| d.compute)
    }

    /// Which devices have been read since the last call.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn take_fresh(&mut self) -> Vec<bool> {
        let none = vec![false; self.devices.len()];
        std::mem::replace(&mut self.fresh, none)
    }

    /// A worker is loading NVML; its first readings are on their way.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn starting(&self) -> bool {
        matches!(self.state, State::Starting(_))
    }

    /// A worker is running and answers for [`Self::devices`].
    pub fn ready(&self) -> bool {
        matches!(self.state, State::Ready(_))
    }

    /// Since when a device has not answered. Its readings are the last ones
    /// it gave, for up to [`HOLD`].
    pub fn silent_since(&self, device: usize) -> Option<Instant> {
        let silent = self.silent.get(device).copied().flatten();
        silent.or(self.asked.as_ref().map(|(at, _)| *at))
    }

    /// Bring `last` up to date if the worker answers in time. If not, the
    /// answer is taken in by a later [`Self::tick`].
    fn ask(&mut self, request: &Request, devices: Vec<usize>) {
        let State::Ready(w) = &mut self.state else {
            return;
        };
        if self.asked.is_some() {
            return;
        }
        if w.send(request).is_none() {
            return self.fail("it stopped");
        }
        self.asked = Some((Instant::now(), devices));
        match w.replies.recv_timeout(self.answer_wait) {
            Ok(reply) => self.absorb(reply),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => self.fail("it stopped"),
        }
    }

    fn absorb(&mut self, reply: Reply) {
        match (reply, self.asked.take()) {
            (Reply::Quick(v), Some((_, asked))) if v.len() == asked.len() => {
                for (i, q) in asked.into_iter().zip(v) {
                    if let Some(old) = self.last.get(i) {
                        let new = old.with_quick(q);
                        self.take_in(i, new);
                    }
                }
            }
            (Reply::Sample(raw), Some((_, asked))) if raw.len() == self.devices.len() => {
                for (i, new) in raw.into_iter().enumerate() {
                    if asked.contains(&i) {
                        self.take_in(i, new);
                    } else {
                        self.last[i] = new;
                        self.silent[i] = None;
                    }
                }
            }
            _ => self.fail("unexpected answer"),
        }
    }

    /// The answer about one device. With nothing in it, the device is silent
    /// and keeps its last readings, if any.
    fn take_in(&mut self, i: usize, new: RawDevice) {
        self.fresh[i] = true;
        if !new.is_silent() {
            self.silent[i] = None;
            self.last[i] = new;
        } else {
            // They expire in `tick`.
            self.silent[i].get_or_insert_with(Instant::now);
            if self.last[i].is_silent() {
                self.last[i] = new;
            }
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
            w.kill();
        }
        let retry = self.retry;
        // The first time also when it cannot even load.
        if was_ready || retry == RETRY_MIN {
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
        // Until there is a new reading, not just a new worker.
        for silent in &mut self.silent {
            silent.get_or_insert(now);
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
    const NOBODY: Awake = Awake::Only {
        of: 1,
        cards: Vec::new(),
    };

    /// Not a test by itself: the other tests run this binary again with only
    /// this function and a role, as a stand-in for the worker. The test
    /// harness's own output lines are ignored by the parent.
    #[test]
    fn fake_worker() {
        let Ok(role) = std::env::var(ROLE) else {
            return;
        };
        quiet_crashes();
        let mut samples = 0;
        if role == "unavailable" {
            return send(&Reply::Unavailable("no driver".into())).unwrap();
        }
        let mut devices = Vec::new();
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            match serde_json::from_str(&line).unwrap() {
                Request::Open(awake) => {
                    assert!(devices.is_empty(), "opened twice");
                    let cards = match awake {
                        Awake::All => vec![0],
                        Awake::Only { cards, .. } => cards,
                    };
                    devices = cards
                        .iter()
                        .map(|i| DeviceInfo {
                            name: format!("Test GPU {i}"),
                            ..Default::default()
                        })
                        .collect();
                    let incomplete = role == "incomplete";
                    let devices = devices.clone();
                    send(&Reply::Ready {
                        devices,
                        incomplete,
                    })
                    .unwrap()
                }
                _ if devices.is_empty() => panic!("nothing opened yet"),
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
                Request::Sample { .. } if role == "crash" => std::process::abort(),
                // One of several cards that fell off the bus.
                Request::Sample { .. } if role == "gone" && samples > 0 => {
                    send(&Reply::Sample(vec![RawDevice::default()])).unwrap()
                }
                Request::Sample { .. } => {
                    samples += 1;
                    send(&Reply::Sample(vec![reading(50.0); devices.len()])).unwrap()
                }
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
        m.wait_ready(START_TIMEOUT, &Awake::All);
        m
    }

    fn frozen(m: &NvmlMonitor) -> bool {
        m.silent_since(0).is_some()
    }

    fn retry_at(m: &NvmlMonitor) -> Instant {
        match m.state {
            State::Waiting(at) => at,
            _ => panic!("no restart scheduled"),
        }
    }

    /// Tick with a clock moved to `now` until the worker has answered.
    fn settle(m: &mut NvmlMonitor, now: Instant) {
        m.tick(now, false, &Awake::All);
        let deadline = Instant::now() + START_TIMEOUT;
        while matches!(m.state, State::Starting(_)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            m.tick(now, false, &Awake::All);
        }
    }

    fn util(m: &mut NvmlMonitor) -> Option<f32> {
        m.sample(&|_| true, &[]).devices.first()?.util_pct
    }

    #[test]
    fn a_crash_in_the_library_freezes_its_readings_until_the_next_worker() {
        let mut m = monitor(|| fake("crash"));
        assert_eq!(m.devices()[0].name, "Test GPU 0");
        assert_eq!(m.quick(&[0])[0].util_pct, Some(42.0));
        assert!(!frozen(&m));
        let generation = m.generation();

        // The sample that hits the crash already has the last readings.
        assert_eq!(util(&mut m), Some(42.0));
        assert!(frozen(&m));
        assert_eq!(m.quick(&[0])[0].memory, Some((1, 2)));

        let at = retry_at(&m);
        m.tick(at - Duration::from_millis(1), false, &Awake::All);
        assert!(matches!(m.state, State::Waiting(_)), "restarted too early");
        assert_eq!(util(&mut m), Some(42.0));
        settle(&mut m, at);
        assert!(m.ready());
        assert_eq!(m.generation(), generation, "the same card came back");
        // A worker that has not read anything yet does not make them new.
        assert!(frozen(&m));
        assert_eq!(m.quick(&[0])[0].memory, Some((1, 2)));
        assert!(!frozen(&m));
    }

    #[test]
    fn workers_that_keep_crashing_do_not_keep_old_readings_alive() {
        let mut m = monitor(|| fake("crash"));
        m.quick(&[0]);
        util(&mut m);
        let since = m.silent_since(0).unwrap();
        let at = retry_at(&m);
        settle(&mut m, at);
        assert_eq!(util(&mut m), Some(42.0));
        assert_eq!(m.silent_since(0), Some(since));
        m.tick(since + HOLD, false, &NOBODY);
        assert_eq!(m.load(0).0, None);
    }

    #[test]
    fn a_card_that_could_not_be_opened_gets_another_chance() {
        let mut m = monitor(|| fake("incomplete"));
        assert!(m.ready());
        m.tick(Instant::now(), false, &Awake::All);
        assert!(m.ready(), "too early");
        m.reopen = Duration::ZERO;
        m.tick(Instant::now(), false, &Awake::All);
        assert!(m.starting());
    }

    #[test]
    fn frozen_readings_expire() {
        let mut m = monitor(|| fake("ok"));
        assert_eq!(util(&mut m), Some(50.0));
        let generation = m.generation();
        m.driver_id = || None;
        let now = Instant::now() + DRIVER_CHECK;
        m.tick(now, false, &Awake::All);
        assert!(matches!(m.state, State::Off));
        m.tick(now + HOLD - Duration::from_millis(1), false, &Awake::All);
        assert_eq!(util(&mut m), Some(50.0));
        m.tick(now + HOLD, false, &Awake::All);
        assert!(m.devices().is_empty() && !frozen(&m));
        assert_ne!(m.generation(), generation);
        assert_eq!(util(&mut m), None);
    }

    #[test]
    fn a_slow_answer_is_used_when_it_arrives() {
        let mut m = monitor(|| fake("slow"));
        m.quick(&[0]);
        let t = Instant::now();
        assert_eq!(util(&mut m), Some(42.0));
        assert!(frozen(&m));
        // Asking again meanwhile neither waits nor queues up requests.
        assert_eq!(util(&mut m), Some(42.0));
        assert!(t.elapsed() < ANSWER_WAIT * 2, "{:?}", t.elapsed());
        while frozen(&m) && t.elapsed() < START_TIMEOUT {
            std::thread::sleep(Duration::from_millis(20));
            m.tick(Instant::now(), false, &Awake::All);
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
        m.tick(Instant::now(), false, &Awake::All);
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
        assert_eq!(m.silent_since(0), None);
        // Another look after the adapters changed.
        m.tick(Instant::now(), true, &Awake::All);
        assert!(m.silent_since(0).is_some());
        assert_eq!(m.load(0).0, Some(50.0));
        settle(&mut m, Instant::now());
        assert_eq!(m.quick(&[0])[0].util_pct, Some(42.0));
        assert_eq!(m.silent_since(0), None);
    }

    #[test]
    fn no_worker_runs_unless_wanted() {
        let mut m = NvmlMonitor::new(|| fake("ok"), || Some("driver".into()));
        let now = Instant::now();
        m.tick(now, false, &NOBODY);
        assert!(matches!(m.state, State::Waiting(_)));
        settle(&mut m, now);
        m.refresh(true, &[false]);
        assert_eq!(m.load(0).0, Some(50.0));
        assert_eq!(m.take_fresh(), [true]);
        let generation = m.generation();

        m.tick(now, false, &NOBODY);
        assert!(matches!(m.state, State::Waiting(_)));
        assert_eq!(m.silent_since(0), None, "ended on purpose");
        m.refresh(true, &[false]);
        assert_eq!(m.load(0).0, None);
        assert_eq!(m.take_fresh(), [false]);

        settle(&mut m, now);
        assert_eq!(m.load(0).0, None, "nothing old passes for new");
        m.refresh(false, &[false]);
        assert_eq!(m.load(0).0, Some(42.0));
        assert_eq!(m.generation(), generation);
    }

    #[test]
    fn a_card_that_wakes_up_gets_a_worker_that_may_open_it() {
        let awake = |cards: &[usize]| Awake::Only {
            of: 2,
            cards: cards.to_vec(),
        };
        let mut m = NvmlMonitor::new(|| fake("ok"), || Some("driver".into()));
        m.wait_ready(START_TIMEOUT, &awake(&[0]));
        assert!(m.ready());
        assert_eq!(util(&mut m), Some(50.0));
        let now = Instant::now();
        m.tick(now, false, &awake(&[0, 1]));
        assert!(m.starting());
        assert_eq!(m.load(0).0, Some(50.0), "the first card keeps its readings");
        m.wait_ready(START_TIMEOUT, &awake(&[0, 1]));
        assert_eq!(m.devices().len(), 2);
        assert_eq!((m.load(0).0, m.load(1).0), (Some(50.0), None));
        // Falling asleep again needs no new one.
        m.tick(now, false, &awake(&[1]));
        assert!(m.ready());
        // Nor does one go on loading for nobody.
        m.tick(now, true, &awake(&[1]));
        assert!(m.starting());
        m.tick(now, false, &awake(&[]));
        assert!(!m.starting() && !m.ready());
    }

    #[test]
    fn a_silent_device_keeps_its_readings_for_a_while() {
        let mut m = monitor(|| fake("gone"));
        assert_eq!(util(&mut m), Some(50.0));
        assert!(!frozen(&m));
        assert_eq!(util(&mut m), Some(50.0));
        assert!(frozen(&m) && m.ready());
        m.silent[0] = Some(Instant::now().checked_sub(HOLD).unwrap());
        m.tick(Instant::now(), false, &Awake::All);
        assert_eq!(util(&mut m), None);
        assert!(frozen(&m), "still to be told");
        m.quick(&[0]);
        assert!(!frozen(&m));

        // Also one that has never given any reading.
        let mut m = monitor(|| fake("gone"));
        m.asked = Some((Instant::now(), vec![0]));
        m.absorb(Reply::Quick(vec![Quick::default()]));
        assert!(frozen(&m) && m.load(0).0.is_none());
    }

    #[test]
    fn notices_a_worker_that_dies_between_requests() {
        let mut m = monitor(|| fake("ok"));
        let State::Ready(w) = &mut m.state else {
            panic!("not ready")
        };
        w.kill();
        let deadline = Instant::now() + START_TIMEOUT;
        while !frozen(&m) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            m.tick(Instant::now(), false, &Awake::All);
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
        m.tick(now, false, &Awake::All);
        assert!(matches!(m.state, State::Off), "checked too often");
        now += DRIVER_CHECK;
        settle(&mut m, now);
        assert!(matches!(m.state, State::Ready(_)));
        assert_eq!(util(&mut m), Some(50.0));

        // Replaced, then changed adapters, then removed.
        VERSION.store(2, Ordering::SeqCst);
        now += DRIVER_CHECK;
        m.tick(now, false, &Awake::All);
        assert!(matches!(m.state, State::Starting(_)), "a fresh worker");
        assert!(frozen(&m));
        settle(&mut m, now);
        assert_eq!(util(&mut m), Some(50.0));
        assert!(!frozen(&m));
        m.tick(now, true, &Awake::All);
        assert!(matches!(m.state, State::Starting(_)), "a fresh worker");
        settle(&mut m, now);
        assert!(matches!(m.state, State::Ready(_)));
        VERSION.store(0, Ordering::SeqCst);
        now += DRIVER_CHECK;
        settle(&mut m, now);
        assert!(matches!(m.state, State::Off));
        m.tick(now + HOLD, false, &Awake::All);
        assert!(m.devices().is_empty());
    }
}
