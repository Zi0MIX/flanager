//! flanager native desktop UI (eframe/egui on wgpu).

use std::path::PathBuf;

mod app;
mod attention;
mod fleet;
mod fleet_table;
mod local;
mod model;
mod net;
mod overview;
mod perf;
mod processes;
mod repaint;
mod sidebar;
mod theme;
mod ufmt;
mod updates;
mod views;
mod widgets;

use flanager_proto::config::{ClientConfig, ConfigError};

#[derive(Debug, thiserror::Error)]
pub enum UiError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("cannot start: {0}")]
    Io(#[from] std::io::Error),
    #[error("cannot open a window: {0}")]
    Graphics(String),
}

impl UiError {
    pub fn exit_code(&self) -> u8 {
        match self {
            UiError::Config(_) => 2,
            UiError::Io(_) | UiError::Graphics(_) => 1,
        }
    }
}

/// Simple generated window icon: a rounded square with three "host" bars.
fn icon() -> eframe::egui::IconData {
    let n = 64usize;
    let mut rgba = vec![0u8; n * n * 4];
    for y in 0..n {
        for x in 0..n {
            let i = (y * n + x) * 4;
            let (cx, cy) = (x as f32 - 31.5, y as f32 - 31.5);
            let r = 12.0;
            let dx = (cx.abs() - (32.0 - r)).max(0.0);
            let dy = (cy.abs() - (32.0 - r)).max(0.0);
            if dx * dx + dy * dy > r * r {
                continue;
            }
            let (mut cr, mut cg, mut cb) = (0x1d, 0x23, 0x2c);
            for (k, (h, col)) in [
                (30, (0x4c, 0x9a, 0xff)),
                (42, (0x3d, 0xd6, 0x8c)),
                (22, (0xff, 0xb3, 0x47)),
            ]
            .iter()
            .enumerate()
            {
                let bx = 14 + k * 13;
                if x >= bx && x < bx + 9 && y >= 50 - h && y < 50 {
                    (cr, cg, cb) = *col;
                }
            }
            rgba[i..i + 4].copy_from_slice(&[cr, cg, cb, 255]);
        }
    }
    eframe::egui::IconData {
        rgba,
        width: n as u32,
        height: n as u32,
    }
}

/// Open the desktop UI. `config`: explicit flanager.toml (must exist), or
/// `None` for the default location (optional: without it only this machine
/// is shown, and the file is picked up as soon as it is created).
/// Set when `run` starts; the first frame logs the time since then.
pub(crate) static STARTED: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

pub fn run(config: Option<PathBuf>) -> Result<(), UiError> {
    let _ = STARTED.set(std::time::Instant::now());
    let config_path = config.clone();
    let (cfg, watch, banner) = match config {
        Some(p) => (ClientConfig::load(&p)?, Some(p), None),
        None => match flanager_proto::config::default_path() {
            Some(p) if p.exists() => (ClientConfig::load(&p)?, Some(p), None),
            Some(p) => (
                ClientConfig::default(),
                Some(p.clone()),
                Some(format!(
                    "No configuration at {}; showing this machine only. Create it (e.g. with `flanager import-fleet`) and hosts appear automatically.",
                    p.display()
                )),
            ),
            None => (ClientConfig::default(), None, None),
        },
    };

    // One backend at a time, cheapest first. Measured with the memory hint
    // below (Task Manager memory, CPU while the pointer moves at 60 Hz):
    // on Windows DX12 stayed near 80-110 MB on NVIDIA and Intel, Vulkan used
    // 60 MB on Intel but 130 MB on NVIDIA, and OpenGL, which wgpu drives by
    // copying every frame and waiting in SwapBuffers, cost the most CPU. It
    // stays as the last resort for VMs and old GPUs. `WGPU_BACKEND`
    // overrides the order.
    let attempts: Vec<wgpu::Backends> = match wgpu::Backends::from_env() {
        Some(b) => vec![b],
        None if cfg!(windows) => vec![
            wgpu::Backends::DX12,
            wgpu::Backends::VULKAN,
            wgpu::Backends::GL,
        ],
        None => vec![wgpu::Backends::VULKAN, wgpu::Backends::GL],
    };
    let banner = updates::finished_message().or(banner);
    let mut payload = Some((cfg, watch, banner));
    let mut last_err = String::new();
    for (i, backends) in attempts.iter().enumerate() {
        let mut startup_err: Option<std::io::Error> = None;
        let mut created = false;
        let result = eframe::run_native(
            "flanager",
            native_options(*backends),
            Box::new(|cc| {
                created = true;
                let (cfg, watch, banner) = payload.take().expect("app created once");
                let build = |rp| fleet::Fleet::new(cfg, watch, rp);
                match app::FlanagerApp::new(cc, build, banner, config_path.clone()) {
                    Ok(app) => Ok(Box::new(app)),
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

fn native_options(backends: wgpu::Backends) -> eframe::NativeOptions {
    use eframe::egui_wgpu::{WgpuConfiguration, WgpuSetup, WgpuSetupCreateNew};
    let mut setup = WgpuSetupCreateNew::default();
    setup.instance_descriptor.backends = backends;
    // A monitor has no use for the discrete GPU; don't wake it on laptops.
    setup.power_preference =
        wgpu::PowerPreference::from_env().unwrap_or(wgpu::PowerPreference::LowPower);
    // wgpu's default memory hint reserves large blocks for games; with it the
    // UI held 250 MB (Vulkan) to 480 MB (DX12) of mostly empty GPU heaps.
    let default_device = setup.device_descriptor.clone();
    setup.device_descriptor = std::sync::Arc::new(move |adapter| wgpu::DeviceDescriptor {
        memory_hints: wgpu::MemoryHints::MemoryUsage,
        ..default_device(adapter)
    });
    eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        wgpu_options: WgpuConfiguration {
            wgpu_setup: WgpuSetup::CreateNew(setup),
            // One frame in flight: the UI never needs more, and every extra
            // swapchain image is memory and input lag.
            desired_maximum_frame_latency: Some(1),
            ..Default::default()
        },
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("flanager")
            .with_app_id("flanager")
            .with_inner_size([1360.0, 860.0])
            .with_min_inner_size([760.0, 420.0])
            .with_icon(icon()),
        ..Default::default()
    }
}
