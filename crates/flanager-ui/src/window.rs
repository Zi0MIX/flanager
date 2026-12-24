//! The window around the app, and getting it back when the graphics driver
//! goes away.
//!
//! Drawing on a GPU loads its driver into this process, and a driver that is
//! updated or reset takes every open graphics device with it. eframe cannot
//! continue then: it panics while drawing or silently stops. Neither can a new
//! window in this process, because Windows gives a process no new device on a
//! card while any part of the old one is left, and wgpu leaves some. So the
//! program is started again and opens on the same view, in the same place.

use std::cell::{Cell, RefCell};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use eframe::egui::{self, Pos2, Vec2};

use crate::UiError;
use crate::app::FlanagerApp;
use crate::perf::VIEW_ENV;

/// Tells a restarted program about its predecessor, see [`Restart`].
const RESTART_ENV: &str = "FLANAGER_WINDOW";
/// Pause before the window is opened again, longer after every loss: the
/// driver needs it, and one that keeps failing must not make the window
/// flicker.
const PAUSE: Duration = Duration::from_secs(2);
/// How long to wait for a graphics card before settling for software
/// rendering, and then for one that a window can be opened on.
const CARD_WAIT: Duration = Duration::from_secs(60);
/// Give up when the window was lost more often than this within
/// `LOSS_PERIOD`.
const MAX_LOSSES: u64 = 5;
const LOSS_PERIOD: Duration = Duration::from_secs(300);
/// How long an update that is being sent or installed may delay a restart.
const UPDATE_WAIT: Duration = Duration::from_secs(300);

type Create = Box<dyn FnOnce(&eframe::CreationContext<'_>) -> std::io::Result<FlanagerApp>>;

/// Where the window was, to open the next one there.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Placement {
    position: Option<Pos2>,
    size: Option<Vec2>,
    maximized: bool,
    minimized: bool,
    focused: bool,
}

/// What a restarted program is told.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Restart {
    /// How often the window was lost since `since` (Unix time in seconds).
    losses: u64,
    since: u64,
    placement: Placement,
}

impl Restart {
    fn encode(&self) -> String {
        let p = &self.placement;
        let pos = p.position.unwrap_or(Pos2::new(f32::NAN, f32::NAN));
        let size = p.size.unwrap_or(Vec2::splat(f32::NAN));
        format!(
            "{} {} {} {} {} {} {} {} {}",
            self.losses,
            self.since,
            pos.x,
            pos.y,
            size.x,
            size.y,
            p.maximized as u8,
            p.minimized as u8,
            p.focused as u8
        )
    }

    fn decode(text: &str) -> Option<Self> {
        let v: Vec<&str> = text.split(' ').collect();
        let [losses, since, x, y, w, h, maximized, minimized, focused] = v[..] else {
            return None;
        };
        let pair = |a: &str, b: &str| -> Option<Option<(f32, f32)>> {
            let (a, b) = (a.parse::<f32>().ok()?, b.parse::<f32>().ok()?);
            Some((a.is_finite() && b.is_finite()).then_some((a, b)))
        };
        Some(Self {
            losses: losses.parse().ok()?,
            since: since.parse().ok()?,
            placement: Placement {
                position: pair(x, y)?.map(Pos2::from),
                size: pair(w, h)?.map(Vec2::from),
                maximized: maximized == "1",
                minimized: minimized == "1",
                focused: focused == "1",
            },
        })
    }

    /// The restart that follows `self` after another loss at `now`, or `None`
    /// when there have been too many.
    fn next(self, now: u64, placement: Placement) -> Option<Self> {
        let recent = self.losses > 0 && now.saturating_sub(self.since) < LOSS_PERIOD.as_secs();
        let next = Self {
            losses: if recent { self.losses + 1 } else { 1 },
            since: if recent { self.since } else { now },
            placement,
        };
        (next.losses <= MAX_LOSSES).then_some(next)
    }
}

