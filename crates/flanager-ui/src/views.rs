//! Host rows shared by the fleet matrix and the fleet table, the Hardware
//! and Containers tabs, the per-core strips and the connection block shown
//! for a host that is not connected.

#[cfg(test)]
mod hardware_tests;
mod ryzen;

use std::collections::HashMap;
use std::sync::Arc;

use eframe::egui::{self, Align2, Color32, RichText, Sense, Ui, Vec2};
use egui_extras::{Column, TableBuilder};

use flanager_proto::{HostDetail, HostSummary, OsKind, ProcessContext};

use crate::attention::{self, Finding, Mark, Severity, Target};
use crate::model::{ConnState, Freshness, HostState};
use crate::theme::tokens;
use crate::ufmt;
use crate::widgets::{
    Gauge, LINE, Status, block_title, block_title_marked, cell_text, dim, gauges, kv_line, matrix,
    mcol, mono_font, paint_meter, paint_status, paint_text, severity_color, stats,
};

/// Point-in-time copy of what the host list and fleet table display.
#[derive(Clone)]
pub struct HostRow {
    pub idx: usize,
    /// Parent display name, host id and kind of guest (if any).
    pub parent: Option<(String, String, &'static str)>,
    pub depth: usize,
    /// Tree guides that cross the bottom edge of this row.
    pub guides: [bool; 3],
    pub id: String,
    pub name: String,
    pub os: Option<OsKind>,
    pub conn: ConnState,
    pub fresh: Freshness,
    pub status: Status,
    pub endpoint: Option<String>,
    pub latest: Option<HostSummary>,
    pub mem_total: Option<u64>,
    pub seen_ago: Option<u64>,
    pub tags: Vec<String>,
    pub error: Option<String>,
    /// Sustained capacity flags from the host's watch.
    pub ram_level: Option<Severity>,
    pub gpu_mem_level: Option<Severity>,
    /// Logical processors, once the host has said.
    pub cores: Option<u16>,
    /// Every graphics card the host last described was powered down.
    pub gpu_asleep: bool,
}

impl HostRow {
    pub fn from_state(
        idx: usize,
        s: &HostState,
        now: std::time::Instant,
        watch: Option<&attention::HostWatch>,
    ) -> Self {
        let os = s.info.as_ref().map(|i| i.os_kind).or_else(|| {
            if s.entry.tags.iter().any(|t| t == "windows") {
                Some(OsKind::Windows)
            } else if s.entry.tags.iter().any(|t| t == "linux") {
                Some(OsKind::Linux)
            } else {
                None
            }
        });
        let fresh = s.freshness(now);
        Self {
            idx,
            parent: None,
            depth: 0,
            guides: [false; 3],
            id: s.entry.id.clone(),
            name: s.entry.display.clone(),
            os,
            endpoint: match &s.conn {
                ConnState::Online { endpoint } => Some(endpoint.clone()),
                _ => None,
            },
            status: Status::of(&s.conn, fresh),
            conn: s.conn.clone(),
            fresh,
            latest: s.latest.clone(),
            mem_total: s.total_mem(),
            seen_ago: s.seconds_since_seen(),
            tags: s.entry.tags.clone(),
            error: s.last_error.clone(),
            ram_level: watch.and_then(|w| w.ram_level()),
            gpu_mem_level: watch.and_then(|w| w.gpu_mem_level()),
            cores: s.info.as_ref().map(|i| i.logical_cores),
            gpu_asleep: s.detail.as_ref().is_some_and(|d| gpus_asleep(d)),
        }
    }

    /// The latest summary, when it describes the host now.
    pub fn current(&self) -> Option<&HostSummary> {
        self.latest
            .as_ref()
            .filter(|_| self.fresh == Freshness::Live)
    }

    pub fn ram_pct(&self) -> Option<f32> {
        let s = self.current()?;
        let t = self.mem_total.filter(|t| *t > 0)?;
        Some(s.mem_used_bytes as f32 / t as f32 * 100.0)
    }

    pub fn gpu_mem(&self) -> Option<(u64, u64)> {
        let s = self.current()?;
        s.gpu_vram_used_bytes
            .zip(s.gpu_vram_total_bytes)
            .filter(|(_, t)| *t > 0)
    }

    pub fn gpu_mem_pct(&self) -> Option<f32> {
        self.gpu_mem().map(|(u, t)| u as f32 / t as f32 * 100.0)
    }

    /// Short state text and its colour: "Live", "No data · 12s",
    /// "Offline · 3h ago".
    pub fn state_text(&self) -> (String, Color32) {
        state_text(&self.conn, self.fresh, self.seen_ago)
    }
}

/// The host has graphics cards and none of them is awake: each is named in
/// a note that says it is powered down.
pub fn gpus_asleep(d: &HostDetail) -> bool {
    let asleep = d
        .notes
        .iter()
        .filter(|n| flanager_collect::gpu::is_asleep_note(n))
        .count();
    asleep > 0 && d.gpus.iter().all(|g| g.util_pct.is_none())
}

pub fn state_text(conn: &ConnState, fresh: Freshness, seen_ago: Option<u64>) -> (String, Color32) {
    let t = tokens();
    match conn {
        ConnState::AuthFailed { .. } => ("Refused".into(), t.bad),
        ConnState::Connecting => ("Connecting".into(), t.muted),
        ConnState::Offline => match seen_ago {
            Some(a) => (format!("Offline · {}", ufmt::ago(a)), t.stale),
            None => ("Offline · never seen".into(), t.stale),
        },
        ConnState::Local | ConnState::Online { .. } => match fresh {
            Freshness::Live => (
                if matches!(conn, ConnState::Local) {
                    "Local".into()
                } else {
                    "Live".into()
                },
                t.ok,
            ),
            Freshness::Waiting(_) => ("Waiting for data".into(), t.muted),
            Freshness::Stale(s) => (format!("No data · {}", ufmt::duration(s)), t.warn),
            Freshness::Down => ("Offline".into(), t.stale),
        },
    }
}

pub fn os_label(os: Option<OsKind>) -> &'static str {
    match os {
        Some(OsKind::Windows) => "Windows",
        Some(OsKind::Linux) => "Linux",
        None => "",
    }
}

/// Colour for a capacity percentage: warn/bad past the thresholds.
pub fn capacity_color(pct: f32, warn: f32, bad: f32, normal: Color32) -> Color32 {
    attention::capacity_level(pct, warn, bad).map_or(normal, severity_color)
}

/// Brightness by utilization: a dim hue at idle, full at 100%.
pub fn load_shade(color: Color32, pct: f32) -> Color32 {
    color.gamma_multiply(0.45 + 0.55 * (pct / 100.0).clamp(0.0, 1.0))
}

/// Per-core utilization tiles painted in one rect. Shows up to `max_rows`
/// rows; the rest are summarised in a note.
pub fn core_strip(ui: &mut Ui, cores: &[f32], max_rows: usize) {
    let t = tokens();
    let n = cores.len();
    if n == 0 {
        ui.label(dim("No per-core data"));
        return;
    }
    let w = ui.available_width();
    let gap = 3.0;
    let per_row = if n <= 8 {
        n
    } else if n <= 16 {
        8
    } else {
        (((w + gap) / (20.0 + gap)) as usize).clamp(8, 16)
    };
    let rows = n.div_ceil(per_row).min(max_rows.max(1));
    let shown = (rows * per_row).min(n);
    let tile_h = 22.0;
    let tile_w = (w - gap * (per_row as f32 - 1.0)) / per_row as f32;
    let h = rows as f32 * tile_h + (rows as f32 - 1.0) * gap;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, h), Sense::hover());
    let p = ui.painter();
    let font = mono_font(10.5);
    let tile = |i: usize| {
        let (r, c) = (i / per_row, i % per_row);
        egui::Rect::from_min_size(
            rect.min + Vec2::new(c as f32 * (tile_w + gap), r as f32 * (tile_h + gap)),
            Vec2::new(tile_w, tile_h),
        )
    };
    for (i, v) in cores.iter().take(shown).enumerate() {
        let r = tile(i);
        p.rect_filled(r, 2, t.inset);
        let f = (v / 100.0).clamp(0.0, 1.0);
        if f > 0.0 {
            let mut fill = r;
            fill.set_top(r.bottom() - r.height() * f);
            p.rect_filled(fill, 2, load_shade(t.cpu, *v).gamma_multiply(0.75));
        }
        let color = if *v < 3.0 { t.faint } else { t.text };
        p.text(
            r.center(),
            Align2::CENTER_CENTER,
            format!("{v:.0}"),
            font.clone(),
            color,
        );
    }
    if let Some(pos) = resp.hover_pos()
        && let Some(i) = (0..shown).find(|i| tile(*i).contains(pos))
    {
        resp.on_hover_text_at_pointer(format!("Core {i}: {:.1}%", cores[i]));
    }
    if shown < n {
        ui.label(dim(format!("{} more cores in Hardware", n - shown)).small());
    }
}

