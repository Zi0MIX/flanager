//! The Overview tab: aligned history rows on one shared time axis, and a
//! workload column with the top processes, the fullest mounts and the
//! per-core strip.
//!
//! Traces are built once per new sample (keyed by the host's history
//! revision, the span and the plot width) as at most two points per time
//! bucket, so hover frames only map cached points to the screen.

use std::sync::Arc;

use eframe::egui::{self, Align2, Color32, Pos2, Rect, Sense, Stroke, Ui, Vec2};

use flanager_proto::{HostDetail, HostStaticInfo, HostSummary, ProcessContext, ProcessRow};

use crate::attention::{self, Severity};
use crate::processes::ProcCol;
use crate::theme::tokens;
use crate::ufmt;
use crate::views;
use crate::widgets::{
    link_button, mono_font, paint_pill, paint_text, paint_trace, prop_font, segmented,
    severity_color,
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
            Metric::GpuMem => "GPU mem",
            Metric::Net => "Network",
            Metric::Disk => "Disk",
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
}

pub struct OverviewState {
    pub span: Span,
    pub top: TopMetric,
    traces: Option<TraceSet>,
    top_cache: Option<(Arc<HostDetail>, TopMetric, Vec<usize>)>,
}

impl Default for OverviewState {
    fn default() -> Self {
        Self {
            span: Span::Min5,
            top: TopMetric::Cpu,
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

    fn top_rows(&mut self, d: &Arc<HostDetail>) -> &[usize] {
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
            if idx.len() > 5 {
                idx.select_nth_unstable_by(4, |a, b| by(b).total_cmp(&by(a)));
                idx.truncate(5);
            }
            idx.sort_by(|a, b| by(b).total_cmp(&by(a)));
            self.top_cache = Some((d.clone(), metric, idx));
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

/// Column widths inside a history row.
struct RowGeom {
    label: f32,
    current: f32,
    peak: f32,
    gap: f32,
}

impl RowGeom {
    fn for_width(w: f32) -> Self {
        Self {
            label: 76.0,
            current: 104.0,
            peak: if w >= 560.0 { 80.0 } else { 0.0 },
            gap: 8.0,
        }
    }

    fn plot_x(&self, r: Rect) -> std::ops::RangeInclusive<f32> {
        let l = r.left() + self.label + self.current + 2.0 * self.gap;
        let rgt = r.right() - self.peak - if self.peak > 0.0 { self.gap } else { 4.0 };
        l..=rgt.max(l + 40.0)
    }
}

pub fn show(ui: &mut Ui, st: &mut OverviewState, inp: &Input<'_>) -> Option<OverviewAction> {
    let mut action = None;
    let avail = ui.available_size();
    if avail.x < 820.0 {
        egui::ScrollArea::vertical()
            .id_salt("overview-stack")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let h = 6.0 * 56.0 + 48.0;
                history(ui, st, inp, h, &mut action);
                ui.add_space(16.0);
                top_processes(ui, st, inp, &mut action);
                ui.add_space(12.0);
                storage(ui, inp, &mut action);
                ui.add_space(12.0);
                cores(ui, inp, 4);
            });
        return action;
    }
    let three = avail.x >= 1700.0;
    let right_w = if avail.x >= 1250.0 { 424.0 } else { 384.0 };
    let cols = if three { 2.0 } else { 1.0 };
    let hist_w = (avail.x - cols * (right_w + 16.0)).min(1120.0);
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.allocate_ui_with_layout(
            Vec2::new(hist_w, avail.y),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_width(hist_w);
                ui.spacing_mut().item_spacing.x = 8.0;
                history(ui, st, inp, avail.y, &mut action);
            },
        );
        ui.add_space(16.0);
        ui.allocate_ui_with_layout(
            Vec2::new(right_w, avail.y),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_width(right_w);
                ui.spacing_mut().item_spacing.x = 8.0;
                top_processes(ui, st, inp, &mut action);
                if !three {
                    ui.add_space(14.0);
                    storage(ui, inp, &mut action);
                    if ui.available_height() >= 90.0 {
                        ui.add_space(14.0);
                        let rows = ((ui.available_height() - 30.0) / 25.0).floor() as usize;
                        cores(ui, inp, rows.clamp(1, 4));
                    }
                }
            },
        );
        if three {
            ui.add_space(16.0);
            ui.allocate_ui_with_layout(
                Vec2::new(right_w, avail.y),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(right_w);
                    ui.spacing_mut().item_spacing.x = 8.0;
                    storage(ui, inp, &mut action);
                    ui.add_space(14.0);
                    cores(ui, inp, 8);
                },
            );
        }
    });
    action
}