/// Set from wgpu's callbacks when the device is gone.
#[derive(Clone, Default)]
struct Loss {
    lost: Arc<AtomicBool>,
    ctx: Arc<OnceLock<egui::Context>>,
}

impl Loss {
    fn report(&self, why: &str) {
        if !self.lost.swap(true, Ordering::SeqCst) {
            tracing::warn!("graphics device lost: {why}");
        }
        // The next frame closes the window.
        if let Some(ctx) = self.ctx.get() {
            ctx.request_repaint();
        }
    }

    fn happened(&self) -> bool {
        self.lost.load(Ordering::SeqCst)
    }
}

/// What is left of the window after the event loop.
#[derive(Clone, Default)]
struct Remains {
    /// The app, if the window was lost rather than closed.
    app: Rc<RefCell<Option<FlanagerApp>>>,
    placement: Rc<Cell<Placement>>,
    /// Our own code is running, so a panic is ours and not the renderer's.
    in_app: Rc<Cell<bool>>,
}

struct Window {
    app: Option<FlanagerApp>,
    remains: Remains,
    loss: Loss,
    minimize: bool,
}

impl eframe::App for Window {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if let Some(app) = &mut self.app {
            app.raw_input_hook(ctx, raw_input);
        }
    }

    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if self.loss.happened() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if std::mem::take(&mut self.minimize) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        }
        self.remember_placement(ctx);
        if let Some(app) = &mut self.app {
            self.remains.in_app.set(true);
            app.update(ctx, frame);
            self.remains.in_app.set(false);
        }
    }

    fn on_exit(&mut self) {
        if let Some(app) = &mut self.app
            && !self.loss.happened()
        {
            app.on_exit();
        }
    }
}

impl Window {
    fn remember_placement(&self, ctx: &egui::Context) {
        let mut p = self.remains.placement.get();
        ctx.input(|i| {
            let v = i.viewport();
            p.minimized = v.minimized.unwrap_or(false);
            p.focused = v.focused.unwrap_or(false);
            if !p.minimized {
                p.maximized = v.maximized.unwrap_or(false);
                // The size to restore to is the one before maximizing.
                if !p.maximized {
                    p.position = v.outer_rect.map(|r| r.min).or(p.position);
                    p.size = v.inner_rect.map(|r| r.size()).or(p.size);
                }
            }
        });
        self.remains.placement.set(p);
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        let renderer_panicked = std::thread::panicking() && !self.remains.in_app.get();
        if self.loss.happened() || renderer_panicked {
            *self.remains.app.borrow_mut() = self.app.take();
        }
    }
}