/// The processor's vital signs, from whichever source the host has.
pub struct CpuVitals {
    pub temp: Option<f32>,
    /// Temperature at which the processor throttles.
    pub limit: Option<f32>,
    pub watts: Option<f32>,
    pub mhz: Option<f32>,
    pub volts: Option<f32>,
}

impl CpuVitals {
    pub fn of(latest: Option<&HostSummary>, d: Option<&HostDetail>) -> Self {
        let ryzen = d.and_then(|d| d.ryzen.as_deref());
        let pawnio = d.and_then(|d| d.pawnio.as_deref());
        let linux = d.and_then(|d| d.linux_cpu.as_deref());
        Self {
            temp: latest.and_then(|l| l.cpu_temp_c),
            limit: ryzen.and_then(|r| r.thermal_limit_c),
            watts: ryzen
                .and_then(|r| r.ppt_watts.value)
                .or(pawnio.and_then(|p| p.package_watts))
                .or(linux.and_then(|l| l.package_watts)),
            mhz: ryzen
                .and_then(|r| r.peak_mhz)
                .or(d.and_then(|d| d.cpu_freq_mhz).map(|f| f as f32)),
            volts: pawnio
                .and_then(|p| p.core_voltage)
                .or(ryzen.and_then(|r| r.average_voltage))
                .or(linux.and_then(|l| l.core_voltage)),
        }
    }

    /// `"62 / 95 °C"` with the limit, `"62 °C"` without.
    pub fn temp_text(&self) -> String {
        match (self.temp, self.limit) {
            (Some(c), Some(limit)) => format!("{c:.0} / {limit:.0} °C"),
            (Some(c), None) => ufmt::temp(c),
            _ => ufmt::MISSING.into(),
        }
    }

    /// Warm within 10 °C of the limit, hot within 3 °C.
    pub fn temp_color(&self) -> Color32 {
        let t = tokens();
        let limit = self.limit.unwrap_or(98.0);
        self.temp.map_or(t.text, |c| {
            capacity_color(c, limit - 10.0, limit - 3.0, t.text)
        })
    }
}

/// Per-core utilization as one thin bar each, in a strip `height` tall.
/// The strip keeps its place while the host has not said yet.
pub fn core_bars(ui: &mut Ui, cores: &[f32], height: f32) {
    let t = tokens();
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, height), Sense::hover());
    let n = cores.len();
    if n == 0 || !ui.is_rect_visible(rect) {
        return;
    }
    let gap = if w / n as f32 >= 6.0 { 2.0 } else { 1.0 };
    let bar_w = ((w - gap * (n as f32 - 1.0)) / n as f32).max(1.0);
    let bar = |i: usize| {
        egui::Rect::from_min_size(
            rect.min + Vec2::new(i as f32 * (bar_w + gap), 2.0),
            Vec2::new(bar_w, height - 4.0),
        )
    };
    let p = ui.painter();
    for (i, v) in cores.iter().enumerate() {
        let r = bar(i);
        p.rect_filled(r, 0, t.inset);
        let f = (v / 100.0).clamp(0.0, 1.0);
        if f > 0.0 {
            let mut fill = r;
            fill.set_top(r.bottom() - (r.height() * f).max(1.0));
            p.rect_filled(fill, 0, load_shade(t.cpu, *v));
        }
    }
    if let Some(pos) = resp.hover_pos() {
        let i = (((pos.x - rect.left()) / (bar_w + gap)) as usize).min(n - 1);
        resp.on_hover_text_at_pointer(format!("Core {i}: {:.1}%", cores[i]));
    }
}

/// The block shown above the tabs while a remote host is not connected.
/// Returns true when "Reconnect now" was clicked.
pub fn connection_block(ui: &mut Ui, s: &HostState, hide_addresses: bool) -> bool {
    let t = tokens();
    let (title, color, status) = match &s.conn {
        ConnState::AuthFailed { .. } => ("Connection refused", t.bad, Status::Failed),
        ConnState::Connecting => ("Connecting", t.muted, Status::Connecting),
        _ => ("Offline", t.stale, Status::Offline),
    };
    let mut clicked = false;
    let frame = egui::Frame::new()
        .fill(t.panel)
        .stroke(egui::Stroke::new(1.0_f32, t.separator))
        .inner_margin(egui::Margin {
            left: 12,
            right: 10,
            top: 6,
            bottom: 6,
        });
    let r = frame.show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            let (g, _) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
            paint_status(ui.painter(), g.center(), status);
            ui.label(RichText::new(title).size(13.5).color(color));
            let seen = match s.seconds_since_seen() {
                Some(a) => format!("Last data {}", ufmt::ago(a)),
                None => "No data received yet".into(),
            };
            ui.label(dim(seen));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if !s.is_local && !s.tls_blocked {
                    let resp = ui.add_enabled(s.retry_pending, egui::Button::new("Reconnect now"));
                    let resp = if s.retry_pending {
                        resp.on_hover_text("Skip the rest of the retry wait")
                    } else {
                        resp.on_disabled_hover_text("A connection attempt is in progress")
                    };
                    clicked = resp.clicked();
                }
            });
        });
        if s.tls_blocked {
            ui.label(dim(
                "Check the TLS files, then save flanager.toml again to reload them.",
            ));
        }
        if hide_addresses {
            return;
        }
        if !s.is_local && s.entry.endpoints.is_empty() {
            ui.label(dim(format!("Looked for by its ID, {}", s.entry.id)).small());
        } else if !s.entry.endpoints.is_empty() {
            ui.label(dim(format!("Endpoints: {}", s.entry.endpoints.join(", "))).small());
        }
        if let Some(e) = &s.last_error {
            ui.add(egui::Label::new(RichText::new(e).font(mono_font(11.5)).color(t.text2)).wrap());
        }
    });
    ui.painter().vline(
        r.response.rect.left() + 1.0,
        r.response.rect.y_range(),
        egui::Stroke::new(2.0_f32, color),
    );
    clicked
}

/// One Hardware block, drawn into the column it lands in.
type Card<'a> = Box<dyn FnOnce(&mut Ui) + 'a>;

/// Only keep explicit reveals for this visit to Hardware. Never pass the
/// hidden address to a widget (including accessibility text or tooltips).
type Addresses = std::collections::HashSet<(String, String)>;

/// Geometry is scoped to the current host and visit, just like reveals.
/// Do not cache sensor values when a provider skips a reading.
#[derive(Default)]
pub struct Hardware {
    addresses: Addresses,
    width: f32,
    bottom: f32,
    top: f32,
    offset: f32,
    heights: [f32; 4],
}

impl Hardware {
    pub fn clear(&mut self) {
        self.addresses.clear();
        self.offset = 0.;
        self.heights = [0.; 4];
    }
}

