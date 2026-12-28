//! The live process table: virtualized painted rows, sortable and resizable
//! columns that drop in a fixed order when narrow, text search, context
//! filters, and an inspector strip for the selected process.
//!
//! Selection and actions are bound to `(pid, start_time)`, so a recycled PID
//! is never mistaken for the process the user picked.

use std::cmp::Ordering;
use std::sync::Arc;

use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, RichText, Sense, Ui, Vec2};

use flanager_proto::{ContextKind, HostDetail, OsKind, ProcessContext, ProcessRow};

mod blockers;
use crate::overview::context_pill;
use crate::theme::tokens;
use crate::ufmt;
use crate::widgets::{
    dim, mono_font, paint_pill, paint_sort_arrow, paint_text, pill, prop_font, segmented,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcCol {
    Pid,
    Name,
    Where,
    User,
    State,
    Cpu,
    Gpu,
    Vram,
    Ram,
    DiskR,
    DiskW,
    Threads,
    Cmd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CtxFilter {
    #[default]
    All,
    Host,
    Docker,
    Wsl,
    Vm,
}

impl CtxFilter {
    fn matches(self, c: &ProcessContext) -> bool {
        match self {
            CtxFilter::All => true,
            CtxFilter::Host => c.kind() == ContextKind::Host,
            CtxFilter::Docker => c.kind() == ContextKind::Docker,
            CtxFilter::Wsl => c.kind() == ContextKind::Wsl,
            CtxFilter::Vm => c.kind() == ContextKind::Vm,
        }
    }
}

/// A process as the user picked it.
pub type ProcKey = (u32, u64);

pub struct ProcView {
    pub search: String,
    pub ctx: CtxFilter,
    /// (short id, display name) of the container the table is limited to.
    pub container: Option<(String, String)>,
    pub sort: ProcCol,
    pub desc: bool,
    pub selected: Option<ProcKey>,
    /// Scroll this process into view once.
    reveal: Option<ProcKey>,
    /// Short note shown in the toolbar (e.g. why filters were cleared).
    pub notice: Option<String>,
    /// Column widths, changed by dragging the header edges.
    widths: [f32; 13],
    /// Columns the user turned on or off; `None` follows the defaults.
    user_cols: [Option<bool>; 13],
    cache: Cache,
    pub freeze: Freeze,
    pub inspection: Option<blockers::Inspection>,
}

/// Pin one immutable sample. Pressing Ctrl takes ownership of an existing
/// button freeze, so releasing Ctrl always goes back to live data.
#[derive(Default)]
pub struct Freeze {
    sample: Option<Arc<HostDetail>>,
    ctrl: bool,
}

impl Freeze {
    pub fn update(&mut self, ctrl: bool) {
        if self.ctrl && !ctrl {
            self.sample = None;
        }
        self.ctrl = ctrl;
    }

    pub fn display(&mut self, live: &Arc<HostDetail>) -> Arc<HostDetail> {
        if self.ctrl && self.sample.is_none() {
            self.sample = Some(live.clone());
        }
        self.sample.as_ref().unwrap_or(live).clone()
    }

    fn toggle(&mut self, displayed: &Arc<HostDetail>) {
        if !self.ctrl && self.sample.take().is_none() {
            self.sample = Some(displayed.clone());
        }
    }
}

/// What the visible row list depends on.
#[derive(PartialEq)]
struct RowsKey {
    search: String,
    ctx: CtxFilter,
    container: Option<String>,
    sort: ProcCol,
    desc: bool,
}

/// Work that only changes when new data arrives (about once a second) or the
/// filters change, kept out of the per-frame path.
#[derive(Default)]
struct Cache {
    /// Held (not just compared by address) so the address cannot be reused
    /// by a newer frame while the cache still refers to it.
    detail: Option<Arc<HostDetail>>,
    text: Vec<RowText>,
    rows_key: Option<RowsKey>,
    rows: Vec<usize>,
    /// Some process reports GPU figures.
    any_gpu: bool,
}

/// Cell text for one process, formatted once per data frame. `None` cells
/// are measured zeros, painted dim.
struct RowText {
    pid: String,
    cpu: String,
    gpu: String,
    vram: String,
    ram: String,
    read: String,
    write: String,
    threads: String,
    zero: [bool; 7],
}

impl RowText {
    fn new(p: &ProcessRow) -> Self {
        let rate = |v: Option<u64>| ufmt::opt(v, ufmt::rate_short);
        Self {
            pid: p.pid.to_string(),
            cpu: ufmt::pct(p.cpu_pct),
            gpu: ufmt::opt(p.gpu_pct, ufmt::pct),
            vram: ufmt::opt(p.gpu_vram_bytes, ufmt::cap_short),
            ram: ufmt::cap_short(p.mem_rss_bytes),
            read: rate(p.disk_read_bps),
            write: rate(p.disk_write_bps),
            threads: ufmt::opt(p.threads, |t| t.to_string()),
            zero: [
                p.cpu_pct < 0.05,
                p.gpu_pct.is_none_or(|g| g < 0.05),
                p.gpu_vram_bytes.is_none_or(|v| v == 0),
                p.mem_rss_bytes == 0,
                p.disk_read_bps.is_none_or(|v| v == 0),
                p.disk_write_bps.is_none_or(|v| v == 0),
                p.threads.is_none(),
            ],
        }
    }
}

impl ProcView {
    /// Visible rows for `detail`, recomputed only when the data or the
    /// filters changed.
    pub fn rows(&mut self, detail: &Arc<HostDetail>) -> &[usize] {
        self.refresh_text(detail);
        let key = RowsKey {
            search: self.search.clone(),
            ctx: self.ctx,
            container: self.container.as_ref().map(|(id, _)| id.clone()),
            sort: self.sort,
            desc: self.desc,
        };
        if self.cache.rows_key.as_ref() != Some(&key) {
            self.cache.rows = visible_rows(self, &detail.processes);
            self.cache.rows_key = Some(key);
        }
        &self.cache.rows
    }

    fn refresh_text(&mut self, detail: &Arc<HostDetail>) {
        if self
            .cache
            .detail
            .as_ref()
            .is_some_and(|d| Arc::ptr_eq(d, detail))
        {
            return;
        }
        self.cache.text = detail.processes.iter().map(RowText::new).collect();
        self.cache.any_gpu = detail
            .processes
            .iter()
            .any(|p| p.gpu_pct.is_some() || p.gpu_vram_bytes.is_some());
        self.cache.detail = Some(detail.clone());
        self.cache.rows_key = None;
    }

    /// Select a process, sort by `sort` and scroll it into view, clearing
    /// filters that would hide it.
    pub fn reveal(&mut self, key: ProcKey, sort: ProcCol, detail: &Arc<HostDetail>) {
        if self.sort != sort {
            self.sort = sort;
            self.desc = true;
        }
        self.selected = Some(key);
        self.reveal = Some(key);
        let hidden = !self.rows(detail).iter().any(|&i| {
            let p = &detail.processes[i];
            (p.pid, p.start_time_unix) == key
        });
        if hidden {
            self.search.clear();
            self.ctx = CtxFilter::All;
            self.container = None;
            self.notice = Some("Filters cleared to show the process".into());
        }
    }

    /// Forget the selection and per-host filters (another host selected).
    pub fn reset_for_host(&mut self) {
        self.freeze = Freeze::default();
        self.inspection = None;
        self.selected = None;
        self.reveal = None;
        self.container = None;
        self.notice = None;
    }
}

impl Default for ProcView {
    fn default() -> Self {
        Self {
            search: String::new(),
            ctx: CtxFilter::All,
            container: None,
            sort: ProcCol::Cpu,
            desc: true,
            selected: None,
            reveal: None,
            notice: None,
            widths: COLUMNS.map(|c| c.2),
            user_cols: [None; 13],
            cache: Cache::default(),
            freeze: Freeze::default(),
            inspection: None,
        }
    }
}

pub enum ProcAction {
    Inspect(ProcKey),
    Kill {
        pid: u32,
        start_time_unix: u64,
        name: String,
        user: Option<String>,
        cmdline: String,
        force: bool,
    },
    FilterContainer {
        id: String,
        name: String,
    },
    JumpWsl {
        distro: Option<String>,
    },
}

/// Facts about the host the table needs.
pub struct HostCtx {
    pub os: Option<OsKind>,
    /// The host reports GPUs (process GPU columns default on).
    pub has_gpu: bool,
    /// `Err(reason)` when process actions are unavailable right now.
    pub inspect: Result<(), &'static str>,
    pub actions: Result<(), &'static str>,
}

pub fn search_id() -> egui::Id {
    egui::Id::new("process-search")
}

fn cmp_opt<T: PartialOrd>(a: Option<T>, b: Option<T>) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => a.partial_cmp(&b).unwrap_or(Ordering::Equal),
        (Some(_), None) => Ordering::Greater,
        (None, Some(_)) => Ordering::Less,
        (None, None) => Ordering::Equal,
    }
}

