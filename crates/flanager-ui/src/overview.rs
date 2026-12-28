//! The Overview tab: trace bands on one shared time axis beside the
//! hardware's vital signs, over a dock with the busiest processes, the
//! containers and what needs attention.
//!
//! Traces are built once per new sample (keyed by the host's history
//! revision, the span and the plot width) as at most two points per time
//! bucket, so hover frames only map cached points to the screen.

use std::sync::Arc;

use eframe::egui::{self, Align2, Color32, Pos2, Rect, Sense, Stroke, Ui, Vec2};

use flanager_proto::{HostDetail, HostStaticInfo, HostSummary, ProcessContext, ProcessRow};

use crate::attention::{self, Finding, Severity, Target};
use crate::processes::{self, HostCtx, ProcAction, ProcCol, ProcKey};
use crate::theme::tokens;
use crate::ufmt;
use crate::views;
use crate::widgets::{
    LINE, block_title, cell_text, link_button, matrix, mcol, mono_font, paint_meter, paint_pill,
    paint_text, paint_trace, prop_font, severity_color, stats, tab_strip,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Span {
    Min1,
    Min5,
    All,
}

impl Span {
    fn secs(self) -> Option<u64> {
        match self {
            Span::Min1 => Some(60),
            Span::Min5 => Some(300),
            Span::All => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Metric {
    Cpu,
    Ram,
    Gpu,
    GpuMem,
    Net,
    Disk,
}

const METRICS: [Metric; 6] = [
    Metric::Cpu,
    Metric::Ram,
    Metric::Gpu,
    Metric::GpuMem,
    Metric::Net,
    Metric::Disk,
];

impl Metric {
    fn label(self) -> &'static str {
        match self {
            Metric::Cpu => "CPU",
            Metric::Ram => "RAM",
            Metric::Gpu => "GPU",
            Metric::GpuMem => "VRAM",
            Metric::Net => "NET",
            Metric::Disk => "DISK",
        }
    }

    fn is_pct(self) -> bool {
        !matches!(self, Metric::Net | Metric::Disk)
    }

    fn color(self) -> Color32 {
        let t = tokens();
        match self {
            Metric::Cpu => t.cpu,
            Metric::Ram => t.ram,
            Metric::Gpu => t.gpu,
            Metric::GpuMem => t.gpu_mem,
            Metric::Net => t.net,
            Metric::Disk => t.disk,
        }
    }

    fn value(self, s: &HostSummary, mem_total: Option<u64>) -> Option<f32> {
        match self {
            Metric::Cpu => Some(s.cpu_total_pct),
            Metric::Ram => mem_total
                .filter(|t| *t > 0)
                .map(|t| s.mem_used_bytes as f32 / t as f32 * 100.0),
            Metric::Gpu => s.gpu_load().map(|l| l.total_pct),
            Metric::GpuMem => gpu_mem(s).map(|(u, t)| u as f32 / t as f32 * 100.0),
            Metric::Net => Some((s.net_rx_bps + s.net_tx_bps) as f32),
            Metric::Disk => Some((s.disk_read_bps + s.disk_write_bps) as f32),
        }
    }

    fn bytes(self, s: &HostSummary) -> Option<u64> {
        match self {
            Metric::Ram => Some(s.mem_used_bytes),
            Metric::GpuMem => gpu_mem(s).map(|(u, _)| u),
            _ => None,
        }
    }

    fn top(self) -> Option<TopMetric> {
        match self {
            Metric::Cpu => Some(TopMetric::Cpu),
            Metric::Ram => Some(TopMetric::Ram),
            Metric::Gpu => Some(TopMetric::Gpu),
            Metric::GpuMem => Some(TopMetric::GpuMem),
            Metric::Disk => Some(TopMetric::Io),
            Metric::Net => None,
        }
    }
}

fn gpu_mem(s: &HostSummary) -> Option<(u64, u64)> {
    s.gpu_vram_used_bytes
        .zip(s.gpu_vram_total_bytes)
        .filter(|(_, t)| *t > 0)
}

/// What the top-processes list ranks by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopMetric {
    Cpu,
    Ram,
    Gpu,
    GpuMem,
    Io,
}

impl TopMetric {
    pub fn sort_col(self) -> ProcCol {
        match self {
            TopMetric::Cpu => ProcCol::Cpu,
            TopMetric::Ram => ProcCol::Ram,
            TopMetric::Gpu => ProcCol::Gpu,
            TopMetric::GpuMem => ProcCol::Vram,
            TopMetric::Io => ProcCol::DiskR,
        }
    }

    fn key(self, p: &ProcessRow) -> f64 {
        match self {
            TopMetric::Cpu => p.cpu_pct as f64,
            TopMetric::Ram => p.mem_rss_bytes as f64,
            TopMetric::Gpu => p.gpu_pct.unwrap_or(0.0) as f64,
            TopMetric::GpuMem => p.gpu_vram_bytes.unwrap_or(0) as f64,
            TopMetric::Io => (p.disk_read_bps.unwrap_or(0) + p.disk_write_bps.unwrap_or(0)) as f64,
        }
    }
}

pub enum OverviewAction {
    /// Show this process in the Processes tab, sorted by `sort`.
    OpenProcess {
        pid: u32,
        start_time_unix: u64,
        sort: ProcCol,
    },
    AllProcesses {
        sort: ProcCol,
    },
    Hardware,
    /// Go where a finding points.
    Follow(Target),
    /// Something asked of a process or a container in the dock.
    Proc(ProcAction),
}

/// What the dock under the traces lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dock {
    Processes,
    Containers,
    Alerts,
}

const DOCKS: [Dock; 3] = [Dock::Processes, Dock::Containers, Dock::Alerts];

/// Processes the dock ranks at most; it shows as many as fit.
const TOP: usize = 16;

/// A process of the dock with its cells, formatted once per sample.
struct TopRow {
    idx: usize,
    pid: String,
    /// CPU, RAM, GPU, GPU memory and disk I/O.
    text: [String; 5],
    /// Measured zeros and missing readings, painted dim.
    zero: [bool; 5],
}

impl TopRow {
    fn new(idx: usize, p: &ProcessRow) -> Self {
        let io = p.disk_read_bps.zip(p.disk_write_bps);
        Self {
            idx,
            pid: p.pid.to_string(),
            text: [
                ufmt::pct(p.cpu_pct),
                ufmt::cap_short(p.mem_rss_bytes),
                ufmt::opt(p.gpu_pct, ufmt::pct),
                ufmt::opt(p.gpu_vram_bytes, ufmt::cap_short),
                ufmt::opt(io, |(r, w)| {
                    format!("{} / {}", ufmt::rate_short(r), ufmt::rate_short(w))
                }),
            ],
            zero: [
                p.cpu_pct < 0.05,
                p.mem_rss_bytes == 0,
                p.gpu_pct.is_none_or(|g| g < 0.05),
                p.gpu_vram_bytes.is_none_or(|v| v == 0),
                io.is_none_or(|(r, w)| r + w == 0),
            ],
        }
    }
}

/// Everything the Overview draws for one host.
pub struct Input<'a> {
    pub host_id: &'a str,
    /// The history's revision, or a fixed value for a paused snapshot.
    pub revision: u64,
    pub paused: bool,
    pub history: (&'a [HostSummary], &'a [HostSummary]),
    pub latest: Option<&'a HostSummary>,
    pub detail: Option<&'a Arc<HostDetail>>,
    pub info: Option<&'a HostStaticInfo>,
    pub mem_total: Option<u64>,
    /// Longest pause between samples that is not drawn as a gap.
    pub gap_ms: u64,
    /// Whether the newest sample is current.
    pub live: bool,
    pub ram_level: Option<Severity>,
    pub gpu_mem_level: Option<Severity>,
    /// What needs attention on this host now.
    pub alerts: &'a [Finding],
    /// What may be done to its processes.
    pub host: &'a HostCtx,
    pub is_local: bool,
    pub allow_actions: bool,
}

