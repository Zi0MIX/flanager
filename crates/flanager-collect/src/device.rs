//! Readings that go through a hardware driver, on a thread of their own.
//!
//! A driver that is being replaced, reset or is simply broken can keep a
//! system call waiting for seconds or for good. The sampler therefore never
//! makes such calls itself: it asks a [`DeviceThread`], waits briefly, and
//! without an answer shows that device's last readings while everything else
//! goes on. Vendor libraries, which can crash the process they are loaded
//! in, need more: they run in a child process (see [`crate::gpu::worker`]).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

/// How long the last readings of a silent device stay on screen. Long enough
/// for a driver update, short enough not to pass for live data.
pub(crate) const HOLD: Duration = Duration::from_secs(30);
/// How long a sample may wait for a device.
pub(crate) const ANSWER_WAIT: Duration = Duration::from_secs(1);
/// The first answer includes opening the device and has nothing to fall back
/// on, so it may take longer.
pub(crate) const FIRST_WAIT: Duration = Duration::from_secs(5);
/// An answer that comes after its wait is still worth showing for this long.
const LATE: Duration = Duration::from_secs(5);
/// Pause before a reader that panicked is started again.
const RESTART: Duration = Duration::from_secs(5);

static HELPERS: AtomicBool = AtomicBool::new(false);

/// Allow this program to be started again as a helper process. Only call
/// this in a program that routes every helper command (`gpu-worker`,
/// `ryzen-worker`): any other would run its normal work in the helper, which
/// would start a helper of its own, and so on without end.
pub fn enable_helpers() {
    HELPERS.store(true, Ordering::Relaxed);
}

pub(crate) fn helpers_enabled() -> bool {
    HELPERS.load(Ordering::Relaxed)
}

/// What a [`DeviceThread`] can be asked.
pub(crate) trait Request: Send + 'static {
    /// Requests of the same kind have answers that can stand in for each
    /// other.
    fn kind(&self) -> u8 {
        0
    }
}

/// Answers requests; built on the thread it runs on.
pub(crate) type Reader<Rq, Rs> = Box<dyn FnMut(Rq) -> Rs>;

/// Requests, and answers with the time they were given.
type Link<Rq, Rs> = (mpsc::Sender<Rq>, mpsc::Receiver<(Instant, Rs)>);

pub(crate) struct DeviceThread<Rq, Rs> {
    name: &'static str,
    open: fn() -> Reader<Rq, Rs>,
    link: Option<Link<Rq, Rs>>,
    start_at: Instant,
    /// The kind of the last request, if it has not been answered yet.
    busy: Option<u8>,
}

impl<Rq: Request, Rs: Send + 'static> DeviceThread<Rq, Rs> {
    pub fn new(name: &'static str, open: fn() -> Reader<Rq, Rs>) -> Self {
        Self {
            name,
            open,
            link: None,
            start_at: Instant::now(),
            busy: None,
        }
    }

    /// The answer to `request`, or `None` when the device does not give one
    /// within `wait`. A device that always takes longer is one answer behind.
    /// While an earlier request is still stuck, returns at once.
    pub fn ask(&mut self, request: Rq, wait: Duration) -> Option<Rs> {
        if self.link.is_none() {
            if Instant::now() < self.start_at {
                return None;
            }
            self.start();
        }
        let (tx, rx) = self.link.as_ref()?;
        let kind = request.kind();
        let mut late = None;
        if let Some(asked) = self.busy {
            match rx.try_recv() {
                Ok((at, answer)) => {
                    late = (asked == kind && at.elapsed() < LATE).then_some(answer);
                    self.busy = None;
                }
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => return self.stopped(),
            }
        }
        if tx.send(request).is_err() {
            return self.stopped();
        }
        match rx.recv_timeout(wait) {
            Ok((_, answer)) => Some(answer),
            Err(RecvTimeoutError::Timeout) => {
                self.busy = Some(kind);
                if late.is_none() {
                    tracing::warn!("{}: no answer within {wait:?}", self.name);
                }
                late
            }
            Err(RecvTimeoutError::Disconnected) => self.stopped(),
        }
    }

    fn start(&mut self) {
        let (tx, requests) = mpsc::channel();
        let (answers, rx) = mpsc::channel();
        let open = self.open;
        let spawned = std::thread::Builder::new()
            .name(self.name.into())
            .spawn(move || {
                let mut read = open();
                for request in requests {
                    let answer = read(request);
                    if answers.send((Instant::now(), answer)).is_err() {
                        break;
                    }
                }
            });
        self.busy = None;
        match spawned {
            Ok(_) => self.link = Some((tx, rx)),
            Err(e) => {
                tracing::warn!("{}: cannot start: {e}", self.name);
                self.start_at = Instant::now() + RESTART;
            }
        }
    }

    /// The thread panicked (the panic hook has logged it).
    fn stopped(&mut self) -> Option<Rs> {
        self.link = None;
        self.start_at = Instant::now() + RESTART;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(20);

    /// How long the "driver" blocks, and the kind of the request.
    struct Block(u64, u8);

    impl Request for Block {
        fn kind(&self) -> u8 {
            self.1
        }
    }

    impl Request for u32 {}

    fn blocking() -> Reader<Block, u64> {
        Box::new(|Block(ms, _)| {
            std::thread::sleep(Duration::from_millis(ms));
            ms
        })
    }

    #[test]
    fn a_stuck_device_costs_one_short_wait_and_recovers() {
        let mut d = DeviceThread::new("test", blocking);
        assert_eq!(d.ask(Block(0, 0), LONG), Some(0));
        assert_eq!(d.ask(Block(600, 0), Duration::from_millis(10)), None);
        // Still stuck: no further waiting, whatever the limit.
        let t = Instant::now();
        assert_eq!(d.ask(Block(1, 0), LONG), None);
        assert!(t.elapsed() < Duration::from_millis(400));
        // Once it answers, a current answer is preferred to the late one.
        std::thread::sleep(Duration::from_millis(900));
        assert_eq!(d.ask(Block(2, 0), LONG), Some(2));
    }

    #[test]
    fn a_slow_device_is_one_answer_behind() {
        let short = Duration::from_millis(10);
        let mut d = DeviceThread::new("test", blocking);
        assert_eq!(d.ask(Block(200, 0), short), None);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(d.ask(Block(201, 0), short), Some(200));
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(d.ask(Block(202, 1), short), None, "another kind");
    }

    #[test]
    fn a_panicking_reader_is_started_again() {
        let mut d = DeviceThread::new("test", || {
            Box::new(|n: u32| {
                assert_ne!(n, 13, "expected by the test");
                n
            })
        });
        assert_eq!(d.ask(1, LONG), Some(1));
        assert_eq!(d.ask(13, LONG), None);
        assert_eq!(d.ask(1, LONG), None, "restarted at once");
        d.start_at = Instant::now();
        assert_eq!(d.ask(1, LONG), Some(1));
    }
}