fn block_header(ui: &mut Ui, title: &str, add_right: impl FnOnce(&mut Ui)) {
    let t = tokens();
    ui.horizontal(|ui| {
        ui.set_height(24.0);
        ui.label(egui::RichText::new(title).size(13.5).color(t.text));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), add_right);
    });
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
        block_header(ui, "History", |_| {});
        ui.add_space(12.0);
        ui.label(egui::RichText::new("Waiting for the first sample…").color(t.muted));
        return;
    };

    // Header: title, coverage, span selector, peak heading.
    let span_idx = match st.span {
        Span::Min1 => 0,
        Span::Min5 => 1,
        Span::All => 2,
    };
    let mut new_span = None;
    let coverage_note = st.traces.as_ref().and_then(|ts| {
        (st.span != Span::All && ts.coverage_secs + 2 < ts.span_secs)
            .then(|| format!("{} collected", ufmt::duration(ts.coverage_secs)))
    });
    ui.horizontal(|ui| {
        ui.set_height(28.0);
        ui.label(egui::RichText::new("History").size(13.5).color(t.text));
        if let Some(c) = &coverage_note {
            ui.label(egui::RichText::new(c).size(11.5).color(t.muted));
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if geom.peak > 0.0 {
                ui.add_sized(
                    [geom.peak - 6.0, 20.0],
                    egui::Label::new(egui::RichText::new("Peak").size(11.0).color(t.muted)),
                );
            }
            if let Some(i) = segmented(ui, &["1m", "5m", "All"], span_idx) {
                new_span = Some([Span::Min1, Span::Min5, Span::All][i]);
            }
        });
    });
    if let Some(s) = new_span {
        st.span = s;
    }

    // Plot width decides the bucket count.
    let probe = Rect::from_min_size(Pos2::ZERO, Vec2::new(w, 10.0));
    let px = geom.plot_x(probe);
    let buckets = (((px.end() - px.start()) / 2.0) as usize).clamp(32, 256);
    let selected_top = st.top;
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
    let row_h = ((height - 28.0 - 22.0) / n).clamp(44.0, 80.0);
    let span_secs = set.span_secs;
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
        paint_history_row(p, rect, &geom, *m, trace, inp, latest);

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
                    Stroke::new(1.0_f32, t.outline.gamma_multiply(0.6)),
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
                _ => "Click to rank processes by this",
            })
        };
        if resp.clicked() {
            clicked_metric = Some(*m);
        }
    }

    // Shared time axis under the plots.
    let (axis, _) = ui.allocate_exact_size(Vec2::new(w, 20.0), Sense::hover());
    let pr = plot_rect(axis, &geom);
    let p = ui.painter();
    let font = mono_font(10.5);
    let left = format!("-{}", ufmt::duration(span_secs));
    let mid = format!("-{}", ufmt::duration(span_secs / 2));
    let end = if inp.live && !inp.paused {
        "now"
    } else {
        "last sample"
    };
    let y = axis.top() + 9.0;
    p.text(
        Pos2::new(pr.left(), y),
        Align2::LEFT_CENTER,
        left,
        font.clone(),
        t.muted,
    );
    p.text(
        Pos2::new(pr.center().x, y),
        Align2::CENTER_CENTER,
        mid,
        font.clone(),
        t.muted,
    );
    p.text(
        Pos2::new(pr.right(), y),
        Align2::RIGHT_CENTER,
        end,
        font,
        t.muted,
    );

    if let Some(m) = clicked_metric {
        match m.top() {
            Some(top) => st.top = top,
            None => *action = Some(OverviewAction::Hardware),
        }
    }
}

fn plot_rect(row: Rect, g: &RowGeom) -> Rect {
    Rect::from_x_y_ranges(g.plot_x(row), row.y_range().shrink(8.0))
}