fn compare(col: ProcCol, a: &ProcessRow, b: &ProcessRow) -> Ordering {
    match col {
        ProcCol::Pid => a.pid.cmp(&b.pid),
        ProcCol::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
        ProcCol::Where => a.context.badge().cmp(&b.context.badge()),
        ProcCol::User => a.user.cmp(&b.user),
        ProcCol::State => a.state.label().cmp(b.state.label()),
        ProcCol::Cpu => a.cpu_pct.total_cmp(&b.cpu_pct),
        ProcCol::Gpu => cmp_opt(a.gpu_pct, b.gpu_pct),
        ProcCol::Vram => cmp_opt(a.gpu_vram_bytes, b.gpu_vram_bytes),
        ProcCol::Ram => a.mem_rss_bytes.cmp(&b.mem_rss_bytes),
        ProcCol::DiskR => cmp_opt(
            a.disk_read_bps.map(|r| r + a.disk_write_bps.unwrap_or(0)),
            b.disk_read_bps.map(|r| r + b.disk_write_bps.unwrap_or(0)),
        ),
        ProcCol::DiskW => cmp_opt(a.disk_write_bps, b.disk_write_bps),
        ProcCol::Threads => cmp_opt(a.threads, b.threads),
        ProcCol::Cmd => a.cmdline.cmp(&b.cmdline),
    }
}