pub struct OverviewState {
    pub span: Span,
    pub top: TopMetric,
    pub dock: Dock,
    /// The process picked in the dock, for its buttons.
    pub picked: Option<ProcKey>,
    traces: Option<TraceSet>,
    top_cache: Option<(Arc<HostDetail>, TopMetric, Vec<TopRow>)>,
}

impl Default for OverviewState {
    fn default() -> Self {
        Self {
            span: Span::Min5,
            top: TopMetric::Cpu,
            dock: Dock::Processes,
            picked: None,
            traces: None,
            top_cache: None,
        }
    }
}

#[derive(PartialEq, Clone)]
struct TraceKey {
    host: String,
    revision: u64,
    paused: bool,
    span: Span,
    buckets: usize,
    mem_total: Option<u64>,
}

#[derive(Default)]
struct Trace {
    /// `[x, y]` in 0..=1 of the plot, chronological; `None` breaks the line.
    pts: Vec<Option<[f32; 2]>>,
    /// Value at y = 1.
    scale: f32,
    peak: Option<f32>,
    peak_bytes: Option<u64>,
}

struct TraceSet {
    key: TraceKey,
    traces: Vec<Trace>,
    span_secs: u64,
    /// Time the samples in the span actually cover.
    coverage_secs: u64,
    has_gpu: bool,
    has_gpu_mem: bool,
}

/// Bucketed min/max points of one metric over the span.
fn build_trace(
    samples: &[&HostSummary],
    metric: Metric,
    mem_total: Option<u64>,
    start: u64,
    span_ms: u64,
    buckets: usize,
    gap_ms: u64,
) -> Trace {
    let mut raw: Vec<Option<[f32; 2]>> = Vec::with_capacity(buckets * 2 + 8);
    let mut peak: Option<f32> = None;
    let mut peak_bytes: Option<u64> = None;
    let mut bucket: Option<usize> = None;
    let mut lo = [0.0f32; 2];
    let mut hi = [0.0f32; 2];
    let mut prev_ts: Option<u64> = None;
    let flush = |raw: &mut Vec<Option<[f32; 2]>>,
                 bucket: &mut Option<usize>,
                 lo: [f32; 2],
                 hi: [f32; 2]| {
        if bucket.take().is_some() {
            let (a, b): ([f32; 2], [f32; 2]) = if lo[0] <= hi[0] { (lo, hi) } else { (hi, lo) };
            raw.push(Some(a));
            if a != b {
                raw.push(Some(b));
            }
        }
    };
    for s in samples {
        let ts = s.timestamp_unix_ms;
        let v = metric.value(s, mem_total);
        let gap = prev_ts.is_some_and(|p| ts.saturating_sub(p) > gap_ms);
        let Some(v) = v else {
            flush(&mut raw, &mut bucket, lo, hi);
            if raw.last().is_some_and(|x| x.is_some()) {
                raw.push(None);
            }
            prev_ts = None;
            continue;
        };
        if gap {
            flush(&mut raw, &mut bucket, lo, hi);
            raw.push(None);
        }
        prev_ts = Some(ts);
        peak = Some(peak.map_or(v, |p: f32| p.max(v)));
        if let Some(b) = metric.bytes(s) {
            peak_bytes = Some(peak_bytes.map_or(b, |p: u64| p.max(b)));
        }
        let x = (ts.saturating_sub(start)) as f32 / span_ms.max(1) as f32;
        let b = ((x * buckets as f32) as usize).min(buckets - 1);
        if bucket != Some(b) {
            flush(&mut raw, &mut bucket, lo, hi);
            bucket = Some(b);
            lo = [x, v];
            hi = [x, v];
        } else {
            if v < lo[1] {
                lo = [x, v];
            }
            if v > hi[1] {
                hi = [x, v];
            }
        }
    }
    flush(&mut raw, &mut bucket, lo, hi);
    let scale = if metric == Metric::Gpu {
        // 100% for each card.
        samples
            .iter()
            .filter_map(|s| s.gpu_load())
            .map(|l| l.full_pct())
            .fold(100.0, f32::max)
    } else if metric.is_pct() {
        100.0
    } else {
        peak.unwrap_or(0.0).max(1.0) * 1.08
    };
    let pts = raw
        .into_iter()
        .map(|p| p.map(|[x, v]| [x.clamp(0.0, 1.0), (v / scale).clamp(0.0, 1.0)]))
        .collect();
    Trace {
        pts,
        scale,
        peak,
        peak_bytes,
    }
}

impl OverviewState {
    fn traces(&mut self, inp: &Input<'_>, buckets: usize) -> &TraceSet {
        let key = TraceKey {
            host: inp.host_id.to_string(),
            revision: inp.revision,
            paused: inp.paused,
            span: self.span,
            buckets,
            mem_total: inp.mem_total,
        };
        if self.traces.as_ref().is_none_or(|t| t.key != key) {
            self.traces = Some(build_set(inp, key));
        }
        self.traces.as_ref().expect("built above")
    }

    fn top_rows(&mut self, d: &Arc<HostDetail>) -> &[TopRow] {
        let metric = self.top;
        let fresh = self
            .top_cache
            .as_ref()
            .is_some_and(|(cd, m, _)| Arc::ptr_eq(cd, d) && *m == metric);
        if !fresh {
            let mut idx: Vec<usize> = (0..d.processes.len())
                .filter(|&i| metric.key(&d.processes[i]) > 0.0)
                .collect();
            let by = |i: &usize| metric.key(&d.processes[*i]);
            if idx.len() > TOP {
                idx.select_nth_unstable_by(TOP - 1, |a, b| by(b).total_cmp(&by(a)));
                idx.truncate(TOP);
            }
            idx.sort_by(|a, b| by(b).total_cmp(&by(a)));
            let rows = idx
                .into_iter()
                .map(|i| TopRow::new(i, &d.processes[i]))
                .collect();
            self.top_cache = Some((d.clone(), metric, rows));
        }
        &self.top_cache.as_ref().expect("set above").2
    }
}

