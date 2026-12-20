//! Repaint requests from background tasks, throttled while minimized so an
//! idle or hidden window costs almost nothing.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Normal delay for coalescing repaints across hosts.
const DATA_REPAINT_DELAY: Duration = Duration::from_millis(200);

#[derive(Clone, Default)]
pub struct Repainter {
    ctx: Option<eframe::egui::Context>,
    hidden: Arc<AtomicBool>,
    loaded: Arc<AtomicBool>,
}

impl Repainter {
    pub fn new(ctx: eframe::egui::Context) -> Self {
        Self {
            ctx: Some(ctx),
            ..Default::default()
        }
    }

    /// Status, inspection and action responses retain their ordinary latency.
    pub fn request(&self) {
        self.schedule(false);
    }

    pub fn data(&self) {
        self.schedule(true);
    }

    fn delay(&self, data: bool) -> Duration {
        if self.hidden.load(Ordering::Relaxed) {
            Duration::from_secs(5)
        } else if data && self.loaded.load(Ordering::Relaxed) {
            Duration::from_secs(1)
        } else {
            DATA_REPAINT_DELAY
        }
    }

    fn schedule(&self, data: bool) {
        if let Some(ctx) = &self.ctx {
            // egui coalesces delayed requests against the earliest deadline.
            // User input still wakes the window immediately.
            ctx.request_repaint_after(self.delay(data));
        }
    }

    pub fn set_loaded(&self, loaded: bool) {
        self.loaded.store(loaded, Ordering::Relaxed);
    }

    pub fn set_hidden(&self, hidden: bool) {
        self.hidden.store(hidden, Ordering::Relaxed);
    }
}

/// Driven solely by already-collected local CPU samples. Duration thresholds
/// are independent of subscriptions, host count and the UI frame rate.
#[derive(Default)]
pub struct LoadWatch {
    busy: bool,
    since: Option<Instant>,
    previous: Option<Instant>,
}

impl LoadWatch {
    pub fn observe(&mut self, now: Instant, pct: f32) -> bool {
        if self
            .previous
            .replace(now)
            .is_some_and(|last| now.duration_since(last) > Duration::from_secs(10))
        {
            self.since = None;
            self.busy = false;
        }
        let (crossed, seconds) = if self.busy {
            (pct <= 80., 5)
        } else {
            (pct >= 90., 3)
        };
        if crossed {
            let since = self.since.get_or_insert(now);
            if now.duration_since(*since) >= Duration::from_secs(seconds) {
                self.busy = !self.busy;
                self.since = None;
            }
        } else {
            self.since = None;
        }
        self.busy
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sustained_pressure_only_slows_data_and_recovers_without_flapping() {
        let start = Instant::now();
        let mut watch = LoadWatch::default();
        let repaint = Repainter::default();
        let mut tick = |sec, pct| {
            repaint.set_loaded(watch.observe(start + Duration::from_secs(sec), pct));
            repaint.delay(true).as_millis()
        };
        assert_eq!(tick(0, 98.), 200);
        assert_eq!(tick(2, 89.), 200);
        assert_eq!(tick(3, 92.), 200);
        assert_eq!(tick(6, 90.), 1000);
        assert_eq!(repaint.delay(false), DATA_REPAINT_DELAY);
        assert_eq!(tick(7, 70.), 1000);
        assert_eq!(tick(9, 85.), 1000);
        assert_eq!(tick(10, 80.), 1000);
        assert_eq!(tick(14, 79.), 1000);
        assert_eq!(tick(15, 77.), 200);
        assert_eq!(tick(16, 97.), 200);
        assert_eq!(tick(30, 97.), 200);
        repaint.set_hidden(true);
        assert_eq!(tick(33, 97.), 5000);
    }

    #[test]
    fn egui_coalesces_data_but_allows_earlier_action_and_input() {
        let ctx = eframe::egui::Context::default();
        let repaint = Repainter::new(ctx.clone());
        repaint.set_loaded(true);
        let (tx, rx) = std::sync::mpsc::channel();
        ctx.set_request_repaint_callback(move |info| tx.send(info.delay).unwrap());
        // Let egui's initial layout passes settle before measuring wakeups.
        for _ in 0..4 {
            let _ = ctx.run(Default::default(), |_| {});
        }
        while rx.try_recv().is_ok() {}
        for _ in 0..20 {
            repaint.data();
        }
        // egui subtracts the predicted frame time from delayed requests.
        assert!(rx.try_recv().unwrap() > Duration::from_millis(900));
        assert!(rx.try_recv().is_err());
        repaint.request();
        assert!(rx.try_recv().unwrap() <= DATA_REPAINT_DELAY);
        ctx.request_repaint();
        assert!(rx.try_recv().unwrap().is_zero());
    }
}