/// Reserve the observed height of a live section until the user scrolls
/// back to the top.
fn live_section(ui: &mut Ui, height: &mut f32, add: impl FnOnce(&mut Ui)) {
    let start = ui.cursor().top();
    add(ui);
    let used = ui.cursor().top() - start;
    if used < *height {
        ui.add_space(*height - used);
    } else {
        *height = used;
    }
}

/// How the tab is arranged, by what the host has most of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// One graphics card and a handful of disks: processor beside card and
    /// memory, over storage, network and sensors.
    Standard,
    /// Several cards: all of them in one table across the top.
    MultiGpu,
    /// Many disks, or no card at all: mounts and system first, then every
    /// block device in one table.
    ManyDrives,
}

impl Shape {
    fn of(d: &HostDetail) -> Self {
        if d.gpus.len() >= 2 {
            Shape::MultiGpu
        } else if d.disks.len() > MANY_DISKS || d.gpus.is_empty() {
            Shape::ManyDrives
        } else {
            Shape::Standard
        }
    }
}

/// More disks than this get the table across the tab.
const MANY_DISKS: usize = 6;
/// Space between two columns, with the hairline in its middle.
const GUTTER: f32 = 17.0;
/// Space under a block.
const BLOCK_GAP: f32 = 8.0;

/// Columns of blocks side by side with hairlines between them; in a narrow
/// tab one block under the other.
fn band(ui: &mut Ui, wide: bool, columns: Vec<Vec<Card<'_>>>) {
    let t = tokens();
    let columns: Vec<_> = columns.into_iter().filter(|c| !c.is_empty()).collect();
    if columns.is_empty() {
        return;
    }
    let n = columns.len();
    if !wide || n == 1 {
        for card in columns.into_iter().flatten() {
            card(ui);
            ui.add_space(BLOCK_GAP);
        }
        return;
    }
    let area = ui.available_rect_before_wrap();
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.x = GUTTER;
        ui.columns(n, |uis| {
            for (ui, cards) in uis.iter_mut().zip(columns) {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 0.0);
                for card in cards {
                    card(ui);
                    ui.add_space(BLOCK_GAP);
                }
            }
        });
    });
    let bottom = ui.cursor().top() - BLOCK_GAP;
    let step = (area.width() + GUTTER) / n as f32;
    for i in 1..n {
        ui.painter().vline(
            (area.left() + i as f32 * step - GUTTER / 2.0).round() + 0.5,
            area.top()..=bottom,
            egui::Stroke::new(1.0_f32, t.separator),
        );
    }
}

/// A hairline between two bands.
fn divider(ui: &mut Ui) {
    crate::widgets::hairline(ui);
    ui.add_space(BLOCK_GAP - 2.0);
}

/// Hardware tab: a line of system facts, then dense blocks arranged by
/// what the host has (see [`Shape`]). Every live reading has a fixed place
/// and shows a dash while it is missing, so nothing below it moves.
pub fn hardware_tab(
    ui: &mut Ui,
    s: &HostState,
    latest: Option<&HostSummary>,
    d: Option<&HostDetail>,
    found: &[Finding],
    state: &mut Hardware,
) {
    // What needs attention is marked on the block it is about.
    let cpu_mark = attention::mark(found, &[Target::Cpu]);
    let memory_mark = attention::mark(found, &[Target::Ram]);
    let gpu_mark = attention::mark(found, &[Target::Gpu, Target::GpuMem]);
    let storage_mark = attention::mark(found, &[Target::Storage]);
    let (cpu_mark, memory_mark) = (cpu_mark.as_ref(), memory_mark.as_ref());
    let (gpu_mark, storage_mark) = (gpu_mark.as_ref(), storage_mark.as_ref());
    let top = ui.cursor().top();
    let width = ui.available_width();
    let bottom = ui.available_rect_before_wrap().bottom();
    let same_size = state.width == width && state.bottom == bottom;
    let mut area = egui::ScrollArea::vertical()
        .id_salt(("hardware", &s.entry.id))
        .auto_shrink([false, false]);
    // A finding about the whole host can appear or clear above a scrolled
    // viewport. Keep the content at the same screen position.
    if same_size && state.offset > 0. && top != state.top {
        area = area.vertical_scroll_offset((state.offset + top - state.top).max(0.));
    }
    let out = area.show_viewport(ui, |ui, viewport| {
        if viewport.top() <= 0. || !same_size {
            state.heights = [0.; 4];
        }
        if s.info.is_none() && d.is_none() {
            ui.add_space(12.0);
            ui.label(dim("Hardware details appear once the host has connected."));
            return;
        }
        ui.spacing_mut().item_spacing.y = 0.0;
        let [cpu_height, sensor_block, memory_height, gpu_height] = &mut state.heights;
        let addresses = &mut state.addresses;
        let wide = ui.available_width() >= 760.0;
        let three = ui.available_width() >= 1040.0;
        spec_strip(ui, s);
        ui.add_space(BLOCK_GAP - 2.0);

        let info = s.info.as_ref();
        let cpu: Card<'_> =
            Box::new(move |ui| cpu_block(ui, info, latest, d, cpu_mark, cpu_height, sensor_block));
        match d {
            None => {
                band(ui, wide, vec![vec![cpu]]);
                ui.label(dim(
                    "Live hardware readings appear once the host is connected.",
                ));
            }
            Some(d) => {
                let shape = Shape::of(d);
                let memory: Card<'_> = Box::new(move |ui| {
                    live_section(ui, memory_height, |ui| memory_block(ui, d, memory_mark))
                });
                let gpu: Card<'_> = Box::new(move |ui| {
                    live_section(ui, gpu_height, |ui| match shape {
                        Shape::MultiGpu => gpu_matrix(ui, d, gpu_mark),
                        _ => gpu_block(ui, d, gpu_mark),
                    })
                });
                let storage: Card<'_> = Box::new(move |ui| {
                    storage_block(ui, d, shape != Shape::ManyDrives, storage_mark)
                });
                let network: Card<'_> = Box::new(move |ui| network_card(ui, d, addresses));
                // A host without sensors has no block for them.
                let mut sensors: Vec<Card<'_>> = Vec::new();
                if !d.sensors.is_empty() {
                    sensors.push(Box::new(move |ui| sensors_block(ui, d)));
                }
                match shape {
                    Shape::Standard => {
                        band(ui, wide, vec![vec![cpu], vec![gpu, memory]]);
                        divider(ui);
                        let columns = if three {
                            vec![vec![storage], vec![network], sensors]
                        } else {
                            let mut left = vec![storage];
                            left.extend(sensors);
                            vec![left, vec![network]]
                        };
                        band(ui, wide, columns);
                    }
                    Shape::MultiGpu => {
                        gpu(ui);
                        ui.add_space(BLOCK_GAP);
                        divider(ui);
                        let mut right = vec![storage, network];
                        right.extend(sensors);
                        band(ui, wide, vec![vec![cpu, memory], right]);
                    }
                    Shape::ManyDrives => {
                        band(ui, wide, vec![vec![storage], vec![cpu, memory, network]]);
                        if !d.disks.is_empty() {
                            divider(ui);
                            disks_block(ui, d, wide);
                            ui.add_space(BLOCK_GAP);
                        }
                        if !d.gpus.is_empty() || !sensors.is_empty() {
                            divider(ui);
                            let cards = if d.gpus.is_empty() { vec![] } else { vec![gpu] };
                            band(ui, wide, vec![cards, sensors]);
                        }
                    }
                }
                if !d.notes.is_empty() {
                    divider(ui);
                    block_title(ui, "What this agent cannot see", "", false);
                    ui.add_space(2.0);
                    for n in &d.notes {
                        ui.add(egui::Label::new(dim(n)).wrap());
                    }
                    ui.add_space(BLOCK_GAP);
                }
            }
        }
        if d.is_some() && viewport.top() > 0. && same_size {
            // A shorter block of notes can clamp the scroll offset for
            // good. Keep only the already visible space, relinquishing it
            // as the user scrolls up. Never leave a blank viewport.
            let limit = ui.min_size().y + viewport.height() * 0.5;
            ui.expand_to_include_y(ui.min_rect().top() + viewport.bottom().min(limit));
        }
    });
    state.top = top;
    state.bottom = bottom;
    state.width = width;
    state.offset = out.state.offset.y;
}

