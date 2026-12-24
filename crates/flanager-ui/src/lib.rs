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
mod restart;
mod sidebar;
mod theme;
mod ufmt;
mod updates;
mod views;
mod widgets;
mod window;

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

    let banner = updates::finished_message().or(banner);
    window::run(Box::new(move |cc| {
        let build = |rp| fleet::Fleet::new(cfg, watch, rp);
        app::FlanagerApp::new(cc, build, banner, config_path)
    }))
}