/// Indices of rows passing the filters, in display order.
pub fn visible_rows(view: &ProcView, procs: &[ProcessRow]) -> Vec<usize> {
    let needle = view.search.trim().to_lowercase();
    let mut idx: Vec<usize> = procs
        .iter()
        .enumerate()
        .filter(|(_, p)| view.ctx.matches(&p.context))
        .filter(|(_, p)| match (&view.container, &p.context) {
            (None, _) => true,
            (Some((id, _)), ProcessContext::Docker { container_id, .. }) => container_id == id,
            (Some(_), _) => false,
        })
        .filter(|(_, p)| {
            needle.is_empty()
                || p.name.to_lowercase().contains(&needle)
                || p.cmdline.to_lowercase().contains(&needle)
                || p.pid.to_string() == needle
                || p.user
                    .as_deref()
                    .is_some_and(|u| u.to_lowercase().contains(&needle))
                || p.context.badge().to_lowercase().contains(&needle)
        })
        .map(|(i, _)| i)
        .collect();
    idx.sort_by(|&a, &b| {
        let o = compare(view.sort, &procs[a], &procs[b]);
        let o = if view.desc { o.reverse() } else { o };
        o.then(procs[a].pid.cmp(&procs[b].pid))
    });
    idx
}

/// Toolbar: search box, context filter, container chip, columns menu.
pub fn toolbar(
    ui: &mut Ui,
    view: &mut ProcView,
    shown: usize,
    detail: &Arc<HostDetail>,
    focus: bool,
    host: &HostCtx,
) {
    let t = tokens();
    ui.horizontal(|ui| {
        ui.set_height(30.0);
        let total = detail.processes.len();
        let width = ui.available_width();
        let frozen = view.freeze.sample.is_some();
        let button = egui::Button::new(if frozen { "Unfreeze" } else { "Freeze" })
            .selected(frozen)
            .min_size(Vec2::new(72.0, 22.0));
        if ui
            .add(button)
            .on_hover_text("Freeze this list only. Hold Ctrl to freeze, release Ctrl to resume.")
            .clicked()
        {
            view.freeze.toggle(detail);
        }
        let te = egui::TextEdit::singleline(&mut view.search)
            .id(search_id())
            .hint_text("Search name, command, user, PID  ( / )")
            .desired_width((width - 570.0).clamp(110.0, 260.0));
        let r = ui.add(te);
        if focus {
            r.request_focus();
        }
        if r.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            view.search.clear();
            r.surrender_focus();
        }
        if r.changed() {
            view.notice = None;
        }
        let filters = [
            (CtxFilter::All, "All"),
            (CtxFilter::Host, "Host"),
            (CtxFilter::Docker, "Docker"),
            (CtxFilter::Wsl, "WSL"),
            (CtxFilter::Vm, "VM"),
        ];
        let labels: Vec<&str> = filters.iter().map(|f| f.1).collect();
        let sel = filters.iter().position(|f| f.0 == view.ctx).unwrap_or(0);
        if let Some(i) = segmented(ui, &labels, sel) {
            view.ctx = filters[i].0;
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let resp = ui.button("Columns");
            egui::Popup::menu(&resp)
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                .show(|ui| {
                    for (i, c) in COLUMNS.iter().enumerate() {
                        if c.0 == ProcCol::Name {
                            continue;
                        }
                        let mut on = view.user_cols[i].unwrap_or_else(|| auto_visible(c.0, host));
                        if ui.checkbox(&mut on, c.5).changed() {
                            view.user_cols[i] = Some(on);
                        }
                    }
                    ui.separator();
                    if ui.button("Reset columns").clicked() {
                        view.user_cols = [None; 13];
                        view.widths = COLUMNS.map(|c| c.2);
                    }
                });
            let count = if shown == total {
                format!("{total} processes")
            } else {
                format!("{shown} of {total}")
            };
            ui.label(dim(count));
        });
    });
    if view.container.is_some() || view.notice.is_some() {
        ui.horizontal_wrapped(|ui| {
            let mut clear = false;
            if let Some((_, name)) = &view.container
                && pill(ui, &format!("docker:{name}  ×"), t.docker)
                    .on_hover_text("Showing only this container's processes. Click to clear.")
                    .clicked()
            {
                clear = true;
            }
            if clear {
                view.container = None;
            }
            if let Some(n) = &view.notice {
                ui.label(RichText::new(n).size(11.5).color(t.muted));
            }
        });
    }
}