/// One line about the software of the host: system, kernel and agent. What
/// belongs to a part of the machine is in that part's block.
fn spec_strip(ui: &mut Ui, s: &HostState) {
    let t = tokens();
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 24.0), Sense::hover());
    let mut facts: Vec<(&str, String)> = Vec::new();
    if let Some(i) = &s.info {
        facts.push(("OS", i.os_version.clone()));
        facts.push(("KERNEL", i.kernel_version.clone()));
        let agent = if s.is_local {
            "in-process".to_string()
        } else {
            i.agent_version.chars().take(24).collect()
        };
        facts.push(("AGENT", agent));
    }
    let mut job = egui::text::LayoutJob::default();
    for (i, (name, value)) in facts.iter().enumerate() {
        let lead = if i == 0 { 0.0 } else { 16.0 };
        job.append(
            name,
            lead,
            egui::TextFormat {
                valign: egui::Align::Center,
                ..egui::TextFormat::simple(crate::widgets::prop_font(10.0), t.muted)
            },
        );
        job.append(
            value,
            5.0,
            egui::TextFormat {
                valign: egui::Align::Center,
                ..egui::TextFormat::simple(mono_font(11.5), t.text2)
            },
        );
    }
    job.wrap = egui::text::TextWrapping {
        max_width: w,
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    let p = ui.painter();
    let galley = p.layout_job(job);
    let cut = galley.elided;
    let y = rect.center().y - galley.size().y / 2.0 - 0.5;
    p.galley(egui::pos2(rect.left(), y), galley, t.text2);
    p.hline(
        rect.x_range(),
        rect.bottom() - 0.5,
        egui::Stroke::new(1.0_f32, t.separator),
    );
    if cut {
        resp.on_hover_ui(|ui| {
            for (name, value) in &facts {
                ui.label(format!("{name}  {value}"));
            }
        });
    }
}

/// Width of the keys in the blocks' lines.
const KEY_W: f32 = 104.0;

fn cpu_block(
    ui: &mut Ui,
    info: Option<&flanager_proto::HostStaticInfo>,
    latest: Option<&HostSummary>,
    d: Option<&HostDetail>,
    mark: Option<&Mark>,
    cpu_height: &mut f32,
    sensor_block: &mut f32,
) {
    let cores = info.map(|i| format!("{}C / {}T", i.physical_cores, i.logical_cores));
    block_title_marked(ui, "CPU", cores.as_deref().unwrap_or(""), false, mark);
    if let Some(i) = info {
        kv_line(ui, KEY_W, "Model", &i.cpu_model).on_hover_text(&i.cpu_model);
    }
    let vitals = CpuVitals::of(latest, d);
    kv_line(ui, KEY_W, "Package", &vitals.temp_text());
    let Some(d) = d else {
        return;
    };
    kv_line(
        ui,
        KEY_W,
        "Clock",
        &ufmt::opt(d.cpu_freq_mhz, |f| format!("{f} MHz")),
    );
    if let Some([a, b, c]) = d.load_avg {
        kv_line(
            ui,
            KEY_W,
            "Load 1/5/15 min",
            &format!("{a:.2}  {b:.2}  {c:.2}"),
        );
    }
    ui.add_space(4.0);
    core_strip(ui, &d.cpu_per_core_pct, 8);
    let start = ui.cursor().top();
    if let Some(stats) = &d.ryzen {
        ryzen::cpu(
            ui,
            stats,
            d.pawnio.as_deref(),
            d.local_sensor_service,
            cpu_height,
        );
    }
    if let Some(stats) = &d.linux_cpu {
        ryzen::linux(ui, stats, d.local_sensor_service, cpu_height);
    }
    if let Some(note) = d.notes.iter().find(|n| n.starts_with("Ryzen:")) {
        ui.add_space(4.0);
        ui.add(egui::Label::new(dim(note)).wrap());
    }
    // A whole sample may be missing while the worker is busy: its readings
    // go, their room stays.
    let used = ui.cursor().top() - start;
    if d.ryzen.is_some() || d.linux_cpu.is_some() {
        *sensor_block = used;
    } else if used < *sensor_block {
        ui.add_space(*sensor_block - used);
    }
}

fn memory_block(ui: &mut Ui, d: &HostDetail, mark: Option<&Mark>) {
    let t = tokens();
    let m = &d.memory;
    let pct = if m.total_bytes > 0 {
        m.used_bytes as f32 / m.total_bytes as f32 * 100.0
    } else {
        0.0
    };
    block_title_marked(ui, "Memory", &ufmt::pct(pct), false, mark);
    gauges(
        ui,
        1,
        &[Gauge {
            label: "Used",
            value: ufmt::cap_pair(m.used_bytes, m.total_bytes),
            frac: Some(pct / 100.0),
            color: capacity_color(pct, attention::RAM_WARN, attention::RAM_BAD, t.ram),
        }],
    );
    kv_line(ui, KEY_W, "Available", &ufmt::cap(m.available_bytes));
    kv_line(ui, KEY_W, "Cached", &ufmt::opt(m.cached_bytes, ufmt::cap));
    kv_line(
        ui,
        KEY_W,
        "Committed",
        &match (m.committed_bytes, m.commit_limit_bytes) {
            (Some(c), Some(l)) => ufmt::cap_pair(c, l),
            (Some(c), None) => ufmt::cap(c),
            _ => ufmt::MISSING.into(),
        },
    );
    kv_line(
        ui,
        KEY_W,
        "Swap",
        &if m.swap_total_bytes > 0 {
            ufmt::cap_pair(m.swap_used_bytes, m.swap_total_bytes)
        } else {
            "none".into()
        },
    );
    if let Some(stats) = &d.ryzen {
        ryzen::memory(ui, stats);
    }
}

/// Load on a card no host process owns, added up: `"50% util · 1.2 GiB"`.
fn unattributed<'a>(gpus: impl Iterator<Item = &'a flanager_proto::GpuStats>) -> String {
    let (mut util, mut vram) = (None, None);
    for g in gpus {
        if let Some(u) = g.unattributed_util_pct {
            util = Some(util.unwrap_or(0.0) + u);
        }
        if let Some(v) = g.unattributed_vram_bytes {
            vram = Some(vram.unwrap_or(0) + v);
        }
    }
    if util.is_none() && vram.is_none() {
        return ufmt::MISSING.into();
    }
    format!(
        "{} util · {}",
        ufmt::opt(util, ufmt::pct),
        ufmt::opt(vram, ufmt::cap)
    )
}

const UNATTRIBUTED_TIP: &str = "Device load no verified host process owns, for example a CUDA job \
     inside WSL2 or a VM. It is shown here, not blamed on a host process.";

/// What a card's load cell says: its load, that it sleeps, or a dash.
fn gpu_load_text(g: &flanager_proto::GpuStats, asleep: bool) -> String {
    match g.util_pct {
        Some(v) => ufmt::pct(v),
        None if asleep => "zzz".into(),
        None => ufmt::MISSING.into(),
    }
}

/// Each graphics card with its memory, load, temperature and power.
/// How fast a card's fan turns: the share of its top speed where the
/// driver tells it, else the revolutions.
pub fn fan_text(g: &flanager_proto::GpuStats) -> String {
    match (g.extra.fan_pct, g.extra.fan_rpm) {
        (Some(pct), _) => ufmt::pct(pct),
        (None, Some(rpm)) => format!("{rpm} rpm"),
        (None, None) => ufmt::MISSING.into(),
    }
}

/// Whether the card has one engine for decoding and encoding, and so no
/// figure for each.
fn one_video_engine(g: &flanager_proto::GpuStats) -> bool {
    let e = &g.extra.engines;
    e.video.is_some() && e.decode.is_none() && e.encode.is_none()
}