/// Show the app until its window is closed.
pub fn run(create: Create) -> Result<(), UiError> {
    // Not when an update has started this program: it inherits the variable
    // from a predecessor that had been restarted long before.
    let restart = std::env::var(RESTART_ENV)
        .ok()
        .filter(|_| std::env::var_os(flanager_update::elevate::RESTARTED_ENV).is_none())
        .and_then(|v| Restart::decode(&v));
    if let Some(r) = restart {
        wait_for_card(PAUSE * r.losses.clamp(1, MAX_LOSSES) as u32);
    }
    let remains = Remains::default();
    let placement = restart.map(|r| r.placement);
    let mut create = Some(create);
    let start = Instant::now();
    let result = loop {
        let opened = catch_unwind(AssertUnwindSafe(|| open(&mut create, &remains, placement)));
        // The app was not even created: the driver is not ready yet.
        let early = create.is_some() && !matches!(opened, Ok(Ok(())));
        if !early || restart.is_none() || start.elapsed() >= CARD_WAIT {
            break opened;
        }
        std::thread::sleep(PAUSE);
    };
    let Some(mut app) = remains.app.take() else {
        return result.unwrap_or_else(|panic| resume_unwind(panic));
    };

    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let next = restart
        .unwrap_or_default()
        .next(now, remains.placement.get())
        .ok_or_else(|| UiError::Graphics("the graphics driver keeps failing".into()))?;
    let start = Instant::now();
    loop {
        if app.restart_for_update() {
            return Ok(());
        }
        if !app.updating() || start.elapsed() >= UPDATE_WAIT {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    tracing::info!("starting again to get the window back");
    // The running file, even when an update has just replaced it on disk.
    #[cfg(target_os = "linux")]
    let mut cmd = Command::new("/proc/self/exe");
    #[cfg(not(target_os = "linux"))]
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args(std::env::args_os().skip(1))
        .env(RESTART_ENV, next.encode())
        .env(VIEW_ENV, app.view())
        .env_remove(flanager_update::elevate::RESTARTED_ENV)
        .spawn()?;
    Ok(())
}

/// Give the driver a moment, then wait until there is a graphics card: an
/// installation first takes the old driver away.
fn wait_for_card(pause: Duration) {
    std::thread::sleep(pause);
    let start = Instant::now();
    loop {
        if flanager_collect::graphics_card_present() {
            return;
        }
        if start.elapsed() > CARD_WAIT {
            tracing::warn!("no graphics card came back; trying without");
            return;
        }
        std::thread::sleep(PAUSE);
    }
}

/// Takes `create` once a window is there.
fn open(
    create: &mut Option<Create>,
    remains: &Remains,
    placement: Option<Placement>,
) -> Result<(), UiError> {
    let loss = Loss::default();
    let attempts = backends();
    let mut last_err = String::new();
    for (i, backends) in attempts.iter().enumerate() {
        let mut startup_err: Option<std::io::Error> = None;
        let mut created = false;
        let result = eframe::run_native(
            "flanager",
            native_options(*backends, &loss, placement),
            Box::new(|cc| {
                created = true;
                watch_device(cc, &loss);
                let create = create.take().expect("app created once");
                match create(cc) {
                    Ok(app) => Ok(Box::new(Window {
                        app: Some(app),
                        remains: remains.clone(),
                        loss: loss.clone(),
                        minimize: placement.is_some_and(|p| p.minimized),
                    })),
                    Err(e) => {
                        let msg = e.to_string();
                        startup_err = Some(e);
                        Err(msg.into())
                    }
                }
            }),
        );
        if let Some(e) = startup_err {
            return Err(UiError::Io(e));
        }
        match result {
            Ok(()) => return Ok(()),
            Err(e) if !created && i + 1 < attempts.len() => {
                tracing::info!(
                    "graphics backend {backends:?} unavailable ({e}); trying the next one"
                );
                last_err = e.to_string();
            }
            Err(e) => return Err(UiError::Graphics(e.to_string())),
        }
    }
    Err(UiError::Graphics(last_err))
}

/// One backend at a time, cheapest first. Measured with the memory hint
/// below (Task Manager memory, CPU while the pointer moves at 60 Hz):
/// on Windows DX12 stayed near 80-110 MB on NVIDIA and Intel, Vulkan used
/// 60 MB on Intel but 130 MB on NVIDIA, and OpenGL, which wgpu drives by
/// copying every frame and waiting in SwapBuffers, cost the most CPU. It
/// stays as the last resort for VMs and old GPUs. `WGPU_BACKEND`
/// overrides the order.
fn backends() -> Vec<wgpu::Backends> {
    match wgpu::Backends::from_env() {
        Some(b) => vec![b],
        None if cfg!(windows) => vec![
            wgpu::Backends::DX12,
            wgpu::Backends::VULKAN,
            wgpu::Backends::GL,
        ],
        None => vec![wgpu::Backends::VULKAN, wgpu::Backends::GL],
    }
}

fn watch_device(cc: &eframe::CreationContext<'_>, loss: &Loss) {
    let _ = loss.ctx.set(cc.egui_ctx.clone());
    let Some(rs) = &cc.wgpu_render_state else {
        return;
    };
    let i = rs.adapter.get_info();
    tracing::info!(
        "renderer: {:?} on {} ({:?}, driver {} {})",
        i.backend,
        i.name,
        i.device_type,
        i.driver,
        i.driver_info
    );
    let on_loss = loss.clone();
    rs.device.set_device_lost_callback(move |reason, message| {
        // `Destroyed` is an ordinary end.
        if reason == wgpu::DeviceLostReason::Unknown {
            on_loss.report(&message);
        }
    });
}

fn native_options(
    backends: wgpu::Backends,
    loss: &Loss,
    placement: Option<Placement>,
) -> eframe::NativeOptions {
    use eframe::egui_wgpu::{SurfaceErrorAction, WgpuConfiguration, WgpuSetup, WgpuSetupCreateNew};
    let mut setup = WgpuSetupCreateNew::default();
    setup.instance_descriptor.backends = backends;
    // A monitor has no use for the discrete GPU; don't wake it on laptops.
    setup.power_preference =
        wgpu::PowerPreference::from_env().unwrap_or(wgpu::PowerPreference::LowPower);
    // wgpu's default memory hint reserves large blocks for games; with it the
    // UI held 250 MB (Vulkan) to 480 MB (DX12) of mostly empty GPU heaps.
    let default_device = setup.device_descriptor.clone();
    setup.device_descriptor = Arc::new(move |adapter| wgpu::DeviceDescriptor {
        memory_hints: wgpu::MemoryHints::MemoryUsage,
        ..default_device(adapter)
    });
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("flanager")
        .with_app_id("flanager")
        .with_inner_size([1360.0, 860.0])
        .with_min_inner_size([760.0, 420.0])
        .with_icon(crate::icon());
    if let Some(p) = placement {
        if let Some(size) = p.size {
            viewport = viewport.with_inner_size(size);
        }
        if let Some(position) = p.position {
            viewport = viewport.with_position(position);
        }
        // Not in front of what the user is doing by now.
        viewport = viewport
            .with_maximized(p.maximized)
            .with_active(p.focused && !p.minimized);
    }
    let on_loss = loss.clone();
    eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        wgpu_options: WgpuConfiguration {
            wgpu_setup: WgpuSetup::CreateNew(setup),
            // One frame in flight: the UI never needs more, and every extra
            // swapchain image is memory and input lag.
            desired_maximum_frame_latency: Some(1),
            on_surface_error: Arc::new(move |e| match e {
                // The window changed under this frame, or is covered.
                wgpu::SurfaceError::Outdated | wgpu::SurfaceError::Timeout => {
                    SurfaceErrorAction::SkipFrame
                }
                wgpu::SurfaceError::Lost => SurfaceErrorAction::RecreateSurface,
                wgpu::SurfaceError::OutOfMemory | wgpu::SurfaceError::Other => {
                    on_loss.report(&e.to_string());
                    SurfaceErrorAction::SkipFrame
                }
            }),
            ..Default::default()
        },
        viewport,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restart_carries_the_placement() {
        let r = Restart {
            losses: 2,
            since: 1_800_000_000,
            placement: Placement {
                position: Some(Pos2::new(-1200.5, 40.0)),
                size: Some(Vec2::new(1360.0, 860.0)),
                maximized: true,
                minimized: false,
                focused: true,
            },
        };
        assert_eq!(Restart::decode(&r.encode()), Some(r));
        // Wayland does not tell where a window is.
        let unknown = Restart::default();
        assert_eq!(Restart::decode(&unknown.encode()), Some(unknown));
        assert_eq!(Restart::decode("1 2 3"), None);
        assert_eq!(Restart::decode("a b c d e f g h i"), None);
    }

    #[test]
    fn a_driver_that_keeps_failing_ends_the_restarts() {
        let mut r = Restart::default();
        for i in 1..=MAX_LOSSES {
            r = r.next(1000 + i, Placement::default()).unwrap();
            assert_eq!((r.losses, r.since), (i, 1001));
        }
        assert_eq!(r.next(1010, Placement::default()), None);
        // One loss now and then is fine for ever.
        let later = r.next(1001 + LOSS_PERIOD.as_secs(), Placement::default());
        assert_eq!(later.unwrap().losses, 1);
    }
}