/// Columns in display order: key, heading, initial and minimum width,
/// right-aligned, menu label.
const COLUMNS: [(ProcCol, &str, f32, f32, bool, &str); 13] = [
    (ProcCol::Pid, "PID", 64.0, 40.0, true, "PID"),
    (ProcCol::Name, "NAME", 170.0, 70.0, false, "Name"),
    (
        ProcCol::Where,
        "WHERE",
        104.0,
        50.0,
        false,
        "Where (host, docker, wsl, vm)",
    ),
    (ProcCol::User, "USER", 96.0, 40.0, false, "User"),
    (ProcCol::State, "STATE", 74.0, 40.0, false, "State"),
    (ProcCol::Cpu, "CPU/core", 74.0, 50.0, true, "CPU per core"),
    (ProcCol::Gpu, "GPU", 56.0, 40.0, true, "GPU"),
    (ProcCol::Vram, "GPU MEM", 70.0, 44.0, true, "GPU memory"),
    (ProcCol::Ram, "RAM", 66.0, 44.0, true, "RAM (resident)"),
    (ProcCol::DiskR, "READ/s", 66.0, 44.0, true, "Disk read"),
    (ProcCol::DiskW, "WRITE/s", 70.0, 44.0, true, "Disk write"),
    (ProcCol::Threads, "THR", 50.0, 34.0, true, "Threads"),
    (ProcCol::Cmd, "COMMAND", 120.0, 120.0, false, "Command line"),
];

/// Dropped first to last when the visible columns do not fit.
const DROP_ORDER: [ProcCol; 9] = [
    ProcCol::Threads,
    ProcCol::State,
    ProcCol::User,
    ProcCol::Cmd,
    ProcCol::DiskW,
    ProcCol::DiskR,
    ProcCol::Vram,
    ProcCol::Where,
    ProcCol::Pid,
];

const ROW_H: f32 = 22.0;
const HEADER_H: f32 = 24.0;
/// Space between a cell's text and the column edges.
const CELL_PAD: f32 = 6.0;

fn auto_visible(col: ProcCol, host: &HostCtx) -> bool {
    match col {
        // Windows reports no meaningful run state.
        ProcCol::State => host.os != Some(OsKind::Windows),
        ProcCol::Gpu | ProcCol::Vram => host.has_gpu,
        _ => true,
    }
}

/// Visible columns as `(column index, left edge, right edge)`.
fn layout(view: &ProcView, host: &HostCtx, left: f32, width: f32) -> Vec<(usize, f32, f32)> {
    let mut on: [bool; 13] = std::array::from_fn(|i| {
        let auto = auto_visible(COLUMNS[i].0, host)
            || (matches!(COLUMNS[i].0, ProcCol::Gpu | ProcCol::Vram) && view.cache.any_gpu);
        view.user_cols[i].unwrap_or(auto)
    });
    let need = |on: &[bool; 13]| -> f32 {
        (0..13)
            .filter(|i| on[*i])
            .map(|i| {
                if COLUMNS[i].0 == ProcCol::Cmd {
                    COLUMNS[i].3
                } else {
                    view.widths[i]
                }
            })
            .sum()
    };
    for d in DROP_ORDER {
        if need(&on) <= width {
            break;
        }
        let i = COLUMNS.iter().position(|c| c.0 == d).expect("column");
        // A column the user turned on stays.
        if view.user_cols[i] != Some(true) {
            on[i] = false;
        }
    }
    let mut out = Vec::with_capacity(13);
    let mut x = left;
    let last = (0..13).rev().find(|i| on[*i]).unwrap_or(1);
    for i in 0..13 {
        if !on[i] {
            continue;
        }
        let w = if i == last {
            (left + width - x).max(COLUMNS[i].3)
        } else {
            view.widths[i]
        };
        out.push((i, x, x + w));
        x += w;
    }
    out
}

/// Paint one line of text into a cell, clipped to it.
fn paint_cell(
    painter: &egui::Painter,
    cell: Rect,
    text: &str,
    font: &FontId,
    color: Color32,
    right: bool,
) -> Rect {
    let inner = cell.shrink2(Vec2::new(CELL_PAD, 0.0));
    if right {
        paint_text(
            painter,
            Pos2::new(inner.right(), inner.center().y),
            Align2::RIGHT_CENTER,
            text,
            font.clone(),
            color,
            inner.width(),
        )
    } else {
        paint_text(
            painter,
            Pos2::new(inner.left(), inner.center().y),
            Align2::LEFT_CENTER,
            text,
            font.clone(),
            color,
            inner.width(),
        )
    }
}