fn paint_history_row(
    p: &egui::Painter,
    rect: Rect,
    g: &RowGeom,
    m: Metric,
    trace: &Trace,
    inp: &Input<'_>,
    s: &HostSummary,
) {
    let t = tokens();
    let cy = rect.center().y;
    let (l1, l2) = (cy - 8.0, cy + 9.0);
    let d = inp.detail.map(|d| d.as_ref());
    let busiest_gpu = d.and_then(|d| {
        d.gpus.iter().max_by(|a, b| {
            a.util_pct
                .unwrap_or(0.0)
                .total_cmp(&b.util_pct.unwrap_or(0.0))
        })
    });

    // Label column.
    let lx = rect.left() + 10.0;
    paint_text(
        p,
        Pos2::new(lx, l1),
        Align2::LEFT_CENTER,
        m.label(),
        prop_font(12.5),
        t.text,
        g.label - 10.0,
    );
    let label2 = match m {
        Metric::Cpu => s.cpu_temp_c.map(ufmt::temp).unwrap_or_default(),
        Metric::Ram => {
            if s.swap_used_bytes > 0 {
                format!("swap {}", ufmt::cap_short(s.swap_used_bytes))
            } else {
                String::new()
            }
        }
        Metric::Gpu => busiest_gpu
            .map(|g| {
                let mut parts = Vec::new();
                if let Some(c) = g.temp_c {
                    parts.push(format!("{c:.0}°C"));
                }
                if let Some(w) = g.power_watts {
                    parts.push(format!("{w:.0}W"));
                }
                parts.join(" ")
            })
            .unwrap_or_default(),
        Metric::GpuMem => String::new(),
        Metric::Net => "RX / TX".into(),
        Metric::Disk => "R / W".into(),
    };
    paint_text(
        p,
        Pos2::new(lx, l2),
        Align2::LEFT_CENTER,
        &label2,
        mono_font(10.5),
        t.muted,
        g.label - 10.0,
    );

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
        None => (ufmt::MISSING.into(), t.faint),
    };
    paint_text(
        p,
        Pos2::new(cx, l1),
        Align2::RIGHT_CENTER,
        &v1,
        mono_font(16.0),
        v1_color,
        g.current,
    );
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
        mono_font(11.0),
        t.muted,
        g.current,
    );

    // Plot.
    let plot = plot_rect(rect, g);
    p.rect_filled(plot, 2, t.inset);
    p.hline(
        plot.x_range(),
        plot.center().y,
        Stroke::new(1.0_f32, t.separator.gamma_multiply(0.5)),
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
        p.circle_filled(*last, 2.5, color);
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
            mono_font(12.5),
            t.text2,
            g.peak,
        );
        paint_text(
            p,
            Pos2::new(px, l2),
            Align2::RIGHT_CENTER,
            &pk2,
            mono_font(10.5),
            t.faint,
            g.peak,
        );
    }
}