/// The load of each of a card's engines, which work apart from each other:
/// encoding can be at its limit while 3D idles. Every engine has its place
/// whether or not the driver tells its load.
pub fn engine_cells(g: &flanager_proto::GpuStats) -> [(&'static str, String, Color32); 5] {
    let t = tokens();
    let e = &g.extra.engines;
    let cell = |name, pct: Option<f32>| {
        let color = if pct.is_some_and(|p| p >= 0.5) {
            t.text
        } else {
            t.faint
        };
        (name, ufmt::opt(pct, ufmt::pct), color)
    };
    let video = if one_video_engine(g) {
        [cell("VIDEO", e.video), cell("VIDEO PROC", e.processing)]
    } else {
        [cell("DECODE", e.decode), cell("ENCODE", e.encode)]
    };
    let [a, b] = video;
    [
        cell("3D", e.render),
        cell("COMPUTE", e.compute),
        cell("COPY", e.copy),
        a,
        b,
    ]
}

pub fn clock_text(mhz: Option<f32>) -> String {
    ufmt::opt(mhz, |m| format!("{m:.0} MHz"))
}

/// A card's power beside the limit set on it, and the share of it in use.
pub fn power_gauge(g: &flanager_proto::GpuStats) -> Gauge<'static> {
    let t = tokens();
    let limit = g.extra.power_limit_watts.filter(|l| *l > 0.0);
    let frac = g.power_watts.zip(limit).map(|(w, l)| w / l);
    Gauge {
        label: "Power",
        value: match (g.power_watts, limit) {
            (Some(w), Some(l)) => format!("{w:.0} / {l:.0} W"),
            (Some(w), None) => format!("{w:.0} W"),
            (None, Some(l)) => format!("{} / {l:.0} W", ufmt::MISSING),
            (None, None) => ufmt::MISSING.into(),
        },
        frac,
        color: capacity_color(frac.unwrap_or(0.0) * 100.0, 95.0, 101.0, t.gpu),
    }
}

pub fn vram_gauge(g: &flanager_proto::GpuStats) -> Gauge<'static> {
    let t = tokens();
    let vram = g.vram_used_bytes.zip(g.vram_total_bytes.filter(|t| *t > 0));
    let pct = vram.map(|(u, tot)| u as f32 / tot as f32 * 100.0);
    Gauge {
        label: "VRAM",
        value: ufmt::opt(vram, |(u, tot)| ufmt::cap_pair(u, tot)),
        frac: pct.map(|p| p / 100.0),
        color: capacity_color(
            pct.unwrap_or(0.0),
            attention::GPU_MEM_WARN,
            101.0,
            t.gpu_mem,
        ),
    }
}

fn gpu_block(ui: &mut Ui, d: &HostDetail, mark: Option<&Mark>) {
    let t = tokens();
    block_title_marked(ui, "GPU", "", false, mark);
    if d.gpus.is_empty() {
        ui.label(dim("No GPU telemetry on this host."));
        return;
    }
    let asleep = gpus_asleep(d);
    for (n, g) in d.gpus.iter().enumerate() {
        if n > 0 {
            ui.add_space(6.0);
        }
        let (name, _) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), LINE), Sense::hover());
        paint_text(
            ui.painter(),
            name.left_center(),
            Align2::LEFT_CENTER,
            &g.name,
            crate::widgets::prop_font(12.5),
            t.text,
            name.width(),
        );
        gauges(ui, 2, &[vram_gauge(g), power_gauge(g)]);
        stats(
            ui,
            &[
                ("LOAD", gpu_load_text(g, asleep), t.text),
                (
                    "TEMP",
                    ufmt::opt(g.temp_c, ufmt::temp),
                    g.temp_c
                        .map_or(t.text, |c| capacity_color(c, GPU_WARM, GPU_HOT, t.text)),
                ),
                ("FAN", fan_text(g), t.text),
            ],
        );
        stats(ui, &engine_cells(g));
        stats(
            ui,
            &[
                ("CORE CLOCK", clock_text(g.extra.core_mhz), t.text),
                ("MEMORY CLOCK", clock_text(g.extra.mem_mhz), t.text),
                (
                    "POWER LIMIT",
                    ufmt::opt(g.extra.power_limit_watts, |w| format!("{w:.0} W")),
                    t.text,
                ),
            ],
        );
        kv_line(ui, KEY_W, "Unattributed", &unattributed(std::iter::once(g)))
            .on_hover_text(UNATTRIBUTED_TIP);
    }
}

/// A card is warm from here and hot from there, in °C.
const GPU_WARM: f32 = 80.0;
const GPU_HOT: f32 = 90.0;
/// A card this much warmer than the median of the host's cards stands out.
const GPU_OUTLIER: f32 = 12.0;

/// Which cards run warm: by the absolute thresholds, or well above what
/// the host's other cards run at.
fn gpu_heat(temps: &[Option<f32>]) -> Vec<Option<Severity>> {
    let mut known: Vec<f32> = temps.iter().flatten().copied().collect();
    known.sort_by(f32::total_cmp);
    let median = known.get(known.len().saturating_sub(1) / 2).copied();
    temps
        .iter()
        .map(|c| {
            let c = (*c)?;
            if c >= GPU_HOT {
                Some(Severity::Bad)
            } else if c >= GPU_WARM
                || median.is_some_and(|m| known.len() > 2 && c >= m + GPU_OUTLIER)
            {
                Some(Severity::Warn)
            } else {
                None
            }
        })
        .collect()
}

