//! Opt-in frame statistics for diagnosing UI CPU use.
//!
//! `FLANAGER_PERF=1` logs frames per second and per-frame CPU time every
//! 10 s. `FLANAGER_PERF=hover` also feeds the UI synthetic pointer movement
//! every frame, and `FLANAGER_PERF=scroll` synthetic mouse-wheel scrolling,
//! which reproduce the cost of using the window without touching the real
//! mouse.

use std::time::{Duration, Instant};

use eframe::egui;

const REPORT_EVERY: Duration = Duration::from_secs(10);

pub struct Perf {
    enabled: bool,
    hover: bool,
    scroll: bool,
    since: Instant,
    frames: u32,
    update: Duration,
    update_max: Duration,
    frame_cpu: f64,
    frame_cpu_max: f32,
    phase: f32,
    prev_slept: Duration,
}

impl Perf {
    pub fn from_env() -> Self {
        let v = std::env::var("FLANAGER_PERF").unwrap_or_default();
        let hover = v.eq_ignore_ascii_case("hover");
        let scroll = v.eq_ignore_ascii_case("scroll");
        Self {
            enabled: hover || scroll || matches!(v.as_str(), "1" | "true" | "yes"),
            hover,
            scroll,
            since: Instant::now(),
            frames: 0,
            update: Duration::ZERO,
            update_max: Duration::ZERO,
            frame_cpu: 0.0,
            frame_cpu_max: 0.0,
            phase: 0.0,
            prev_slept: Duration::ZERO,
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Synthetic pointer movement across the window (hover mode), or
    /// mouse-wheel scrolling over the lower half, where the process table is
    /// (scroll mode).
    pub fn inject(&mut self, raw: &mut egui::RawInput) {
        if self.scroll {
            let rect = raw.screen_rect.unwrap_or(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1360.0, 860.0),
            ));
            self.phase += 1.0;
            raw.events.push(egui::Event::PointerMoved(
                rect.center() + egui::vec2(0.0, rect.height() * 0.3),
            ));
            // Down for two seconds, then back up, so the table keeps moving.
            let dir = if (self.phase as u32 / 120).is_multiple_of(2) {
                -1.0
            } else {
                1.0
            };
            raw.events.push(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, 20.0 * dir),
                modifiers: egui::Modifiers::NONE,
            });
            return;
        }
        if !self.hover {
            return;
        }
        let rect = raw.screen_rect.unwrap_or(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1360.0, 860.0),
        ));
        self.phase += 0.02;
        let p = rect.center()
            + egui::vec2(
                self.phase.cos() * rect.width() * 0.4,
                (self.phase * 1.7).sin() * rect.height() * 0.4,
            );
        raw.events.push(egui::Event::PointerMoved(p));
    }

    /// Record one frame. `update` is the time spent in `App::update`
    /// after frame pacing slept for `slept`; `prev_frame_cpu` is eframe's
    /// time for the previous whole frame (update plus tessellation and GPU
    /// submission, without vsync waits), which includes that frame's pacing
    /// sleep.
    pub fn frame(
        &mut self,
        ctx: &egui::Context,
        update: Duration,
        slept: Duration,
        prev_frame_cpu: Option<f32>,
    ) {
        if !self.enabled {
            return;
        }
        let prev_frame_cpu = prev_frame_cpu.map(|c| (c - self.prev_slept.as_secs_f32()).max(0.0));
        self.prev_slept = slept;
        if self.hover || self.scroll {
            ctx.request_repaint();
        }
        self.frames += 1;
        self.update += update;
        self.update_max = self.update_max.max(update);
        if let Some(c) = prev_frame_cpu {
            self.frame_cpu += c as f64;
            self.frame_cpu_max = self.frame_cpu_max.max(c);
        }
        let elapsed = self.since.elapsed();
        if elapsed >= REPORT_EVERY {
            let n = self.frames.max(1) as f64;
            tracing::info!(
                "perf: {:.1} frames/s, update avg {:.2} ms max {:.2} ms, frame cpu avg {:.2} ms max {:.2} ms, ui thread busy {:.1}%",
                self.frames as f64 / elapsed.as_secs_f64(),
                self.update.as_secs_f64() * 1000.0 / n,
                self.update_max.as_secs_f64() * 1000.0,
                self.frame_cpu * 1000.0 / n,
                self.frame_cpu_max * 1000.0,
                self.frame_cpu / elapsed.as_secs_f64() * 100.0,
            );
            self.since = Instant::now();
            self.frames = 0;
            self.update = Duration::ZERO;
            self.update_max = Duration::ZERO;
            self.frame_cpu = 0.0;
            self.frame_cpu_max = 0.0;
        }
    }
}

/// Names the view to open the app on.
pub const VIEW_ENV: &str = "FLANAGER_VIEW";

/// `FLANAGER_VIEW=<view>[@<host id>]` opens the app on a view, for
/// screenshots and benchmarks of a view without clicking through to it, and
/// to carry on where the app was (see [`crate::window`]).
/// Views: `overview`, `processes`, `hardware`, `containers`, `fleet`.
pub fn start_view() -> Option<(String, Option<String>)> {
    let v = std::env::var(VIEW_ENV).ok()?;
    let v = v.trim().to_ascii_lowercase();
    if v.is_empty() {
        return None;
    }
    Some(match v.split_once('@') {
        Some((view, host)) => (view.to_string(), Some(host.to_string())),
        None => (v, None),
    })
}