fn build_set(inp: &Input<'_>, key: TraceKey) -> TraceSet {
    let (a, b) = inp.history;
    let newest = b.last().or(a.last()).map_or(0, |s| s.timestamp_unix_ms);
    let oldest = a.first().or(b.first()).map_or(0, |s| s.timestamp_unix_ms);
    let span_ms = match key.span.secs() {
        Some(s) => s * 1000,
        None => newest.saturating_sub(oldest).max(10_000),
    };
    let start = newest.saturating_sub(span_ms);
    let samples: Vec<&HostSummary> = a
        .iter()
        .chain(b.iter())
        .filter(|s| s.timestamp_unix_ms >= start)
        .collect();
    let coverage_secs = samples
        .first()
        .map_or(0, |s| newest.saturating_sub(s.timestamp_unix_ms) / 1000);
    // A GPU without telemetry (e.g. a virtual display adapter) gets no row.
    let has_gpu = a.iter().chain(b.iter()).any(|s| s.gpu_max_pct.is_some())
        || inp
            .detail
            .is_some_and(|d| d.gpus.iter().any(|g| g.util_pct.is_some()));
    let has_gpu_mem = samples.iter().any(|s| gpu_mem(s).is_some())
        || inp
            .detail
            .is_some_and(|d| d.gpus.iter().any(|g| g.vram_total_bytes.is_some()));
    let traces = METRICS
        .iter()
        .map(|m| {
            build_trace(
                &samples,
                *m,
                inp.mem_total,
                start,
                span_ms,
                key.buckets,
                inp.gap_ms,
            )
        })
        .collect();
    TraceSet {
        key,
        traces,
        span_secs: span_ms / 1000,
        coverage_secs,
        has_gpu,
        has_gpu_mem,
    }
}

/// Column widths inside a trace band.
struct RowGeom {
    label: f32,
    current: f32,
    peak: f32,
    gap: f32,
}

impl RowGeom {
    fn for_width(w: f32) -> Self {
        Self {
            label: 52.0,
            current: 96.0,
            peak: if w >= 520.0 { 66.0 } else { 0.0 },
            gap: 8.0,
        }
    }

    fn plot_x(&self, r: Rect) -> std::ops::RangeInclusive<f32> {
        let l = r.left() + self.label + self.current + 2.0 * self.gap;
        let rgt = r.right() - self.peak - if self.peak > 0.0 { self.gap } else { 4.0 };
        l..=rgt.max(l + 40.0)
    }
}

/// Height of the time axis under the traces.
const AXIS_H: f32 = 18.0;
/// Height of a line in the dock.
const DOCK_ROW: f32 = 21.0;
/// Height of the dock's tabs.
const DOCK_TABS: f32 = 26.0;

/// A part of the tab, with its own clip so that nothing spills over the
/// hairlines between the parts.
fn region(ui: &mut Ui, id: &str, rect: Rect) -> Ui {
    let mut child = ui.new_child(egui::UiBuilder::new().id_salt(id).max_rect(rect));
    child.set_clip_rect(rect.intersect(ui.clip_rect()));
    child
}

pub fn show(ui: &mut Ui, st: &mut OverviewState, inp: &Input<'_>) -> Option<OverviewAction> {
    let mut action = None;
    let avail = ui.available_rect_before_wrap();
    if avail.width() < 820.0 || avail.height() < 380.0 {
        egui::ScrollArea::vertical()
            .id_salt("overview-stack")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let h = 6.0 * 46.0 + AXIS_H;
                history(ui, st, inp, h, &mut action);
                ui.add_space(8.0);
                vitals(ui, inp, &mut action);
                ui.add_space(8.0);
                crate::widgets::hairline(ui);
                let size = Vec2::new(ui.available_width(), DOCK_TABS + 19.0 + 8.0 * DOCK_ROW);
                ui.allocate_ui(size, |ui| {
                    ui.set_min_size(size);
                    dock(ui, st, inp, &mut action)
                });
            });
        return action;
    }
    // Traces and vitals side by side over the dock, divided by hairlines.
    let dock_h = (avail.height() * 0.36).clamp(150.0, 340.0).round();
    let split = avail.bottom() - dock_h;
    let vitals_w = (avail.width() * 0.4).clamp(300.0, 560.0).round();
    let divider = avail.right() - vitals_w - 8.0;
    let t = tokens();
    let line = Stroke::new(1.0_f32, t.separator);
    ui.painter().hline(avail.x_range(), split + 0.5, line);
    ui.painter().vline(divider + 0.5, avail.top()..=split, line);
    let traces = Rect::from_min_max(avail.min, Pos2::new(divider - 8.0, split - 4.0));
    history(
        &mut region(ui, "traces", traces),
        st,
        inp,
        traces.height(),
        &mut action,
    );
    let side = Rect::from_min_max(
        Pos2::new(divider + 9.0, avail.top()),
        Pos2::new(avail.right(), split - 2.0),
    );
    egui::ScrollArea::vertical()
        .id_salt("vitals")
        .auto_shrink([false, false])
        .show(&mut region(ui, "vitals", side), |ui| {
            vitals(ui, inp, &mut action)
        });
    let below = Rect::from_min_max(Pos2::new(avail.left(), split + 1.0), avail.max);
    dock(&mut region(ui, "dock", below), st, inp, &mut action);
    ui.allocate_rect(avail, Sense::hover());
    action
}