/// "NVIDIA GeForce RTX 4070 Laptop GPU" -> "RTX 4070 Laptop".
fn short_gpu(name: &str) -> String {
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

fn top_processes(
    ui: &mut Ui,
    st: &mut OverviewState,
    inp: &Input<'_>,
    action: &mut Option<OverviewAction>,
) {
    let t = tokens();
    let has_gpu = st.traces.as_ref().is_some_and(|s| s.has_gpu)
        || inp
            .detail
            .is_some_and(|d| d.processes.iter().any(|p| p.gpu_pct.is_some()));
    let options: Vec<(TopMetric, &str)> = [
        (TopMetric::Cpu, "CPU"),
        (TopMetric::Ram, "RAM"),
        (TopMetric::Gpu, "GPU"),
        (TopMetric::GpuMem, "GPU mem"),
        (TopMetric::Io, "I/O"),
    ]
    .into_iter()
    .filter(|(m, _)| has_gpu || !matches!(m, TopMetric::Gpu | TopMetric::GpuMem))
    .collect();
    if !options.iter().any(|(m, _)| *m == st.top) {
        st.top = TopMetric::Cpu;
    }
    let sel = options.iter().position(|(m, _)| *m == st.top).unwrap_or(0);
    let labels: Vec<&str> = options.iter().map(|o| o.1).collect();
    let mut pick = None;
    block_header(ui, "Top processes", |ui| {
        pick = segmented(ui, &labels, sel);
    });
    if let Some(i) = pick {
        st.top = options[i].0;
    }
    let metric = st.top;
    let w = ui.available_width();
    let name_w = w - 92.0 - 96.0;
    let (prim, sec) = match metric {
        TopMetric::Cpu => ("CPU/core", "RAM"),
        TopMetric::Ram => ("RAM", "CPU/core"),
        TopMetric::Gpu => ("GPU", "GPU mem"),
        TopMetric::GpuMem => ("GPU mem", "GPU"),
        TopMetric::Io => ("Read+write", "R / W"),
    };
    let (head, _) = ui.allocate_exact_size(Vec2::new(w, 20.0), Sense::hover());
    let p = ui.painter();
    let hy = head.center().y;
    let hf = prop_font(11.0);
    p.text(
        Pos2::new(head.left() + 6.0, hy),
        Align2::LEFT_CENTER,
        "Process",
        hf.clone(),
        t.muted,
    );
    p.text(
        Pos2::new(head.left() + name_w + 92.0 - 6.0, hy),
        Align2::RIGHT_CENTER,
        prim,
        hf.clone(),
        t.muted,
    );
    p.text(
        Pos2::new(head.right() - 6.0, hy),
        Align2::RIGHT_CENTER,
        sec,
        hf,
        t.muted,
    );
    p.hline(
        head.x_range(),
        head.bottom() - 0.5,
        Stroke::new(1.0_f32, t.separator),
    );

    let Some(d) = inp.detail else {
        ui.add_space(8.0);
        ui.label(egui::RichText::new("Process data appears once detail arrives.").color(t.muted));
        return;
    };
    let rows: Vec<usize> = st.top_rows(d).to_vec();
    let row_h = 26.0;
    if rows.is_empty() {
        let (r, _) = ui.allocate_exact_size(Vec2::new(w, row_h * 2.0), Sense::hover());
        let msg = match metric {
            TopMetric::Gpu | TopMetric::GpuMem => "No process reports GPU use.",
            TopMetric::Io => "No process reports disk I/O.",
            _ => "No activity.",
        };
        ui.painter().text(
            r.left_center() + Vec2::new(6.0, 0.0),
            Align2::LEFT_CENTER,
            msg,
            prop_font(12.5),
            t.muted,
        );
    }
    for i in rows {
        let pr = &d.processes[i];
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, row_h), Sense::click());
        let p = ui.painter();
        if resp.hovered() {
            p.rect_filled(rect, 2, t.hover);
        }
        let cy = rect.center().y;
        let (v1, v2) = top_values(metric, pr);
        let v1r = Pos2::new(rect.left() + name_w + 92.0 - 6.0, cy);
        paint_text(
            p,
            v1r,
            Align2::RIGHT_CENTER,
            &v1,
            mono_font(12.5),
            t.text,
            86.0,
        );
        paint_text(
            p,
            Pos2::new(rect.right() - 6.0, cy),
            Align2::RIGHT_CENTER,
            &v2,
            mono_font(11.5),
            t.muted,
            90.0,
        );
        let nr = paint_text(
            p,
            Pos2::new(rect.left() + 6.0, cy),
            Align2::LEFT_CENTER,
            &pr.name,
            prop_font(13.0),
            t.text,
            name_w - 12.0,
        );
        if let Some((text, color)) = context_pill(&pr.context)
            && nr.right() + 40.0 < rect.left() + name_w
        {
            let clip =
                Rect::from_x_y_ranges(nr.right()..=rect.left() + name_w - 4.0, rect.y_range());
            paint_pill(
                &p.with_clip_rect(clip.intersect(p.clip_rect())),
                Pos2::new(nr.right() + 6.0, cy),
                &text,
                color,
            );
        }
        let resp = resp
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text_at_pointer(format!("PID {} · open in Processes", pr.pid));
        if resp.clicked() {
            *action = Some(OverviewAction::OpenProcess {
                pid: pr.pid,
                start_time_unix: pr.start_time_unix,
                sort: metric.sort_col(),
            });
        }
    }
    // Device load no host process owns.
    if matches!(metric, TopMetric::Gpu | TopMetric::GpuMem) {
        let util = d
            .gpus
            .iter()
            .filter_map(|g| g.unattributed_util_pct)
            .max_by(|a, b| a.total_cmp(b));
        let vram: Option<u64> = d
            .gpus
            .iter()
            .filter_map(|g| g.unattributed_vram_bytes)
            .reduce(|a, b| a + b);
        if util.is_some_and(|u| u >= 0.5) || vram.is_some_and(|v| v > 0) {
            let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, row_h), Sense::hover());
            let p = ui.painter();
            p.hline(
                rect.x_range(),
                rect.top(),
                Stroke::new(1.0_f32, t.separator),
            );
            let cy = rect.center().y;
            p.text(
                Pos2::new(rect.left() + 6.0, cy),
                Align2::LEFT_CENTER,
                "Unattributed",
                prop_font(13.0),
                t.text2,
            );
            let (a, b) = match metric {
                TopMetric::Gpu => (ufmt::opt(util, ufmt::pct), ufmt::opt(vram, ufmt::cap_short)),
                _ => (ufmt::opt(vram, ufmt::cap), ufmt::opt(util, ufmt::pct)),
            };
            paint_text(
                p,
                Pos2::new(rect.left() + name_w + 92.0 - 6.0, cy),
                Align2::RIGHT_CENTER,
                &a,
                mono_font(12.5),
                t.text2,
                86.0,
            );
            paint_text(
                p,
                Pos2::new(rect.right() - 6.0, cy),
                Align2::RIGHT_CENTER,
                &b,
                mono_font(11.5),
                t.muted,
                90.0,
            );
            resp.on_hover_text(
                "GPU load no verified host process owns, for example a CUDA job inside WSL2 \
                 or a VM. Reported by the driver, not inferred.",
            );
        }
    }
    ui.add_space(2.0);
    if link_button(ui, &format!("All {} processes", d.processes.len())).clicked() {
        *action = Some(OverviewAction::AllProcesses {
            sort: metric.sort_col(),
        });
    }
}