/// Every card of a host with several, one line each, under their totals.
fn gpu_matrix(ui: &mut Ui, d: &HostDetail, mark: Option<&Mark>) {
    let t = tokens();
    let asleep = gpus_asleep(d);
    let util: f32 = d.gpus.iter().filter_map(|g| g.util_pct).sum();
    let pairs =
        |g: &flanager_proto::GpuStats| g.vram_used_bytes.zip(g.vram_total_bytes.filter(|t| *t > 0));
    let (used, total) = d
        .gpus
        .iter()
        .filter_map(pairs)
        .fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
    let watts: Option<f32> = d
        .gpus
        .iter()
        .filter_map(|g| g.power_watts)
        .reduce(|a, b| a + b);
    let mut totals = format!("Total util {}", ufmt::pct(util));
    if total > 0 {
        totals.push_str(&format!(" · VRAM {}", ufmt::cap_pair(used, total)));
    }
    if let Some(w) = watts {
        totals.push_str(&format!(" · {w:.0} W"));
    }
    block_title_marked(ui, &format!("GPU ×{}", d.gpus.len()), &totals, false, mark);
    let temps: Vec<Option<f32>> = d.gpus.iter().map(|g| g.temp_c).collect();
    let heat = gpu_heat(&temps);
    // The clocks go first where there is no room for everything, then the
    // engines.
    let room = ui.available_width();
    let one_video = d.gpus.iter().any(one_video_engine);
    let cols: Vec<_> = [
        mcol("#", 24.0, false),
        mcol("MODEL", 0.0, false),
        mcol("UTIL", 56.0, true),
        mcol("3D", 48.0, true),
        mcol("COMP", 48.0, true),
        mcol(if one_video { "VIDEO" } else { "DEC" }, 48.0, true),
        mcol(if one_video { "VPROC" } else { "ENC" }, 48.0, true),
        mcol("VRAM", if room < 700.0 { 170.0 } else { 204.0 }, true),
        mcol("TEMP", 60.0, true),
        mcol("FAN", 52.0, true),
        mcol("CORE", 76.0, true),
        mcol("MEM", 76.0, true),
        mcol("POWER", 104.0, true),
    ]
    .into_iter()
    .filter(|c| room >= 1040.0 || !matches!(c.title, "CORE" | "MEM"))
    .filter(|c| {
        room >= 860.0 || !matches!(c.title, "3D" | "COMP" | "DEC" | "ENC" | "VIDEO" | "VPROC")
    })
    .collect();
    let out = matrix(ui, &cols, d.gpus.len(), 1, 20.0, |p, i, k, cell| {
        let g = &d.gpus[i];
        let level = heat[i];
        match cols[k].title {
            "#" => {
                if let Some(level) = level {
                    p.vline(
                        cell.left() - 1.0,
                        cell.y_range().shrink(3.0),
                        egui::Stroke::new(2.0_f32, severity_color(level)),
                    );
                }
                cell_text(
                    p,
                    cell.shrink2(Vec2::new(3.0, 0.0)),
                    false,
                    &i.to_string(),
                    t.muted,
                );
            }
            "MODEL" => {
                paint_text(
                    p,
                    cell.left_center() + Vec2::new(2.0, 0.0),
                    Align2::LEFT_CENTER,
                    &g.name,
                    crate::widgets::prop_font(12.5),
                    t.text,
                    cell.width() - 6.0,
                );
            }
            "UTIL" => cell_text(p, cell, true, &gpu_load_text(g, asleep), t.text),
            "3D" | "COMP" | "DEC" | "ENC" | "VIDEO" | "VPROC" => {
                let e = &g.extra.engines;
                let pct = match cols[k].title {
                    "3D" => e.render,
                    "COMP" => e.compute,
                    "DEC" => e.decode,
                    "ENC" => e.encode,
                    "VIDEO" => e.video,
                    _ => e.processing,
                };
                let color = if pct.is_some_and(|p| p >= 0.5) {
                    t.text2
                } else {
                    t.faint
                };
                cell_text(p, cell, true, &ufmt::opt(pct, ufmt::pct), color);
            }
            "VRAM" => {
                let vram = pairs(g);
                let pct = vram.map_or(0.0, |(u, tot)| u as f32 / tot as f32 * 100.0);
                let bar = egui::Rect::from_min_size(
                    egui::pos2(cell.left() + 8.0, cell.center().y - 2.0),
                    Vec2::new(cell.width() - 120.0, 4.0),
                );
                paint_meter(
                    p,
                    bar,
                    pct / 100.0,
                    capacity_color(pct, attention::GPU_MEM_WARN, 101.0, t.gpu_mem),
                );
                let text = ufmt::opt(vram, |(u, tot)| ufmt::cap_pair(u, tot));
                let rest = cell.with_min_x(bar.right() + 4.0);
                cell_text(p, rest, true, &text, t.text2);
            }
            "TEMP" => cell_text(
                p,
                cell,
                true,
                &ufmt::opt(g.temp_c, ufmt::temp),
                level.map_or(t.text2, severity_color),
            ),
            "FAN" => cell_text(p, cell, true, &fan_text(g), t.text2),
            "CORE" => cell_text(p, cell, true, &clock_text(g.extra.core_mhz), t.text2),
            "MEM" => cell_text(p, cell, true, &clock_text(g.extra.mem_mhz), t.text2),
            _ => {
                let gauge = power_gauge(g);
                // The share of the limit in use, under the figures.
                if let Some(frac) = gauge.frac {
                    let bar = egui::Rect::from_min_max(
                        egui::pos2(cell.left() + 10.0, cell.bottom() - 3.0),
                        egui::pos2(cell.right(), cell.bottom() - 1.0),
                    );
                    paint_meter(p, bar, frac, gauge.color);
                }
                cell_text(p, cell, true, &gauge.value, t.text2);
            }
        }
    });
    if let Some(i) = out.hovered_row() {
        let g = &d.gpus[i];
        let note = match heat[i] {
            Some(Severity::Bad) => "\nHot",
            Some(_) => "\nWarmer than it should be, or than the other cards",
            None => "",
        };
        out.response
            .on_hover_text_at_pointer(format!("GPU {i}: {}{note}", g.name));
    }
    ui.add_space(2.0);
    kv_line(ui, KEY_W, "Unattributed", &unattributed(d.gpus.iter()))
        .on_hover_text(UNATTRIBUTED_TIP);
}

/// Mounts sorted fullest first; with `dedup`, one entry per filesystem.
pub fn mounts_by_fill(d: &HostDetail, dedup: bool) -> Vec<(f32, &flanager_proto::MountStats)> {
    let mut v: Vec<(f32, &flanager_proto::MountStats)> = d
        .mounts
        .iter()
        .filter(|m| m.total_bytes > 0)
        .map(|m| (m.used_bytes as f32 / m.total_bytes as f32 * 100.0, m))
        .collect();
    if !dedup {
        v.sort_by(|a, b| b.0.total_cmp(&a.0));
        return v;
    }
    // Subvolumes and bind mounts of one filesystem report identical sizes;
    // keep the shortest path for each.
    v.sort_by(|a, b| {
        (
            a.1.total_bytes,
            a.1.used_bytes,
            &a.1.fs_type,
            a.1.mount_point.len(),
        )
            .cmp(&(
                b.1.total_bytes,
                b.1.used_bytes,
                &b.1.fs_type,
                b.1.mount_point.len(),
            ))
    });
    v.dedup_by(|b, a| {
        a.1.total_bytes == b.1.total_bytes
            && a.1.used_bytes == b.1.used_bytes
            && a.1.fs_type == b.1.fs_type
    });
    v.sort_by(|a, b| b.0.total_cmp(&a.0));
    v
}

/// One mount: path, free space and percentage above a thin meter.
pub fn mount_row(ui: &mut Ui, pct: f32, m: &flanager_proto::MountStats) {
    let t = tokens();
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 24.0), Sense::hover());
    let p = ui.painter();
    let col = capacity_color(pct, attention::MOUNT_WARN, attention::MOUNT_BAD, t.disk);
    let right = format!(
        "{} free · {}",
        ufmt::cap(m.total_bytes.saturating_sub(m.used_bytes)),
        ufmt::pct(pct)
    );
    let y = rect.top() + 9.0;
    let rr = paint_text(
        p,
        egui::pos2(rect.right(), y),
        Align2::RIGHT_CENTER,
        &right,
        mono_font(11.0),
        if col == t.disk { t.muted } else { col },
        w * 0.55,
    );
    paint_text(
        p,
        egui::pos2(rect.left(), y),
        Align2::LEFT_CENTER,
        &m.mount_point,
        mono_font(11.5),
        t.text,
        (w - rr.width() - 12.0).max(20.0),
    );
    let bar = egui::Rect::from_min_size(
        egui::pos2(rect.left(), rect.bottom() - 6.0),
        Vec2::new(w, 3.0),
    );
    paint_meter(p, bar, pct / 100.0, col);
    resp.on_hover_text(format!(
        "{} · {} · {}",
        m.mount_point,
        m.fs_type,
        ufmt::cap_pair(m.used_bytes, m.total_bytes)
    ));
}

/// Mounts by how full they are and, `with_disks`, the disks under them.
fn storage_block(ui: &mut Ui, d: &HostDetail, with_disks: bool, mark: Option<&Mark>) {
    let mounts = mounts_by_fill(d, false);
    let title = if with_disks { "Storage" } else { "Mounts" };
    let count = match mounts.len() {
        0 => String::new(),
        1 => "1 mount".into(),
        n => format!("{n} mounts"),
    };
    block_title_marked(ui, title, &count, false, mark);
    if mounts.is_empty() && (d.disks.is_empty() || !with_disks) {
        ui.label(dim("No storage data."));
        return;
    }
    for (pct, m) in mounts {
        mount_row(ui, pct, m);
    }
    if with_disks && !d.disks.is_empty() {
        ui.add_space(4.0);
        disks_matrix(ui, d, 1);
    }
}