fn history(
    ui: &mut Ui,
    st: &mut OverviewState,
    inp: &Input<'_>,
    height: f32,
    action: &mut Option<OverviewAction>,
) {
    let t = tokens();
    let w = ui.available_width();
    let geom = RowGeom::for_width(w);
    let Some(latest) = inp.latest else {
        ui.add_space(10.0);
        ui.label(egui::RichText::new("Waiting for the first sample…").color(t.muted));
        return;
    };
    ui.spacing_mut().item_spacing.y = 0.0;

    // Plot width decides the bucket count.
    let probe = Rect::from_min_size(Pos2::ZERO, Vec2::new(w, 10.0));
    let px = geom.plot_x(probe);
    let buckets = (((px.end() - px.start()) / 2.0) as usize).clamp(32, 256);
    let selected_top = st.top;
    let whole = st.span == Span::All;
    let set = st.traces(inp, buckets);
    let rows: Vec<Metric> = METRICS
        .iter()
        .copied()
        .filter(|m| match m {
            Metric::Gpu => set.has_gpu,
            Metric::GpuMem => set.has_gpu_mem,
            Metric::Ram => inp.mem_total.is_some(),
            _ => true,
        })
        .collect();
    let n = rows.len().max(1) as f32;
    let row_h = ((height - AXIS_H) / n).floor().clamp(34.0, 84.0);
    let two_lines = row_h >= 42.0;
    let span_secs = set.span_secs;
    let coverage = (!whole && set.coverage_secs + 2 < span_secs).then_some(set.coverage_secs);
    let mut clicked_metric = None;

    for (k, m) in rows.iter().enumerate() {
        let trace = &set.traces[METRICS.iter().position(|x| x == m).expect("metric")];
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, row_h), Sense::click());
        let p = ui.painter();
        let is_sel = m.top() == Some(selected_top);
        if is_sel {
            p.rect_filled(rect, 0, t.selected);
            p.vline(
                rect.left() + 1.0,
                rect.y_range(),
                Stroke::new(2.0_f32, t.accent),
            );
        } else if resp.hovered() {
            p.rect_filled(rect, 0, t.hover);
        }
        if k > 0 {
            p.hline(
                rect.x_range(),
                rect.top(),
                Stroke::new(1.0_f32, t.separator),
            );
        }
        paint_history_row(p, rect, &geom, *m, trace, inp, latest, two_lines);

        let plot = plot_rect(rect, &geom);
        let resp = if let Some(pos) = resp.hover_pos().filter(|p| plot.contains(*p)) {
            // Value under the pointer, from the cached points.
            let xf = (pos.x - plot.left()) / plot.width();
            let near = trace
                .pts
                .iter()
                .flatten()
                .min_by(|a, b| (a[0] - xf).abs().total_cmp(&(b[0] - xf).abs()));
            if let Some([x, y]) = near {
                let sx = plot.left() + x * plot.width();
                ui.painter().vline(
                    sx,
                    plot.y_range(),
                    Stroke::new(1.0_f32, t.outline.gamma_multiply(0.8)),
                );
                let v = y * trace.scale;
                let ago = ((1.0 - x) * span_secs as f32).round() as u64;
                let val = if m.is_pct() {
                    ufmt::pct(v)
                } else {
                    ufmt::rate(v as u64)
                };
                let when = if ago < 2 {
                    "newest".to_string()
                } else {
                    format!("{} earlier", ufmt::duration(ago))
                };
                resp.on_hover_text_at_pointer(format!("{}  {val}\n{when}", m.label()))
            } else {
                resp
            }
        } else {
            resp.on_hover_text(match m {
                Metric::Net => "Click for interfaces in Hardware",
                _ => "Click to rank the processes below by this",
            })
        };
        if resp.clicked() {
            clicked_metric = Some(*m);
        }
    }

    // Shared time axis under the plots.
    let (axis, _) = ui.allocate_exact_size(Vec2::new(w, AXIS_H), Sense::hover());
    let pr = plot_rect(axis, &geom);
    let p = ui.painter();
    let font = mono_font(10.0);
    let end = if inp.live && !inp.paused {
        "now"
    } else {
        "last sample"
    };
    let y = axis.top() + 9.0;
    let marks = [
        (
            pr.left(),
            Align2::LEFT_CENTER,
            format!("-{}", ufmt::duration(span_secs)),
        ),
        (
            pr.center().x,
            Align2::CENTER_CENTER,
            format!("-{}", ufmt::duration(span_secs / 2)),
        ),
        (pr.right(), Align2::RIGHT_CENTER, end.to_string()),
    ];
    for (x, align, text) in marks {
        p.text(Pos2::new(x, y), align, text, font.clone(), t.muted);
    }
    if let Some(secs) = coverage {
        paint_text(
            p,
            Pos2::new(axis.left() + 8.0, y),
            Align2::LEFT_CENTER,
            &format!("{} collected", ufmt::duration(secs)),
            font.clone(),
            t.muted,
            pr.left() - axis.left() - 12.0,
        );
    }
    if geom.peak > 0.0 {
        p.text(
            Pos2::new(axis.right() - 6.0, y),
            Align2::RIGHT_CENTER,
            "peak",
            font,
            t.muted,
        );
    }

    if let Some(m) = clicked_metric {
        match m.top() {
            Some(top) => {
                st.top = top;
                st.dock = Dock::Processes;
            }
            None => *action = Some(OverviewAction::Hardware),
        }
    }
}

fn plot_rect(row: Rect, g: &RowGeom) -> Rect {
    Rect::from_x_y_ranges(g.plot_x(row), row.y_range().shrink(5.0))
}

#[allow(clippy::too_many_arguments)]
fn paint_history_row(
    p: &egui::Painter,
    rect: Rect,
    g: &RowGeom,
    m: Metric,
    trace: &Trace,
    inp: &Input<'_>,
    s: &HostSummary,
    two_lines: bool,
) {
    let t = tokens();
    let cy = rect.center().y;
    let (l1, l2) = if two_lines {
        (cy - 8.0, cy + 8.0)
    } else {
        (cy, cy)
    };
    let d = inp.detail.map(|d| d.as_ref());
    let busiest_gpu = d.and_then(|d| {
        d.gpus.iter().max_by(|a, b| {
            a.util_pct
                .unwrap_or(0.0)
                .total_cmp(&b.util_pct.unwrap_or(0.0))
        })
    });

    // Label column.
    let lx = rect.left() + 8.0;
    paint_text(
        p,
        Pos2::new(lx, l1),
        Align2::LEFT_CENTER,
        m.label(),
        prop_font(11.5),
        m.color(),
        g.label - 8.0,
    );
    if two_lines {
        let label2 = match m {
            Metric::Cpu => s.cpu_temp_c.map(ufmt::temp).unwrap_or_default(),
            Metric::Ram => {
                if s.swap_used_bytes > 0 {
                    format!("sw {}", ufmt::cap_short(s.swap_used_bytes))
                } else {
                    String::new()
                }
            }
            Metric::Gpu => busiest_gpu
                .and_then(|g| g.temp_c)
                .map(ufmt::temp)
                .unwrap_or_default(),
            Metric::GpuMem => String::new(),
            Metric::Net => "rx / tx".into(),
            Metric::Disk => "r / w".into(),
        };
        paint_text(
            p,
            Pos2::new(lx, l2),
            Align2::LEFT_CENTER,
            &label2,
            mono_font(10.0),
            t.muted,
            g.label - 8.0,
        );
    }

    // Current reading.
    let cx = rect.left() + g.label + g.current;
    let value = m.value(s, inp.mem_total);
    let level = match m {
        Metric::Ram => inp.ram_level,
        Metric::GpuMem => inp.gpu_mem_level,
        _ => None,
    };
    let (v1, v1_color) = match value {
        Some(v) if m.is_pct() => (ufmt::pct(v), level.map_or(t.text, severity_color)),
        Some(v) => (ufmt::rate(v as u64), t.text),
        None if m == Metric::Gpu && d.is_some_and(views::gpus_asleep) => ("zzz".into(), t.muted),
        None => (ufmt::MISSING.into(), t.faint),
    };
    paint_text(
        p,
        Pos2::new(cx, l1),
        Align2::RIGHT_CENTER,
        &v1,
        mono_font(if two_lines { 15.0 } else { 13.0 }),
        v1_color,
        g.current,
    );
    if two_lines {
        let v2 = match m {
            Metric::Cpu => match (s.load_avg_1m, inp.info) {
                (Some(l), _) => format!("load {l:.2}"),
                (None, Some(i)) => format!("{} logical", i.logical_cores),
                _ => String::new(),
            },
            Metric::Ram => inp
                .mem_total
                .map(|tot| ufmt::cap_pair_short(s.mem_used_bytes, tot))
                .unwrap_or_default(),
            Metric::Gpu => {
                // Added up like the load above it.
                let un: f32 = d.map_or(0.0, |d| {
                    d.gpus.iter().filter_map(|g| g.unattributed_util_pct).sum()
                });
                match s.gpu_load() {
                    _ if un >= 1.0 => format!("unattr. {}", ufmt::pct(un)),
                    Some(l) if l.cards > 1 => format!("{} cards", l.cards),
                    _ => busiest_gpu.map(|g| short_gpu(&g.name)).unwrap_or_default(),
                }
            }
            Metric::GpuMem => gpu_mem(s)
                .map(|(u, tot)| ufmt::cap_pair_short(u, tot))
                .unwrap_or_default(),
            Metric::Net => format!(
                "{} / {}",
                ufmt::rate_short(s.net_rx_bps),
                ufmt::rate_short(s.net_tx_bps)
            ),
            Metric::Disk => format!(
                "{} / {}",
                ufmt::rate_short(s.disk_read_bps),
                ufmt::rate_short(s.disk_write_bps)
            ),
        };
        paint_text(
            p,
            Pos2::new(cx, l2),
            Align2::RIGHT_CENTER,
            &v2,
            mono_font(10.5),
            t.muted,
            g.current,
        );
    }

    // Plot.
    let plot = plot_rect(rect, g);
    p.rect_filled(plot, 0, t.inset);
    p.hline(
        plot.x_range(),
        plot.center().y,
        Stroke::new(1.0_f32, t.separator.gamma_multiply(0.6)),
    );
    if m.is_pct()
        && let Some(warn) = match m {
            Metric::Ram => Some(attention::RAM_WARN),
            Metric::GpuMem => Some(attention::GPU_MEM_WARN),
            _ => None,
        }
    {
        let y = plot.bottom() - plot.height() * warn / 100.0;
        p.hline(
            plot.x_range(),
            y,
            Stroke::new(1.0_f32, t.warn.gamma_multiply(0.25)),
        );
    }
    let pts: Vec<Option<Pos2>> = trace
        .pts
        .iter()
        .map(|o| {
            o.map(|[x, y]| {
                Pos2::new(
                    plot.left() + x * plot.width(),
                    plot.bottom() - y * (plot.height() - 2.0) - 1.0,
                )
            })
        })
        .collect();
    let color = m.color();
    paint_trace(p, &pts, color);
    if let Some(Some(last)) = pts.last() {
        p.circle_filled(*last, 2.0, color);
    }

    // Peak.
    if g.peak > 0.0 {
        let px = rect.right() - 6.0;
        let (pk, pk2) = match trace.peak {
            Some(v) if m.is_pct() => (
                ufmt::pct(v),
                trace.peak_bytes.map(ufmt::cap_short).unwrap_or_default(),
            ),
            Some(v) => (ufmt::rate(v as u64), String::new()),
            None => (ufmt::MISSING.into(), String::new()),
        };
        paint_text(
            p,
            Pos2::new(px, l1),
            Align2::RIGHT_CENTER,
            &pk,
            mono_font(12.0),
            t.text2,
            g.peak,
        );
        if two_lines {
            paint_text(
                p,
                Pos2::new(px, l2),
                Align2::RIGHT_CENTER,
                &pk2,
                mono_font(10.0),
                t.faint,
                g.peak,
            );
        }
    }
}