fn header(ui: &mut Ui, view: &mut ProcView, cols: &[(usize, f32, f32)]) {
    let t = tokens();
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, HEADER_H), Sense::hover());
    let font = prop_font(11.0);
    for (n, &(i, l, r)) in cols.iter().enumerate() {
        let (col, title, _, min, right, _) = COLUMNS[i];
        let cell = Rect::from_x_y_ranges(l..=r, rect.y_range());
        let resp = ui.interact(cell, ui.id().with(("proc-col", i)), Sense::click());
        let active = view.sort == col;
        let color = if active || resp.hovered() {
            t.text
        } else {
            t.muted
        };
        let painter = ui.painter();
        let text = paint_cell(painter, cell, title, &font, color, right);
        if active {
            let x = if right {
                text.left() - 7.0
            } else {
                text.right() + 7.0
            };
            paint_sort_arrow(painter, Pos2::new(x, cell.center().y), view.desc, t.text2);
        }
        let resp = match col {
            ProcCol::Cpu => resp.on_hover_text("100% = one logical core"),
            ProcCol::DiskR => resp.on_hover_text("Sorts by read + write"),
            _ => resp,
        };
        if resp.clicked() {
            if active {
                view.desc = !view.desc;
            } else {
                view.sort = col;
                // Numbers default to largest-first, text to A-Z.
                view.desc = !matches!(
                    col,
                    ProcCol::Name
                        | ProcCol::Where
                        | ProcCol::User
                        | ProcCol::State
                        | ProcCol::Cmd
                        | ProcCol::Pid
                );
            }
        }
        if n + 1 < cols.len() {
            let edge = Rect::from_x_y_ranges(r - 3.0..=r + 3.0, rect.y_range());
            let handle = ui
                .interact(edge, ui.id().with(("proc-col-resize", i)), Sense::drag())
                .on_hover_cursor(egui::CursorIcon::ResizeHorizontal);
            if handle.dragged() {
                view.widths[i] = (view.widths[i] + handle.drag_delta().x).max(min);
            }
            if handle.hovered() || handle.dragged() {
                ui.painter().vline(
                    r,
                    rect.y_range().shrink(4.0),
                    egui::Stroke::new(1.0_f32, t.outline),
                );
            }
        }
    }
    ui.painter().hline(
        rect.x_range(),
        rect.bottom() - 0.5,
        egui::Stroke::new(1.0_f32, t.separator),
    );
}