/// Every block device across the tab, in two tables side by side when
/// there is room, under what they read and write together.
fn disks_block(ui: &mut Ui, d: &HostDetail, wide: bool) {
    let read: u64 = d.disks.iter().map(|x| x.read_bps).sum();
    let write: u64 = d.disks.iter().map(|x| x.write_bps).sum();
    let mut totals = format!("R {} · W {}", ufmt::rate(read), ufmt::rate(write));
    if let Some(max) = d.disks.iter().filter_map(|x| x.temp_c).reduce(f32::max) {
        totals.push_str(&format!(" · max {}", ufmt::temp(max)));
    }
    block_title(
        ui,
        &format!("Block devices ×{}", d.disks.len()),
        &totals,
        false,
    );
    let sides = if wide && d.disks.len() > 1 { 2 } else { 1 };
    disks_matrix(ui, d, sides);
}

/// A disk is warm from here and hot from there, in °C.
const DISK_WARM: f32 = 50.0;
const DISK_HOT: f32 = 60.0;

fn disks_matrix(ui: &mut Ui, d: &HostDetail, sides: usize) {
    let t = tokens();
    let cols = [
        mcol("DEV", 0.0, false),
        mcol("R/s", 62.0, true),
        mcol("W/s", 62.0, true),
        mcol("BUSY", 98.0, true),
        mcol("°C", 40.0, true),
    ];
    let rate = |v: u64| (ufmt::rate_short(v), if v == 0 { t.faint } else { t.text2 });
    let out = matrix(ui, &cols, d.disks.len(), sides, LINE, |p, i, k, cell| {
        let disk = &d.disks[i];
        let (text, color) = match k {
            0 => (disk.device.clone(), t.text),
            1 => rate(disk.read_bps),
            2 => rate(disk.write_bps),
            3 => {
                let bar = egui::Rect::from_min_size(
                    egui::pos2(cell.left() + 8.0, cell.center().y - 1.5),
                    Vec2::new(46.0, 3.0),
                );
                let busy = disk.busy_pct.unwrap_or(0.0);
                paint_meter(p, bar, busy / 100.0, load_shade(t.disk, busy));
                (ufmt::opt(disk.busy_pct, ufmt::pct), t.text2)
            }
            _ => (
                ufmt::opt(disk.temp_c, |c| format!("{c:.0}")),
                disk.temp_c
                    .map_or(t.text2, |c| capacity_color(c, DISK_WARM, DISK_HOT, t.text2)),
            ),
        };
        cell_text(p, cell, cols[k].right, &text, color);
    });
    if let Some(i) = out.hovered_row() {
        let disk = &d.disks[i];
        let iops = |v: Option<f32>| ufmt::opt(v, |v| format!("{v:.0}"));
        out.response.on_hover_text_at_pointer(format!(
            "{}\nRead {} · {} IOPS\nWrite {} · {} IOPS",
            disk.device,
            ufmt::rate(disk.read_bps),
            iops(disk.read_iops),
            ufmt::rate(disk.write_bps),
            iops(disk.write_iops),
        ));
    }
}

fn sensors_block(ui: &mut Ui, d: &HostDetail) {
    block_title(ui, "Sensors", &format!("{}", d.sensors.len()), false);
    let key = (ui.available_width() - 64.0).max(KEY_W);
    for sensor in &d.sensors {
        kv_line(ui, key, &sensor.label, &ufmt::temp(sensor.temp_c));
    }
}

/// Blur a representative address once. Even a screenshot sharpened after the
/// fact or an accessibility client cannot recover any part of a hidden IP.
fn address_blur(ctx: &egui::Context) -> egui::TextureHandle {
    use ab_glyph::{Font, FontRef, ScaleFont, point};

    let id = egui::Id::new("network-address-blur");
    if let Some(texture) = ctx.data(|d| d.get_temp::<egui::TextureHandle>(id)) {
        return texture;
    }
    let fonts = egui::FontDefinitions::default();
    let mono = &fonts.families[&egui::FontFamily::Monospace][0];
    let font =
        FontRef::try_from_slice(&fonts.font_data[mono].font).expect("bundled monospace font");
    // Rasterize at 2x for high-DPI screens, with room for the soft edges.
    let scaled = font.as_scaled(25.0);
    let mut mask = image::GrayImage::new(208, 40);
    let mut x = 12.0;
    for c in "198.51.100.238".chars() {
        let mut glyph = scaled.scaled_glyph(c);
        glyph.position = point(x, 28.0);
        x += scaled.h_advance(glyph.id);
        if let Some(outline) = scaled.outline_glyph(glyph) {
            let origin = outline.px_bounds().min;
            outline.draw(|x, y, coverage| {
                if let Some(px) =
                    mask.get_pixel_mut_checked(origin.x as u32 + x, origin.y as u32 + y)
                {
                    px.0[0] = (coverage * 255.0) as u8;
                }
            });
        }
    }
    let mask = image::imageops::blur(&mask, 5.2);
    let pixels = mask
        .iter()
        .map(|a| Color32::from_white_alpha(a.saturating_mul(2)))
        .collect();
    let texture = ctx.load_texture(
        "address blur",
        egui::ColorImage::new([208, 40], pixels),
        egui::TextureOptions::LINEAR,
    );
    ctx.data_mut(|d| d.insert_temp(id, texture.clone()));
    texture
}

fn network_label(ui: &mut Ui, width: f32, text: RichText) -> egui::Response {
    ui.allocate_ui(Vec2::new(width, 20.0), |ui| {
        ui.set_width(width);
        ui.add(egui::Label::new(text).truncate())
    })
    .inner
}

fn hidden_address(ui: &mut Ui, width: f32) -> bool {
    let t = tokens();
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 20.0), Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Reveal address")
    });
    let tint = if response.hovered() || response.has_focus() {
        t.accent
    } else {
        t.text2
    };
    let uv = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0));
    ui.painter()
        .image(address_blur(ui.ctx()).id(), rect, uv, tint);
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("Reveal this address until you leave Hardware")
        .clicked()
}

fn network_card(ui: &mut Ui, d: &HostDetail, addresses: &mut Addresses) {
    let t = tokens();
    let up = d.networks.iter().filter(|n| n.link_up).count();
    let links = match d.networks.len() {
        0 => String::new(),
        n => format!("{up} of {n} up"),
    };
    block_title(ui, "Network", &links, false);
    ui.scope(|ui| {
        if d.networks.is_empty() {
            ui.label(dim("No interfaces reported."));
            return;
        }
        let font = mono_font(12.0);
        let width = ui.available_width();
        let addr_w = ui
            .painter()
            .layout_no_wrap("255.255.255.255".into(), font.clone(), t.text)
            .size()
            .x
            .ceil()
            .max(96.0);
        let rate_w = (width * 0.19).clamp(64.0, 110.0);
        let gap = (width * 0.03).clamp(6.0, 18.0);
        let name_w = (width - addr_w - 2.0 * rate_w - 3.0 * gap).max(36.0);
        ui.spacing_mut().item_spacing = Vec2::new(gap, 2.0);
        ui.spacing_mut().interact_size.y = 20.0;
        ui.horizontal(|ui| {
            network_label(ui, name_w, dim("Interface"));
            network_label(ui, addr_w, dim("Address"));
            network_label(ui, rate_w, dim("Receive"));
            network_label(ui, rate_w, dim("Send"));
        });
        for n in &d.networks {
            ui.horizontal(|ui| {
                let color = if n.link_up { t.text } else { t.faint };
                network_label(ui, name_w, RichText::new(&n.name).color(color))
                    .on_hover_text(if n.link_up { "Link up" } else { "Link down" });
                if n.ipv4.is_empty() {
                    network_label(ui, addr_w, dim(ufmt::MISSING));
                } else {
                    ui.vertical(|ui| {
                        ui.set_width(addr_w);
                        for ip in &n.ipv4 {
                            let key = (n.name.clone(), ip.clone());
                            if addresses.contains(&key) {
                                ui.add_sized(
                                    [addr_w, 20.0],
                                    egui::Label::new(
                                        RichText::new(ip).font(font.clone()).color(t.text2),
                                    )
                                    .extend()
                                    .halign(egui::Align::Min),
                                );
                            } else if hidden_address(ui, addr_w) {
                                addresses.insert(key);
                            }
                        }
                    });
                }
                for rate in [n.rx_bps, n.tx_bps] {
                    network_label(
                        ui,
                        rate_w,
                        RichText::new(ufmt::rate(rate)).font(font.clone()),
                    );
                }
            });
        }
    });
}