/// "NVIDIA GeForce RTX 4070 Laptop GPU" -> "RTX 4070 Laptop".
pub fn short_gpu(name: &str) -> String {
    let mut s = name.to_string();
    for junk in [
        "NVIDIA ",
        "GeForce ",
        "AMD ",
        "Radeon(TM) ",
        "Intel(R) ",
        "(R)",
        "(TM)",
        " Graphics",
        " GPU",
    ] {
        s = s.replace(junk, "");
    }
    let s = s.trim();
    if s.is_empty() {
        name.to_string()
    } else {
        s.to_string()
    }
}

/// The hardware's vital signs beside the traces: processor, graphics
/// cards, the fullest mounts, and what the agent allows. Every reading has
/// its place whether or not the host reports it.
fn vitals(ui: &mut Ui, inp: &Input<'_>, action: &mut Option<OverviewAction>) {
    let t = tokens();
    ui.spacing_mut().item_spacing.y = 0.0;
    let d = inp.detail.map(|d| d.as_ref());
    let cpu = views::CpuVitals::of(inp.latest, d);
    block_title(
        ui,
        "CPU",
        inp.info.map_or("", |i| i.cpu_model.as_str()),
        false,
    );
    stats(
        ui,
        &[
            ("TEMP", cpu.temp_text(), cpu.temp_color()),
            (
                "POWER",
                ufmt::opt(cpu.watts, |w| format!("{w:.1} W")),
                t.text,
            ),
            (
                "CLOCK",
                ufmt::opt(cpu.mhz, |m| format!("{:.2} GHz", m / 1000.0)),
                t.text,
            ),
            (
                "VCORE",
                ufmt::opt(cpu.volts, |v| format!("{v:.3} V")),
                t.text,
            ),
        ],
    );
    views::core_bars(ui, d.map_or(&[], |d| &d.cpu_per_core_pct), 24.0);
    ui.add_space(6.0);

    if let Some(d) = d.filter(|d| !d.gpus.is_empty()) {
        let asleep = views::gpus_asleep(d);
        let load = |g: &flanager_proto::GpuStats| match g.util_pct {
            Some(v) => ufmt::pct(v),
            None if asleep => "zzz".into(),
            None => ufmt::MISSING.into(),
        };
        let vram = |g: &flanager_proto::GpuStats| {
            g.vram_used_bytes.zip(g.vram_total_bytes.filter(|t| *t > 0))
        };
        let hot = |g: &flanager_proto::GpuStats| {
            g.temp_c
                .map_or(t.text, |c| views::capacity_color(c, 80.0, 90.0, t.text))
        };
        if let [g] = d.gpus.as_slice() {
            block_title(ui, "GPU", &short_gpu(&g.name), false);
            stats(
                ui,
                &[
                    ("LOAD", load(g), t.text),
                    ("TEMP", ufmt::opt(g.temp_c, ufmt::temp), hot(g)),
                    (
                        "POWER",
                        ufmt::opt(g.power_watts, |w| format!("{w:.0} W")),
                        t.text,
                    ),
                    (
                        "VRAM",
                        ufmt::opt(vram(g), |(u, tot)| ufmt::cap_pair_short(u, tot)),
                        t.text,
                    ),
                ],
            );
            let (bar, _) =
                ui.allocate_exact_size(Vec2::new(ui.available_width(), 5.0), Sense::hover());
            let frac = vram(g).map_or(0.0, |(u, tot)| u as f32 / tot as f32);
            paint_meter(
                ui.painter(),
                bar.shrink2(Vec2::new(0.0, 1.0)),
                frac,
                views::capacity_color(frac * 100.0, attention::GPU_MEM_WARN, 101.0, t.gpu_mem),
            );
        } else {
            block_title(ui, "GPU", &format!("{} cards", d.gpus.len()), false);
            let cols = [
                mcol("CARD", 0.0, false),
                mcol("LOAD", 46.0, true),
                mcol("TEMP", 48.0, true),
                mcol("W", 40.0, true),
                mcol("VRAM", 84.0, true),
            ];
            matrix(ui, &cols, d.gpus.len().min(8), 1, LINE, |p, i, k, cell| {
                let g = &d.gpus[i];
                let (text, color) = match k {
                    0 => (short_gpu(&g.name), t.text),
                    1 => (load(g), t.text),
                    2 => (ufmt::opt(g.temp_c, ufmt::temp), hot(g)),
                    3 => (ufmt::opt(g.power_watts, |w| format!("{w:.0}")), t.text2),
                    _ => (
                        ufmt::opt(vram(g), |(u, tot)| ufmt::cap_pair_short(u, tot)),
                        t.text2,
                    ),
                };
                cell_text(p, cell, cols[k].right, &text, color);
            });
        }
        ui.add_space(6.0);
    }

    if block_title(ui, "Storage", "open Hardware", true).clicked() {
        *action = Some(OverviewAction::Hardware);
    }
    match d {
        None => {
            ui.label(egui::RichText::new("Appears once detail arrives.").color(t.muted));
        }
        Some(d) => {
            let mounts = views::mounts_by_fill(d, true);
            if mounts.is_empty() {
                ui.label(egui::RichText::new("No mounts reported.").color(t.muted));
            }
            for (pct, m) in mounts.into_iter().take(4) {
                views::mount_row(ui, pct, m);
            }
        }
    }
    ui.add_space(6.0);

    block_title(ui, "Endpoint", "", false);
    let version = match inp.info {
        Some(_) if inp.is_local => "in-process".to_string(),
        Some(i) => i.agent_version.chars().take(24).collect(),
        None => ufmt::MISSING.into(),
    };
    stats(
        ui,
        &[
            (
                "LINK",
                if inp.is_local { "local" } else { "mTLS 1.3" }.into(),
                t.text,
            ),
            if inp.allow_actions {
                ("ACTIONS", "enabled".into(), t.warn)
            } else {
                ("ACTIONS", "read-only".into(), t.text)
            },
            ("AGENT", version, t.text),
        ],
    );
}