/// The table. Uses the rows from [`ProcView::rows`] for the same `detail`.
///
/// Rows are one interactive area each with their cells painted directly:
/// the per-cell layouts of a table widget were most of the UI's per-frame
/// cost with a few dozen rows visible.
pub fn table(
    ui: &mut Ui,
    view: &mut ProcView,
    detail: &Arc<HostDetail>,
    host: &HostCtx,
) -> Option<ProcAction> {
    let t = tokens();
    view.rows(detail);
    let procs = &detail.processes;
    let mut action = None;
    let width = ui.available_width();
    let left = ui.max_rect().left();
    let cols = layout(view, host, left, width);
    header(ui, view, &cols);

    let body_font = prop_font(13.0);
    let mono = mono_font(12.0);
    let selected = view.selected;
    let reveal = view.reveal.take();
    let cache = &view.cache;
    let rows = &cache.rows;
    let mut clicked = None;
    let mut area = egui::ScrollArea::vertical()
        .id_salt("process-table")
        .auto_shrink([false, false]);
    if let Some(key) = reveal
        && let Some(pos) = rows
            .iter()
            .position(|&i| (procs[i].pid, procs[i].start_time_unix) == key)
    {
        let viewport = ui.available_height();
        area = area.vertical_scroll_offset((pos as f32 * ROW_H - viewport / 3.0).max(0.0));
    }
    ui.spacing_mut().item_spacing.y = 0.0;
    area.show_rows(ui, ROW_H, rows.len(), |ui, range| {
        ui.spacing_mut().item_spacing.y = 0.0;
        for i in range {
            let p = &procs[rows[i]];
            let tx = &cache.text[rows[i]];
            let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::click());
            let resp = resp.on_hover_cursor(egui::CursorIcon::Default);
            if !ui.is_rect_visible(rect) {
                continue;
            }
            let is_sel = selected == Some((p.pid, p.start_time_unix));
            let painter = ui.painter();
            if is_sel {
                painter.rect_filled(rect, 0, t.selected);
                painter.vline(rect.left() + 1.0, rect.y_range(), egui::Stroke::new(2.0_f32, t.accent));
            } else if resp.hovered() {
                painter.rect_filled(rect, 0, t.hover);
            } else if i % 2 == 1 {
                painter.rect_filled(rect, 0, t.stripe);
            }
            let mut name_rect = Rect::NOTHING;
            let mut badge_rect = Rect::NOTHING;
            for &(c, l, r) in &cols {
                let cell = Rect::from_x_y_ranges(l..=r, rect.y_range());
                let num = |k: usize, s: &str| {
                    let color = if tx.zero[k] { t.faint } else { t.text };
                    paint_cell(painter, cell, s, &mono, color, true);
                };
                match COLUMNS[c].0 {
                    ProcCol::Pid => {
                        paint_cell(painter, cell, &tx.pid, &mono, t.muted, true);
                    }
                    ProcCol::Name => {
                        name_rect = paint_cell(painter, cell, &p.name, &body_font, t.text, false);
                    }
                    ProcCol::Where => {
                        let inner = cell.shrink2(Vec2::new(CELL_PAD, 0.0));
                        match context_pill(&p.context) {
                            Some((text, color)) => {
                                badge_rect = paint_pill(
                                    &painter.with_clip_rect(inner.intersect(painter.clip_rect())),
                                    inner.left_center(),
                                    &text,
                                    color,
                                );
                            }
                            None => {
                                paint_cell(painter, cell, "host", &body_font, t.faint, false);
                            }
                        }
                    }
                    ProcCol::User => {
                        paint_cell(
                            painter,
                            cell,
                            p.user.as_deref().unwrap_or(ufmt::MISSING),
                            &body_font,
                            t.text2,
                            false,
                        );
                    }
                    ProcCol::State => {
                        paint_cell(painter, cell, p.state.label(), &body_font, t.muted, false);
                    }
                    ProcCol::Cpu => num(0, &tx.cpu),
                    ProcCol::Gpu => num(1, &tx.gpu),
                    ProcCol::Vram => num(2, &tx.vram),
                    ProcCol::Ram => num(3, &tx.ram),
                    ProcCol::DiskR => num(4, &tx.read),
                    ProcCol::DiskW => num(5, &tx.write),
                    ProcCol::Threads => num(6, &tx.threads),
                    ProcCol::Cmd => {
                        paint_cell(painter, cell, &p.cmdline, &mono, t.muted, false);
                    }
                }
            }
            resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Other, true, &p.name));

            let pointer = resp.hover_pos();
            let on_badge = pointer.is_some_and(|pos| badge_rect.contains(pos));
            let badge_hint = match &p.context {
                ProcessContext::Docker { .. } => Some("Show only this container's processes"),
                ProcessContext::Wsl { .. } => Some(
                    "WSL2 workload seen from the Windows host. Click to open a linked in-guest agent, if configured.",
                ),
                ProcessContext::Vm { .. } => {
                    Some("Virtual machine worker; guest processes are not visible from the host.")
                }
                ProcessContext::Host => None,
            };
            if resp.clicked() && on_badge && badge_hint.is_some() {
                match &p.context {
                    ProcessContext::Docker {
                        container_id,
                        container_name,
                    } => {
                        action = Some(ProcAction::FilterContainer {
                            id: container_id.clone(),
                            name: container_name.clone().unwrap_or_else(|| container_id.clone()),
                        });
                    }
                    ProcessContext::Wsl { distro } => {
                        action = Some(ProcAction::JumpWsl {
                            distro: distro.clone(),
                        });
                    }
                    _ => {}
                }
            } else if resp.clicked() {
                clicked = Some((p.pid, p.start_time_unix));
            }
            if on_badge {
                if let Some(h) = badge_hint {
                    resp.clone().on_hover_text_at_pointer(h);
                }
            } else if !p.cmdline.is_empty() && pointer.is_some_and(|pos| name_rect.contains(pos)) {
                resp.clone().on_hover_text_at_pointer(&p.cmdline);
            }
            resp.context_menu(|ui| {
                clicked = Some((p.pid, p.start_time_unix));
                ui.label(RichText::new(format!("{} ({})", p.name, p.pid)).color(t.text));
                ui.separator();
                if ui.button("Copy command line").clicked() {
                    ui.ctx().copy_text(command_or_name(p));
                    ui.close();
                }
                if ui.button("Copy PID").clicked() {
                    ui.ctx().copy_text(p.pid.to_string());
                    ui.close();
                }
                ui.separator();
                if blockers::button(ui, p, host, "Find blockers") {
                    action = Some(ProcAction::Inspect((p.pid, p.start_time_unix)));
                    ui.close();
                }
                if let Some(a) = kill_buttons(ui, p, host) {
                    action = Some(a);
                    ui.close();
                }
            });
        }
    });
    if let Some(key) = clicked {
        view.selected = Some(key);
    }
    action
}

fn command_or_name(p: &ProcessRow) -> String {
    if p.cmdline.is_empty() {
        p.name.clone()
    } else {
        p.cmdline.clone()
    }
}