/// Linked process counts per container, computed once per detail.
#[derive(Default)]
pub struct ContainerCounts {
    detail: Option<Arc<HostDetail>>,
    counts: HashMap<String, usize>,
}

impl ContainerCounts {
    fn get(&mut self, d: &Arc<HostDetail>) -> &HashMap<String, usize> {
        if !self.detail.as_ref().is_some_and(|x| Arc::ptr_eq(x, d)) {
            self.counts.clear();
            for p in &d.processes {
                if let ProcessContext::Docker { container_id, .. } = &p.context {
                    *self.counts.entry(container_id.clone()).or_default() += 1;
                }
            }
            self.detail = Some(d.clone());
        }
        &self.counts
    }
}

/// Containers tab. Returns `(id, name)` of a container whose processes the
/// user asked to see.
pub fn containers_tab(
    ui: &mut Ui,
    d: &Arc<HostDetail>,
    counts: &mut ContainerCounts,
) -> Option<(String, String)> {
    let t = tokens();
    if d.containers.is_empty() {
        ui.add_space(12.0);
        match d.summary.container_running {
            Some(_) => ui.label(dim("No containers on this host.")),
            None => ui.label(dim(
                "Docker was not found on this host, or the agent cannot reach its socket.",
            )),
        };
        return None;
    }
    let counts = counts.get(d);
    let mut clicked = None;
    let mono = mono_font(12.0);
    TableBuilder::new(ui)
        .id_salt("containers")
        .striped(true)
        .resizable(true)
        .sense(Sense::click())
        .auto_shrink([false, false])
        .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
        .column(Column::initial(200.0).at_least(80.0).clip(true))
        .column(Column::initial(90.0).at_least(60.0))
        .column(Column::initial(76.0).at_least(56.0))
        .column(Column::initial(190.0).at_least(110.0))
        .column(Column::initial(110.0).at_least(80.0))
        .column(Column::initial(240.0).at_least(80.0).clip(true))
        .column(Column::remainder().at_least(100.0))
        .header(24.0, |mut h| {
            for (title, tip) in [
                ("NAME", None),
                ("STATE", None),
                ("CPU/core", Some("100% = one logical core")),
                ("MEMORY", None),
                ("PROCESSES", None),
                ("IMAGE", None),
                ("ID", None),
            ] {
                h.col(|ui| {
                    let r = ui.label(RichText::new(title).size(11.5).color(t.muted));
                    if let Some(tip) = tip {
                        r.on_hover_text(tip);
                    }
                });
            }
        })
        .body(|body| {
            body.rows(26.0, d.containers.len(), |mut row| {
                let c = &d.containers[row.index()];
                row.col(|ui| {
                    ui.label(RichText::new(&c.name).color(t.text));
                });
                row.col(|ui| {
                    let color = if c.state == "running" { t.ok } else { t.muted };
                    ui.label(RichText::new(&c.state).color(color));
                });
                row.col(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new(ufmt::pct(c.cpu_pct)).font(mono.clone()));
                    });
                });
                row.col(|ui| {
                    let text = if c.mem_limit_bytes > 0 {
                        ufmt::cap_pair(c.mem_used_bytes, c.mem_limit_bytes)
                    } else {
                        ufmt::cap(c.mem_used_bytes)
                    };
                    ui.label(RichText::new(text).font(mono.clone()));
                });
                row.col(|ui| {
                    let n = counts.get(&c.id_short).copied().unwrap_or(0);
                    if n > 0 {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(format!("{n} · show")).color(t.accent),
                                )
                                .frame(false),
                            )
                            .on_hover_text("Show this container's processes")
                            .clicked()
                        {
                            clicked = Some((c.id_short.clone(), c.name.clone()));
                        }
                    } else {
                        ui.label(dim("0"));
                    }
                });
                row.col(|ui| {
                    ui.label(dim(&c.image));
                });
                row.col(|ui| {
                    ui.label(RichText::new(&c.id_short).font(mono.clone()).color(t.faint));
                });
                if row.response().double_clicked() {
                    clicked = Some((c.id_short.clone(), c.name.clone()));
                }
            });
        });
    clicked
}

#[cfg(test)]
mod tests {
    use super::*;
    use flanager_proto::MountStats;

    fn m(path: &str, used: u64, total: u64) -> MountStats {
        MountStats {
            mount_point: path.into(),
            fs_type: "btrfs".into(),
            used_bytes: used,
            total_bytes: total,
        }
    }

    #[test]
    fn addresses_are_masked_individually_on_each_visit() {
        let d = HostDetail {
            networks: vec![flanager_proto::NetStats {
                name: "test".into(),
                ipv4: vec!["198.51.100.238".into(), "192.0.2.2".into()],
                rx_bps: 0,
                tx_bps: 0,
                link_up: true,
            }],
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let frame = |reveals: &mut Addresses, events: Vec<egui::Event>| {
            let out = ctx.run(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.set_width(380.0);
                        network_card(ui, &d, reveals)
                    });
                },
            );
            out.shapes
                .into_iter()
                .filter_map(|s| match s.shape {
                    egui::Shape::Text(t) => Some((
                        t.galley.text().to_owned(),
                        t.visual_bounding_rect().center(),
                    )),
                    egui::Shape::Mesh(mesh) => {
                        let rect = mesh.calc_bounds();
                        assert!(rect.width() >= 96.0);
                        assert_eq!(rect.height(), 20.0);
                        Some(("blur".into(), rect.center()))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let mut reveals = Addresses::default();
        frame(&mut reveals, vec![]);
        let initial = frame(&mut reveals, vec![]);
        assert!(
            !initial
                .iter()
                .any(|(s, _)| s.starts_with("198.") || s.starts_with("192."))
        );
        let masks: Vec<_> = initial
            .iter()
            .filter(|(s, _)| s == "blur")
            .map(|(_, pos)| *pos)
            .collect();
        assert_eq!(masks.len(), 2);
        let pos = masks[0];
        assert_eq!(masks[1].y - pos.y, 22.0);
        for pressed in [true, false] {
            frame(
                &mut reveals,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    },
                ],
            );
        }
        let visible = frame(&mut reveals, vec![]);
        assert!(visible.iter().any(|(s, _)| s == "198.51.100.238"));
        assert!(!visible.iter().any(|(s, _)| s == "192.0.2.2"));
        assert_eq!(
            visible.iter().find(|(s, _)| s == "blur").unwrap().1,
            masks[1]
        );
        let rates = |shapes: &[(String, egui::Pos2)]| {
            shapes
                .iter()
                .filter(|(s, _)| s == "0 B/s")
                .map(|(_, pos)| *pos)
                .collect::<Vec<_>>()
        };
        assert_eq!(rates(&initial).len(), 2);
        assert_eq!(rates(&visible), rates(&initial));
        reveals.clear();
        assert!(
            !frame(&mut reveals, vec![])
                .iter()
                .any(|(s, _)| s.starts_with("192."))
        );
    }

    #[test]
    fn one_mount_per_filesystem() {
        let d = HostDetail {
            mounts: vec![
                m("/home", 30, 100),
                m("/", 30, 100),
                m("/boot", 9, 10),
                m("/var/tmp", 30, 100),
            ],
            ..Default::default()
        };
        let v: Vec<&str> = mounts_by_fill(&d, true)
            .iter()
            .map(|x| x.1.mount_point.as_str())
            .collect();
        assert_eq!(v, ["/boot", "/"]);
        assert_eq!(mounts_by_fill(&d, false).len(), 4);
    }
}