/// The live dock under the traces: the busiest processes, the containers,
/// or what needs attention.
fn dock(ui: &mut Ui, st: &mut OverviewState, inp: &Input<'_>, action: &mut Option<OverviewAction>) {
    let t = tokens();
    ui.spacing_mut().item_spacing.y = 0.0;
    let d = inp.detail;
    let picked = st.picked.and_then(|key| {
        d?.processes
            .iter()
            .find(|p| (p.pid, p.start_time_unix) == key)
    });
    ui.horizontal(|ui| {
        ui.set_height(DOCK_TABS);
        let count = |n: Option<usize>| n.map(|n| n.to_string());
        let labels = [
            ("Top processes", count(d.map(|d| d.processes.len()))),
            ("Containers", count(d.map(|d| d.containers.len()))),
            ("Alerts", count(Some(inp.alerts.len()))),
        ];
        let at = DOCKS.iter().position(|x| *x == st.dock).unwrap_or(0);
        if let Some(i) = tab_strip(ui, &labels, at, DOCK_TABS) {
            st.dock = DOCKS[i];
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if st.dock != Dock::Processes {
                return;
            }
            let Some(d) = d else {
                return;
            };
            ui.add_space(2.0);
            match picked {
                Some(p) => {
                    if let Some(a) = processes::action_buttons(ui, p, inp.host, "Inspect") {
                        *action = Some(OverviewAction::Proc(a));
                    }
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!("{} · {}", p.name, p.pid))
                                .font(mono_font(11.0))
                                .color(t.muted),
                        )
                        .truncate(),
                    );
                }
                None => {
                    let all = format!("All {} processes", d.processes.len());
                    if link_button(ui, &all).clicked() {
                        *action = Some(OverviewAction::AllProcesses {
                            sort: st.top.sort_col(),
                        });
                    }
                    if ui.available_width() > 260.0 {
                        ui.label(
                            egui::RichText::new("Select a process to inspect or end it")
                                .size(11.5)
                                .color(t.faint),
                        );
                    }
                }
            }
        });
    });
    crate::widgets::hairline(ui);
    match (st.dock, d) {
        (Dock::Alerts, _) => dock_alerts(ui, inp, action),
        (_, None) => {
            ui.add_space(8.0);
            ui.label(egui::RichText::new("Appears once detail arrives.").color(t.muted));
        }
        (Dock::Processes, Some(d)) => dock_processes(ui, st, inp, d, action),
        (Dock::Containers, Some(d)) => dock_containers(ui, d, action),
    }
}

/// A row of the dock: one area that senses clicks, with its background.
fn dock_row(ui: &mut Ui, n: usize, selected: bool) -> (Rect, egui::Response) {
    let t = tokens();
    let (rect, resp) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), DOCK_ROW), Sense::click());
    let p = ui.painter();
    if selected {
        p.rect_filled(rect, 0, t.selected);
        p.vline(
            rect.left() + 1.0,
            rect.y_range(),
            Stroke::new(2.0_f32, t.accent),
        );
    } else if resp.hovered() {
        p.rect_filled(rect, 0, t.hover);
    } else if n % 2 == 1 {
        p.rect_filled(rect, 0, t.stripe);
    }
    (rect, resp)
}

/// Lines that fit under the cursor, at least one.
fn dock_lines(ui: &Ui) -> usize {
    ((ui.available_height() / DOCK_ROW).floor() as usize).max(1)
}

/// Columns of the process list: title, width (none: what is left), right
/// aligned, and what clicking the title ranks by.
const PROC_COLS: [(&str, f32, bool, Option<TopMetric>); 8] = [
    ("PID", 58.0, true, None),
    ("PROCESS", 0.0, false, None),
    ("CONTEXT", 132.0, false, None),
    ("CPU", 62.0, true, Some(TopMetric::Cpu)),
    ("RAM", 66.0, true, Some(TopMetric::Ram)),
    ("GPU", 56.0, true, Some(TopMetric::Gpu)),
    ("VRAM", 66.0, true, Some(TopMetric::GpuMem)),
    ("DISK I/O", 108.0, true, Some(TopMetric::Io)),
];