/// End/terminate buttons, disabled with the reason when actions are
/// unavailable.
fn kill_buttons(ui: &mut Ui, p: &ProcessRow, host: &HostCtx) -> Option<ProcAction> {
    let t = tokens();
    let available = host.actions.and(if p.start_time_unix == 0 {
        Err("Process identity unavailable")
    } else {
        Ok(())
    });
    let enabled = available.is_ok();
    let reason = available.err().unwrap_or("");
    let kill = |force: bool| ProcAction::Kill {
        pid: p.pid,
        start_time_unix: p.start_time_unix,
        name: p.name.clone(),
        user: p.user.clone(),
        cmdline: p.cmdline.clone(),
        force,
    };
    let mut out = None;
    let buttons: &[(&str, bool, bool)] = if host.os == Some(OsKind::Windows) {
        &[("Force kill…", true, true)]
    } else {
        &[("Terminate…", false, false), ("Force kill…", true, true)]
    };
    // Laid out from the right, the last button comes first.
    let from_right = ui.layout().main_dir() == egui::Direction::RightToLeft;
    for n in 0..buttons.len() {
        let (label, force, danger) = buttons[if from_right { buttons.len() - 1 - n } else { n }];
        let text = if danger && enabled {
            RichText::new(label).color(t.bad)
        } else {
            RichText::new(label)
        };
        let r = ui
            .add_enabled(enabled, egui::Button::new(text))
            .on_disabled_hover_text(reason);
        if r.clicked() {
            out = Some(kill(force));
        }
    }
    out
}

/// The buttons that end a process and the one that inspects it, for a
/// place other than this tab. Each is disabled with its reason when the
/// host does not allow it now.
pub fn action_buttons(
    ui: &mut Ui,
    p: &ProcessRow,
    host: &HostCtx,
    inspect: &str,
) -> Option<ProcAction> {
    let mut action = kill_buttons(ui, p, host);
    if blockers::button(ui, p, host, inspect) {
        action = Some(ProcAction::Inspect((p.pid, p.start_time_unix)));
    }
    action
}