fn top_values(m: TopMetric, p: &ProcessRow) -> (String, String) {
    let gpu = ufmt::opt(p.gpu_pct, ufmt::pct);
    let gmem = ufmt::opt(p.gpu_vram_bytes, ufmt::cap_short);
    match m {
        TopMetric::Cpu => (ufmt::pct(p.cpu_pct), ufmt::cap_short(p.mem_rss_bytes)),
        TopMetric::Ram => (ufmt::cap(p.mem_rss_bytes), ufmt::pct(p.cpu_pct)),
        TopMetric::Gpu => (gpu, gmem),
        TopMetric::GpuMem => (ufmt::opt(p.gpu_vram_bytes, ufmt::cap), gpu),
        TopMetric::Io => {
            let r = p.disk_read_bps.unwrap_or(0);
            let w = p.disk_write_bps.unwrap_or(0);
            (
                ufmt::rate(r + w),
                format!("{} / {}", ufmt::rate_short(r), ufmt::rate_short(w)),
            )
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

fn storage(ui: &mut Ui, inp: &Input<'_>, action: &mut Option<OverviewAction>) {
    let t = tokens();
    let mut go = false;
    block_header(ui, "Storage", |ui| {
        go = link_button(ui, "Show in Hardware").clicked();
    });
    if go {
        *action = Some(OverviewAction::Hardware);
    }
    let Some(d) = inp.detail else {
        ui.label(egui::RichText::new("Appears once detail arrives.").color(t.muted));
        return;
    };
    let mounts = views::mounts_by_fill(d, true);
    if mounts.is_empty() {
        ui.label(egui::RichText::new("No mounts reported.").color(t.muted));
        return;
    }
    for (pct, m) in mounts.into_iter().take(3) {
        views::mount_row(ui, pct, m);
        ui.add_space(2.0);
    }
}

fn cores(ui: &mut Ui, inp: &Input<'_>, max_rows: usize) {
    let t = tokens();
    let Some(d) = inp.detail else {
        return;
    };
    let cores = &d.cpu_per_core_pct;
    if cores.is_empty() {
        return;
    }
    let max = cores.iter().copied().fold(0.0f32, f32::max);
    let hot = cores.iter().filter(|c| **c >= attention::BUSY).count();
    let mut note = format!("{} logical · max {}", cores.len(), ufmt::pct(max));
    if hot > 0 {
        note.push_str(&format!(" · {hot} ≥90%"));
    }
    block_header(ui, "Per-core CPU", |ui| {
        ui.label(egui::RichText::new(note).size(11.5).color(t.muted));
    });
    views::core_strip(ui, cores, max_rows);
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