fn dock_processes(
    ui: &mut Ui,
    st: &mut OverviewState,
    inp: &Input<'_>,
    d: &Arc<HostDetail>,
    action: &mut Option<OverviewAction>,
) {
    let t = tokens();
    let has_gpu = inp.host.has_gpu || st.traces.as_ref().is_some_and(|s| s.has_gpu);
    if !has_gpu && matches!(st.top, TopMetric::Gpu | TopMetric::GpuMem) {
        st.top = TopMetric::Cpu;
    }
    let w = ui.available_width();
    let left = ui.cursor().left();
    // Columns that fit, as (index, left edge, right edge).
    let on = |i: usize| match i {
        0 => w >= 540.0,
        2 => w >= 660.0,
        5 | 6 => has_gpu,
        _ => true,
    };
    let fixed: f32 = (0..8).filter(|i| on(*i)).map(|i| PROC_COLS[i].1).sum();
    let mut x = left;
    let cols: Vec<(usize, f32, f32)> = (0..8)
        .filter(|i| on(*i))
        .map(|i| {
            let cw = match PROC_COLS[i].1 {
                0.0 => (w - fixed).max(60.0),
                cw => cw,
            };
            x += cw;
            (i, x - cw, x)
        })
        .collect();

    let (head, _) = ui.allocate_exact_size(Vec2::new(w, 19.0), Sense::hover());
    for &(i, l, r) in &cols {
        let (title, _, right, rank) = PROC_COLS[i];
        let cell = Rect::from_x_y_ranges(l..=r, head.y_range());
        let active = rank == Some(st.top);
        let mut color = if active { t.text } else { t.muted };
        if let Some(rank) = rank {
            let resp = ui
                .interact(cell, ui.id().with(("dock-col", i)), Sense::click())
                .on_hover_text("Rank by this");
            if resp.hovered() {
                color = t.text;
            }
            if resp.clicked() {
                st.top = rank;
            }
        }
        let p = ui.painter();
        let (pos, align) = if right {
            (Pos2::new(r - 6.0, cell.center().y), Align2::RIGHT_CENTER)
        } else {
            (Pos2::new(l + 6.0, cell.center().y), Align2::LEFT_CENTER)
        };
        let tr = paint_text(p, pos, align, title, prop_font(10.5), color, r - l - 8.0);
        if active {
            crate::widgets::paint_sort_arrow(
                p,
                Pos2::new(tr.left() - 7.0, cell.center().y),
                true,
                t.text2,
            );
        }
    }
    ui.painter().hline(
        head.x_range(),
        head.bottom() - 0.5,
        Stroke::new(1.0_f32, t.separator),
    );

    let metric = st.top;
    let lines = dock_lines(ui);
    let picked = st.picked;
    let mut pick = None;
    let rows = st.top_rows(d);
    if rows.is_empty() {
        ui.add_space(8.0);
        let msg = match metric {
            TopMetric::Gpu | TopMetric::GpuMem => "No process reports GPU use.",
            TopMetric::Io => "No process reports disk I/O.",
            _ => "No activity.",
        };
        ui.label(egui::RichText::new(msg).color(t.muted));
    }
    let mono = mono_font(11.5);
    for (n, row) in rows.iter().take(lines).enumerate() {
        let pr = &d.processes[row.idx];
        let key = (pr.pid, pr.start_time_unix);
        let (rect, resp) = dock_row(ui, n, picked == Some(key));
        if !ui.is_rect_visible(rect) {
            continue;
        }
        let p = ui.painter();
        let cy = rect.center().y;
        for &(i, l, r) in &cols {
            let number = |k: usize| {
                let color = if row.zero[k] {
                    t.faint
                } else if PROC_COLS[i].3 == Some(metric) {
                    t.text
                } else {
                    t.text2
                };
                paint_text(
                    p,
                    Pos2::new(r - 6.0, cy),
                    Align2::RIGHT_CENTER,
                    &row.text[k],
                    mono.clone(),
                    color,
                    r - l - 8.0,
                );
            };
            match i {
                0 => {
                    paint_text(
                        p,
                        Pos2::new(r - 6.0, cy),
                        Align2::RIGHT_CENTER,
                        &row.pid,
                        mono.clone(),
                        t.muted,
                        r - l - 8.0,
                    );
                }
                1 => {
                    paint_text(
                        p,
                        Pos2::new(l + 6.0, cy),
                        Align2::LEFT_CENTER,
                        &pr.name,
                        prop_font(12.5),
                        t.text,
                        r - l - 10.0,
                    );
                }
                2 => match context_pill(&pr.context) {
                    Some((text, color)) => {
                        let clip = Rect::from_x_y_ranges(l + 4.0..=r - 4.0, rect.y_range());
                        paint_pill(
                            &p.with_clip_rect(clip.intersect(p.clip_rect())),
                            Pos2::new(l + 6.0, cy),
                            &text,
                            color,
                        );
                    }
                    None => {
                        p.text(
                            Pos2::new(l + 6.0, cy),
                            Align2::LEFT_CENTER,
                            "host",
                            prop_font(11.5),
                            t.faint,
                        );
                    }
                },
                _ => number(i - 3),
            }
        }
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Other, true, &pr.name));
        if resp.double_clicked() {
            *action = Some(OverviewAction::OpenProcess {
                pid: pr.pid,
                start_time_unix: pr.start_time_unix,
                sort: metric.sort_col(),
            });
        } else if resp.clicked() {
            pick = Some((picked != Some(key)).then_some(key));
        }
        resp.on_hover_text_at_pointer(if pr.cmdline.is_empty() {
            "Double-click to open in Processes"
        } else {
            &pr.cmdline
        });
    }
    let shown = rows.len().min(lines);
    if let Some(pick) = pick {
        st.picked = pick;
    }
    // Device load no host process owns.
    if matches!(metric, TopMetric::Gpu | TopMetric::GpuMem) && shown < lines {
        let util = d
            .gpus
            .iter()
            .filter_map(|g| g.unattributed_util_pct)
            .reduce(|a, b| a + b);
        let vram: Option<u64> = d
            .gpus
            .iter()
            .filter_map(|g| g.unattributed_vram_bytes)
            .reduce(|a, b| a + b);
        if util.is_some_and(|u| u >= 0.5) || vram.is_some_and(|v| v > 0) {
            let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, DOCK_ROW), Sense::hover());
            let p = ui.painter();
            let cy = rect.center().y;
            for &(i, l, r) in &cols {
                let (text, right) = match i {
                    1 => ("Unattributed".to_string(), false),
                    5 => (ufmt::opt(util, ufmt::pct), true),
                    6 => (ufmt::opt(vram, ufmt::cap_short), true),
                    _ => continue,
                };
                let (pos, align) = if right {
                    (Pos2::new(r - 6.0, cy), Align2::RIGHT_CENTER)
                } else {
                    (Pos2::new(l + 6.0, cy), Align2::LEFT_CENTER)
                };
                paint_text(p, pos, align, &text, mono.clone(), t.text2, r - l - 8.0);
            }
            resp.on_hover_text(
                "GPU load no verified host process owns, for example a CUDA job inside WSL2 \
                 or a VM. Reported by the driver, not inferred.",
            );
        }
    }
}