/// Strip under the table for the selected process. Returns an action and
/// whether the strip was closed.
pub fn inspector(
    ui: &mut Ui,
    view: &mut ProcView,
    detail: &Arc<HostDetail>,
    live: &HostDetail,
    host: &HostCtx,
) -> Option<ProcAction> {
    let t = tokens();
    let key = view.selected?;
    if view.inspection.as_ref().is_some_and(|i| i.target != key) {
        view.inspection = None;
    }
    let p = detail
        .processes
        .iter()
        .find(|p| (p.pid, p.start_time_unix) == key);
    let mut action = None;
    let mut close = false;
    ui.add_space(4.0);
    let (top, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
    ui.painter().hline(
        top.x_range(),
        top.top(),
        egui::Stroke::new(1.0_f32, t.separator),
    );
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| match p {
        Some(p) => {
            ui.label(RichText::new(&p.name).size(14.0).color(t.text));
            if let Some((text, color)) = context_pill(&p.context) {
                pill(ui, &text, color);
            }
            let mut facts = vec![format!("PID {}", p.pid)];
            if let Some(pp) = p.ppid {
                facts.push(format!("parent {pp}"));
            }
            if let Some(u) = &p.user {
                facts.push(u.clone());
            }
            if let Some(th) = p.threads {
                facts.push(format!("{th} threads"));
            }
            facts.push(format!(
                "CPU {} · RAM {}",
                ufmt::pct(p.cpu_pct),
                ufmt::cap(p.mem_rss_bytes)
            ));
            ui.label(
                RichText::new(facts.join(" · "))
                    .font(mono_font(11.5))
                    .color(t.muted),
            );
        }
        None => {
            ui.label(dim(format!("PID {} has exited.", key.0)));
        }
    });
    ui.horizontal_wrapped(|ui| {
        if ui
            .add(egui::Button::new("×").frame(false))
            .on_hover_text("Close (Esc)")
            .clicked()
        {
            close = true;
        }
        if let Some(p) = p {
            if let Some(a) = kill_buttons(ui, p, host) {
                action = Some(a);
            }
            if blockers::button(ui, p, host, "Find blockers") {
                action = Some(ProcAction::Inspect(key));
            }
            if ui.button("Copy command").clicked() {
                ui.ctx().copy_text(command_or_name(p));
            }
        }
    });
    if let Some(p) = p {
        let cmd = command_or_name(p);
        let w = ui.available_width();
        let (r, resp) = ui.allocate_exact_size(Vec2::new(w, 20.0), Sense::hover());
        paint_text(
            ui.painter(),
            r.left_center(),
            Align2::LEFT_CENTER,
            &cmd,
            mono_font(12.0),
            t.text2,
            w,
        );
        resp.on_hover_ui(|ui| {
            ui.set_max_width(720.0);
            ui.add(egui::Label::new(RichText::new(&cmd).font(mono_font(11.5))).wrap());
        });
    }
    if let Some(report) = &mut view.inspection {
        let mut hide = false;
        if let Some(a) = report.show(ui, live, host, &mut hide) {
            action = Some(a);
        }
        if hide {
            view.inspection = None;
        }
    }
    if close {
        view.selected = None;
        view.inspection = None;
    }
    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use flanager_proto::ProcState;

    #[test]
    fn button_and_ctrl_share_a_single_snapshot() {
        let mut f = Freeze::default();
        let a = Arc::new(HostDetail::default());
        let b = Arc::new(HostDetail::default());
        f.toggle(&a);
        f.update(false);
        assert!(Arc::ptr_eq(&f.display(&b), &a));
        f.toggle(&a);
        assert!(Arc::ptr_eq(&f.display(&b), &b));
        for pinned in [false, true] {
            if pinned {
                f.toggle(&a);
            }
            f.update(true);
            assert!(Arc::ptr_eq(&f.display(&a), &a));
            f.update(true);
            assert!(Arc::ptr_eq(&f.display(&b), &a));
            f.update(false);
            assert!(Arc::ptr_eq(&f.display(&b), &b));
        }
    }

    fn row(pid: u32, name: &str, cpu: f32, ctx: ProcessContext) -> ProcessRow {
        ProcessRow {
            pid,
            ppid: None,
            start_time_unix: 0,
            name: name.into(),
            context: ctx,
            user: Some("me".into()),
            state: ProcState::Running,
            cpu_pct: cpu,
            gpu_pct: None,
            gpu_vram_bytes: None,
            mem_rss_bytes: 1,
            disk_read_bps: None,
            disk_write_bps: None,
            threads: None,
            cmdline: format!("/bin/{name} --x"),
        }
    }

    fn docker(id: &str) -> ProcessContext {
        ProcessContext::Docker {
            container_id: id.into(),
            container_name: Some(format!("c-{id}")),
        }
    }

    #[test]
    fn filters_and_sorts() {
        let procs = vec![
            row(1, "cargo", 182.0, ProcessContext::Host),
            row(2, "python", 94.0, docker("aaa")),
            row(3, "python", 10.0, docker("bbb")),
            row(4, "vmmemWSL", 50.0, ProcessContext::Wsl { distro: None }),
        ];
        let mut v = ProcView::default();
        assert_eq!(visible_rows(&v, &procs), vec![0, 1, 3, 2]);
        v.ctx = CtxFilter::Docker;
        assert_eq!(visible_rows(&v, &procs), vec![1, 2]);
        v.container = Some(("bbb".into(), "c-bbb".into()));
        assert_eq!(visible_rows(&v, &procs), vec![2]);
        v = ProcView {
            search: "PYTH".into(),
            ..Default::default()
        };
        assert_eq!(visible_rows(&v, &procs), vec![1, 2]);
        v = ProcView {
            search: "4".into(),
            ..Default::default()
        };
        assert_eq!(visible_rows(&v, &procs), vec![3], "exact PID match");
        v = ProcView {
            sort: ProcCol::Name,
            desc: false,
            ..Default::default()
        };
        assert_eq!(visible_rows(&v, &procs), vec![0, 1, 2, 3]);
        v = ProcView {
            ctx: CtxFilter::Wsl,
            ..Default::default()
        };
        assert_eq!(visible_rows(&v, &procs), vec![3]);
    }

    #[test]
    fn reveal_clears_filters_that_hide_the_process() {
        let d = Arc::new(HostDetail {
            processes: vec![
                row(1, "cargo", 5.0, ProcessContext::Host),
                row(2, "python", 9.0, docker("aaa")),
            ],
            ..Default::default()
        });
        let mut v = ProcView {
            search: "cargo".into(),
            ..Default::default()
        };
        v.reveal((2, 0), ProcCol::Ram, &d);
        assert!(v.search.is_empty());
        assert_eq!(v.selected, Some((2, 0)));
        assert_eq!(v.sort, ProcCol::Ram);
        assert!(v.notice.is_some());
        let mut v = ProcView::default();
        v.reveal((1, 0), ProcCol::Cpu, &d);
        assert!(v.notice.is_none());
    }

    #[test]
    fn narrow_tables_drop_columns_in_order() {
        let v = ProcView::default();
        let host = HostCtx {
            os: Some(OsKind::Linux),
            has_gpu: true,
            inspect: Ok(()),
            actions: Ok(()),
        };
        let wide = layout(&v, &host, 0.0, 2000.0);
        assert_eq!(wide.len(), 13);
        assert_eq!(wide.last().unwrap().2, 2000.0);
        let narrow = layout(&v, &host, 0.0, 700.0);
        let cols: Vec<ProcCol> = narrow.iter().map(|c| COLUMNS[c.0].0).collect();
        assert!(!cols.contains(&ProcCol::Threads));
        assert!(cols.contains(&ProcCol::Name) && cols.contains(&ProcCol::Cpu));
        let win = HostCtx {
            os: Some(OsKind::Windows),
            has_gpu: false,
            inspect: Ok(()),
            actions: Ok(()),
        };
        let cols: Vec<ProcCol> = layout(&v, &win, 0.0, 2000.0)
            .iter()
            .map(|c| COLUMNS[c.0].0)
            .collect();
        assert!(!cols.contains(&ProcCol::State) && !cols.contains(&ProcCol::Gpu));
    }
}