fn dock_containers(ui: &mut Ui, d: &Arc<HostDetail>, action: &mut Option<OverviewAction>) {
    let t = tokens();
    if d.containers.is_empty() {
        ui.add_space(8.0);
        ui.label(
            egui::RichText::new(match d.summary.container_running {
                Some(_) => "No containers on this host.",
                None => "Docker was not found on this host, or the agent cannot reach its socket.",
            })
            .color(t.muted),
        );
        return;
    }
    let w = ui.available_width();
    let image_w = (w * 0.3).round();
    let x = [
        ui.cursor().left() + 6.0,
        ui.cursor().left() + w - image_w - 150.0 - 62.0 - 84.0,
        ui.cursor().left() + w - image_w - 150.0,
        ui.cursor().left() + w - image_w - 12.0,
        ui.cursor().left() + w - image_w,
    ];
    let (head, _) = ui.allocate_exact_size(Vec2::new(w, 19.0), Sense::hover());
    let p = ui.painter();
    for (i, (title, right)) in [
        ("CONTAINER", false),
        ("STATE", false),
        ("CPU", true),
        ("MEMORY", true),
        ("IMAGE", false),
    ]
    .into_iter()
    .enumerate()
    {
        let align = if right {
            Align2::RIGHT_CENTER
        } else {
            Align2::LEFT_CENTER
        };
        p.text(
            Pos2::new(x[i], head.center().y),
            align,
            title,
            prop_font(10.5),
            t.muted,
        );
    }
    p.hline(
        head.x_range(),
        head.bottom() - 0.5,
        Stroke::new(1.0_f32, t.separator),
    );
    // The busiest first.
    let mut order: Vec<usize> = (0..d.containers.len()).collect();
    order.sort_by(|a, b| {
        d.containers[*b]
            .cpu_pct
            .total_cmp(&d.containers[*a].cpu_pct)
    });
    let mono = mono_font(11.5);
    for (n, i) in order.into_iter().take(dock_lines(ui)).enumerate() {
        let c = &d.containers[i];
        let (rect, resp) = dock_row(ui, n, false);
        let p = ui.painter();
        let cy = rect.center().y;
        let memory = if c.mem_limit_bytes > 0 {
            ufmt::cap_pair(c.mem_used_bytes, c.mem_limit_bytes)
        } else {
            ufmt::cap(c.mem_used_bytes)
        };
        let running = c.state == "running";
        let cells = [
            (c.name.as_str(), prop_font(12.5), t.text, x[1] - x[0] - 8.0),
            (
                c.state.as_str(),
                prop_font(11.5),
                if running { t.ok } else { t.muted },
                78.0,
            ),
            (&ufmt::pct(c.cpu_pct), mono.clone(), t.text2, 56.0),
            (&memory, mono.clone(), t.text2, 140.0),
            (c.image.as_str(), prop_font(11.5), t.muted, image_w - 6.0),
        ];
        for (k, (text, font, color, width)) in cells.into_iter().enumerate() {
            let align = if k == 2 || k == 3 {
                Align2::RIGHT_CENTER
            } else {
                Align2::LEFT_CENTER
            };
            paint_text(p, Pos2::new(x[k], cy), align, text, font, color, width);
        }
        if resp
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("Show this container's processes")
            .clicked()
        {
            *action = Some(OverviewAction::Proc(ProcAction::FilterContainer {
                id: c.id_short.clone(),
                name: c.name.clone(),
            }));
        }
    }
}

fn dock_alerts(ui: &mut Ui, inp: &Input<'_>, action: &mut Option<OverviewAction>) {
    let t = tokens();
    let lines = dock_lines(ui);
    if inp.alerts.is_empty() {
        let (rect, _) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), DOCK_ROW), Sense::hover());
        let text = if inp.paused {
            "Paused: resume to see what needs attention."
        } else if inp.live {
            "Nothing needs attention."
        } else {
            "The host's readings are not current."
        };
        ui.painter().text(
            rect.left_center() + Vec2::new(6.0, 0.0),
            Align2::LEFT_CENTER,
            text,
            prop_font(12.5),
            t.muted,
        );
    }
    for (n, f) in inp.alerts.iter().take(lines).enumerate() {
        let (rect, resp) = dock_row(ui, n, false);
        let p = ui.painter();
        let color = severity_color(f.severity);
        p.vline(
            rect.left() + 1.0,
            rect.y_range().shrink(3.0),
            Stroke::new(2.0_f32, color),
        );
        paint_text(
            p,
            Pos2::new(rect.left() + 10.0, rect.center().y),
            Align2::LEFT_CENTER,
            &f.text,
            prop_font(12.5),
            color,
            rect.width() - 16.0,
        );
        if f.target != Target::Connection
            && resp
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
        {
            *action = Some(OverviewAction::Follow(f.target));
        }
    }
    // What the agent cannot see explains readings that are missing above.
    let used = inp.alerts.len().max(1);
    if let Some(d) = inp.detail {
        for note in d.notes.iter().take(lines.saturating_sub(used)) {
            let (rect, resp) =
                ui.allocate_exact_size(Vec2::new(ui.available_width(), DOCK_ROW), Sense::hover());
            paint_text(
                ui.painter(),
                Pos2::new(rect.left() + 10.0, rect.center().y),
                Align2::LEFT_CENTER,
                note,
                prop_font(12.0),
                t.muted,
                rect.width() - 16.0,
            );
            resp.on_hover_text(note);
        }
    }
}

pub fn context_pill(c: &ProcessContext) -> Option<(String, Color32)> {
    let t = tokens();
    match c {
        ProcessContext::Host => None,
        ProcessContext::Docker { .. } => Some((c.badge(), t.docker)),
        ProcessContext::Wsl { .. } => Some((c.badge(), t.wsl)),
        ProcessContext::Vm { .. } => Some((c.badge(), t.vm)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(ts: u64, cpu: f32) -> HostSummary {
        HostSummary {
            timestamp_unix_ms: ts,
            cpu_total_pct: cpu,
            ..Default::default()
        }
    }

    #[test]
    fn traces_bucket_and_break_on_gaps() {
        let mut v: Vec<HostSummary> = (0..600).map(|i| s(i * 1000, (i % 10) as f32)).collect();
        // A 20 s hole.
        v.retain(|x| !(300_000..320_000).contains(&x.timestamp_unix_ms));
        v[100].cpu_total_pct = 99.0;
        let refs: Vec<&HostSummary> = v.iter().collect();
        let tr = build_trace(&refs, Metric::Cpu, None, 0, 600_000, 64, 3000);
        let pts: Vec<[f32; 2]> = tr.pts.iter().flatten().copied().collect();
        assert!(pts.len() <= 64 * 2 + 2, "{}", pts.len());
        assert_eq!(tr.pts.iter().filter(|p| p.is_none()).count(), 1, "one gap");
        assert!(pts.windows(2).all(|w| w[0][0] <= w[1][0]), "chronological");
        assert_eq!(tr.peak, Some(99.0));
        assert!(pts.iter().any(|p| (p[1] - 0.99).abs() < 1e-4), "spike kept");
    }

    #[test]
    fn gpu_trace_leaves_room_for_every_card() {
        let sample = |ts, cards: &[f32]| {
            let mut s = s(ts, 0.0);
            s.set_gpu_load(cards.iter().copied().map(Some));
            s
        };
        let v = [sample(0, &[50.0, 100.0]), sample(1000, &[100.0, 100.0])];
        let refs: Vec<&HostSummary> = v.iter().collect();
        let tr = build_trace(&refs, Metric::Gpu, None, 0, 2000, 64, 3000);
        assert_eq!((tr.scale, tr.peak), (200.0, Some(200.0)));
        let y: Vec<f32> = tr.pts.iter().flatten().map(|p| p[1]).collect();
        assert_eq!(y, [0.75, 1.0]);
        let one = [sample(0, &[50.0])];
        let tr = build_trace(&[&one[0]], Metric::Gpu, None, 0, 2000, 64, 3000);
        assert_eq!(tr.scale, 100.0);
    }

    #[test]
    fn short_gpu_names() {
        assert_eq!(
            short_gpu("NVIDIA GeForce RTX 4070 Laptop GPU"),
            "RTX 4070 Laptop"
        );
        assert_eq!(short_gpu("Intel(R) Iris(R) Xe Graphics"), "Iris Xe");
    }
}
