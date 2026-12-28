//! Painted building blocks shared by the views. Everything draws with the
//! active theme's [`tokens`]: one interactive area per widget at most, and
//! no text over coloured fills.

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontFamily, FontId, Pos2, Rect, RichText, Sense, Stroke,
    Ui, Vec2,
};

use crate::attention::Severity;
use crate::model::{ConnState, Freshness};
use crate::theme::tokens;

pub fn mono_font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Monospace)
}

pub fn prop_font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}

/// Muted secondary text.
pub fn dim(text: impl Into<String>) -> RichText {
    RichText::new(text).color(tokens().muted)
}

pub fn severity_color(s: Severity) -> Color32 {
    let t = tokens();
    match s {
        Severity::Info => t.text2,
        Severity::Warn => t.warn,
        Severity::Bad => t.bad,
    }
}

/// How a host's connection and data state is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Live,
    Waiting,
    Stale,
    Connecting,
    Offline,
    Failed,
}

impl Status {
    pub fn of(conn: &ConnState, fresh: Freshness) -> Self {
        match conn {
            ConnState::AuthFailed { .. } => Status::Failed,
            ConnState::Offline => Status::Offline,
            ConnState::Connecting => Status::Connecting,
            ConnState::Local | ConnState::Online { .. } => match fresh {
                Freshness::Live => Status::Live,
                Freshness::Waiting(_) => Status::Waiting,
                Freshness::Stale(_) | Freshness::Down => Status::Stale,
            },
        }
    }

    pub fn color(self) -> Color32 {
        let t = tokens();
        match self {
            Status::Live => t.ok,
            Status::Waiting | Status::Connecting => t.muted,
            Status::Stale => t.warn,
            Status::Offline => t.stale,
            Status::Failed => t.bad,
        }
    }
}

/// Connection glyph, distinct by shape as well as colour: filled circle
/// (live), hollow circle (offline, waiting), half circle (connecting),
/// hollow square (stale), filled diamond (failed).
pub fn paint_status(p: &egui::Painter, c: Pos2, status: Status) {
    let col = status.color();
    let r = 4.0;
    match status {
        Status::Live => {
            p.circle_filled(c, r, col);
        }
        Status::Offline | Status::Waiting => {
            p.circle_stroke(c, r - 0.5, Stroke::new(1.5_f32, col));
        }
        Status::Connecting => {
            p.circle_stroke(c, r - 0.5, Stroke::new(1.5_f32, col));
            p.add(egui::Shape::convex_polygon(
                half_disc(c, r - 0.5),
                col,
                Stroke::NONE,
            ));
        }
        Status::Stale => {
            p.rect_stroke(
                Rect::from_center_size(c, Vec2::splat(2.0 * r - 1.0)),
                1.0,
                Stroke::new(1.5_f32, col),
                egui::StrokeKind::Middle,
            );
        }
        Status::Failed => {
            p.add(egui::Shape::convex_polygon(
                vec![
                    c + Vec2::new(0.0, -r - 1.0),
                    c + Vec2::new(r + 1.0, 0.0),
                    c + Vec2::new(0.0, r + 1.0),
                    c + Vec2::new(-r - 1.0, 0.0),
                ],
                col,
                Stroke::NONE,
            ));
        }
    }
}

fn half_disc(c: Pos2, r: f32) -> Vec<Pos2> {
    // Left half, as a fan of points.
    (0..=8)
        .map(|i| {
            let a = std::f32::consts::FRAC_PI_2 + std::f32::consts::PI * i as f32 / 8.0;
            c + Vec2::new(a.cos() * r, -a.sin() * r)
        })
        .collect()
}

/// Thin horizontal meter: a track with a fill, no text.
pub fn paint_meter(p: &egui::Painter, rect: Rect, frac: f32, color: Color32) {
    let t = tokens();
    p.rect_filled(rect, CornerRadius::same(1), t.inset);
    let mut fill = rect;
    fill.set_width(rect.width() * frac.clamp(0.0, 1.0));
    if fill.width() >= 0.5 {
        p.rect_filled(fill, CornerRadius::same(1), color);
    }
}

/// Text painted at `pos`, clipped with an ellipsis to `max_width`.
/// Returns the painted rect.
pub fn paint_text(
    p: &egui::Painter,
    pos: Pos2,
    align: Align2,
    text: &str,
    font: FontId,
    color: Color32,
    max_width: f32,
) -> Rect {
    let mut job = egui::text::LayoutJob::single_section(
        text.to_owned(),
        egui::TextFormat::simple(font, color),
    );
    job.wrap = egui::text::TextWrapping {
        max_width: max_width.max(1.0),
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    let galley = p.layout_job(job);
    let rect = align.anchor_size(pos, galley.size());
    p.galley(rect.min, galley, color);
    rect
}

/// Small context pill (docker, wsl, vm), its left edge centred on
/// `left_center`. Returns the painted rect.
pub fn paint_pill(p: &egui::Painter, left_center: Pos2, text: &str, color: Color32) -> Rect {
    let galley = p.layout_no_wrap(text.to_string(), mono_font(11.0), color);
    let pad = Vec2::new(5.0, 1.5);
    let size = galley.size() + pad * 2.0;
    let rect = Rect::from_min_size(left_center - Vec2::new(0.0, size.y / 2.0), size);
    p.rect(
        rect,
        CornerRadius::same(3),
        color.gamma_multiply(0.14),
        Stroke::new(1.0_f32, color.gamma_multiply(0.45)),
        egui::StrokeKind::Inside,
    );
    p.galley(rect.min + pad, galley, color);
    rect
}

/// A pill as a clickable widget.
pub fn pill(ui: &mut Ui, text: &str, color: Color32) -> egui::Response {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), mono_font(11.0), color);
    let size = galley.size() + Vec2::new(10.0, 3.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    paint_pill(ui.painter(), rect.left_center(), text, color);
    resp
}

/// Underlined tab strip, `height` tall. `labels` pairs a label with an
/// optional muted count. Returns the clicked index.
pub fn tab_strip(
    ui: &mut Ui,
    labels: &[(&str, Option<String>)],
    selected: usize,
    height: f32,
) -> Option<usize> {
    let t = tokens();
    let mut clicked = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        for (i, (label, count)) in labels.iter().enumerate() {
            let active = i == selected;
            let color = if active { t.text } else { t.muted };
            let g = ui
                .painter()
                .layout_no_wrap(label.to_string(), prop_font(12.5), color);
            let cg = count.as_ref().map(|c| {
                ui.painter()
                    .layout_no_wrap(c.clone(), mono_font(10.5), t.faint)
            });
            let w = g.size().x + cg.as_ref().map_or(0.0, |c| c.size().x + 4.0) + 18.0;
            let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, height), Sense::click());
            resp.widget_info(|| {
                egui::WidgetInfo::selected(egui::WidgetType::Button, true, active, *label)
            });
            let p = ui.painter();
            if resp.hovered() && !active {
                p.rect_filled(rect, 0, t.hover);
            }
            let x = rect.left() + 9.0;
            let y = rect.center().y - g.size().y / 2.0;
            let gw = g.size().x;
            p.galley(Pos2::new(x, y), g, color);
            if let Some(cg) = cg {
                let cy = rect.center().y - cg.size().y / 2.0 + 0.5;
                p.galley(Pos2::new(x + gw + 4.0, cy), cg, t.faint);
            }
            if active {
                p.hline(
                    rect.x_range(),
                    rect.bottom() - 1.0,
                    Stroke::new(2.0_f32, t.accent),
                );
            }
            if resp.clicked() {
                clicked = Some(i);
            }
        }
    });
    clicked
}

/// Segmented control (mutually exclusive options in one outlined group).
pub fn segmented(ui: &mut Ui, options: &[&str], selected: usize) -> Option<usize> {
    let t = tokens();
    let font = prop_font(11.5);
    let gs: Vec<_> = options
        .iter()
        .map(|o| {
            ui.painter()
                .layout_no_wrap(o.to_string(), font.clone(), t.text)
        })
        .collect();
    let widths: Vec<f32> = gs.iter().map(|g| g.size().x + 14.0).collect();
    let h = 20.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(widths.iter().sum(), h), Sense::hover());
    let p = ui.painter();
    p.rect(
        rect,
        CornerRadius::same(2),
        t.inset,
        Stroke::new(1.0_f32, t.separator),
        egui::StrokeKind::Inside,
    );
    let mut x = rect.left();
    let mut clicked = None;
    for (i, (g, w)) in gs.into_iter().zip(widths).enumerate() {
        let r = Rect::from_min_size(Pos2::new(x, rect.top()), Vec2::new(w, h));
        let resp = ui.interact(r, ui.id().with(("seg", options[0], i)), Sense::click());
        let active = i == selected;
        let p = ui.painter();
        if active {
            p.rect(
                r.shrink(1.0),
                CornerRadius::same(1),
                t.selected,
                Stroke::new(1.0_f32, t.accent.gamma_multiply(0.6)),
                egui::StrokeKind::Inside,
            );
        } else if resp.hovered() {
            p.rect_filled(r.shrink(1.0), CornerRadius::same(1), t.hover);
        }
        let color = if active { t.text } else { t.muted };
        let pos = r.center() - g.size() / 2.0;
        p.galley(pos, g, color);
        if resp.clicked() {
            clicked = Some(i);
        }
        x += w;
    }
    clicked
}

/// A small text button with no frame until hovered.
pub fn link_button(ui: &mut Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(text).color(tokens().accent))
            .frame(false)
            .small(),
    )
}

/// The button that switches the colour theme: a disc, half of it filled.
pub fn theme_button(ui: &mut Ui, to_light: bool) -> egui::Response {
    let t = tokens();
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(22.0), Sense::click());
    let tip = if to_light {
        "Switch to the light theme"
    } else {
        "Switch to the dark theme"
    };
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, tip));
    let p = ui.painter();
    let color = if resp.hovered() {
        p.rect_filled(rect, 2, t.hover);
        t.text
    } else {
        t.text2
    };
    let c = rect.center();
    p.circle_stroke(c, 5.5, Stroke::new(1.2_f32, color));
    p.add(egui::Shape::convex_polygon(
        half_disc(c, 5.5),
        color,
        Stroke::NONE,
    ));
    resp.on_hover_text(tip)
}

/// One line of a time series, already in screen space. Gaps are `None`.
pub fn paint_trace(p: &egui::Painter, pts: &[Option<Pos2>], color: Color32) {
    let stroke = Stroke::new(1.5_f32, color);
    let mut run: Vec<Pos2> = Vec::new();
    let flush = |run: &mut Vec<Pos2>| {
        match run.len() {
            0 => {}
            1 => {
                p.circle_filled(run[0], 1.5, color);
            }
            _ => {
                p.add(egui::Shape::line(std::mem::take(run), stroke));
            }
        }
        run.clear();
    };
    for pt in pts {
        match pt {
            Some(q) => run.push(*q),
            None => flush(&mut run),
        }
    }
    flush(&mut run);
}

/// Sort indicator triangle centred on `c`.
pub fn paint_sort_arrow(p: &egui::Painter, c: Pos2, desc: bool, color: Color32) {
    let pts = if desc {
        vec![
            c + Vec2::new(-3.5, -2.0),
            c + Vec2::new(3.5, -2.0),
            c + Vec2::new(0.0, 2.5),
        ]
    } else {
        vec![
            c + Vec2::new(-3.5, 2.0),
            c + Vec2::new(3.5, 2.0),
            c + Vec2::new(0.0, -2.5),
        ]
    };
    p.add(egui::Shape::convex_polygon(pts, color, Stroke::NONE));
}

/// Key/value row of a two-column grid in a dialog.
pub fn kv(ui: &mut Ui, k: &str, v: impl Into<egui::WidgetText>) {
    ui.label(dim(k));
    ui.label(v);
    ui.end_row();
}

/// Height of one line in the dense blocks of Overview and Hardware.
pub const LINE: f32 = 18.0;

/// A one-pixel line across the available width.
pub fn hairline(ui: &mut Ui) {
    let (r, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
    ui.painter().hline(
        r.x_range(),
        r.top() + 0.5,
        Stroke::new(1.0_f32, tokens().separator),
    );
}

/// Heading of a block: a small title over a hairline, with a note at the
/// right. Painted in one area, which senses clicks when `link` is set.
pub fn block_title(ui: &mut Ui, title: &str, note: &str, link: bool) -> egui::Response {
    block_title_marked(ui, title, note, link, None)
}

/// A heading that also carries what needs attention in its block, beside
/// the title. The heading is as tall with it as without.
pub fn block_title_marked(
    ui: &mut Ui,
    title: &str,
    note: &str,
    link: bool,
    mark: Option<&crate::attention::Mark>,
) -> egui::Response {
    let t = tokens();
    let w = ui.available_width();
    let sense = if link { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 20.0), sense);
    let p = ui.painter();
    let y = rect.center().y - 0.5;
    let tr = paint_text(
        p,
        Pos2::new(rect.left(), y),
        Align2::LEFT_CENTER,
        title,
        prop_font(11.0),
        t.text,
        w,
    );
    let mut taken = tr.width();
    if let Some((severity, text)) = mark {
        let at = Pos2::new(tr.right() + 8.0, rect.center().y - 1.0);
        taken = paint_pill(p, at, text, severity_color(*severity)).right() - rect.left();
    }
    let color = if link && resp.hovered() {
        t.accent
    } else {
        t.muted
    };
    paint_text(
        p,
        Pos2::new(rect.right(), y),
        Align2::RIGHT_CENTER,
        note,
        mono_font(10.5),
        color,
        (w - taken - 10.0).max(1.0),
    );
    p.hline(
        rect.x_range(),
        rect.bottom() - 0.5,
        Stroke::new(1.0_f32, t.separator),
    );
    if link {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// One line of a block: a muted key in a column `key_w` wide, then the
/// value. A missing value is drawn dim, so the line keeps its place.
pub fn kv_line(ui: &mut Ui, key_w: f32, key: &str, value: &str) -> egui::Response {
    let t = tokens();
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, LINE), Sense::hover());
    let p = ui.painter();
    let y = rect.center().y;
    paint_text(
        p,
        Pos2::new(rect.left(), y),
        Align2::LEFT_CENTER,
        key,
        prop_font(11.5),
        t.muted,
        key_w - 6.0,
    );
    let color = if value == crate::ufmt::MISSING {
        t.faint
    } else {
        t.text2
    };
    paint_text(
        p,
        Pos2::new(rect.left() + key_w, y),
        Align2::LEFT_CENTER,
        value,
        mono_font(12.0),
        color,
        w - key_w,
    );
    resp
}

/// A reading with the share of its limit it has reached.
pub struct Gauge<'a> {
    pub label: &'a str,
    pub value: String,
    /// Filled share of the bar, or `None` for a reading without a limit.
    pub frac: Option<f32>,
    pub color: Color32,
}

/// Gauges in `cols` columns: label and value on one line, a thin bar under
/// them. Every gauge keeps its slot whether or not it has a value.
pub fn gauges(ui: &mut Ui, cols: usize, items: &[Gauge<'_>]) {
    let t = tokens();
    let cols = cols.max(1);
    let rows = items.len().div_ceil(cols);
    let (cell_h, gap) = (28.0, 12.0);
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, rows as f32 * cell_h), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let p = ui.painter();
    let cw = (w - gap * (cols as f32 - 1.0)) / cols as f32;
    for (i, g) in items.iter().enumerate() {
        let min = rect.min + Vec2::new((i % cols) as f32 * (cw + gap), (i / cols) as f32 * cell_h);
        let cell = Rect::from_min_size(min, Vec2::new(cw, cell_h));
        let y = cell.top() + 10.0;
        let lr = paint_text(
            p,
            Pos2::new(cell.left(), y),
            Align2::LEFT_CENTER,
            g.label,
            prop_font(11.0),
            t.muted,
            cw * 0.6,
        );
        let color = if g.value == crate::ufmt::MISSING {
            t.faint
        } else {
            t.text
        };
        paint_text(
            p,
            Pos2::new(cell.right(), y),
            Align2::RIGHT_CENTER,
            &g.value,
            mono_font(12.0),
            color,
            (cw - lr.width() - 6.0).max(1.0),
        );
        let bar = Rect::from_min_size(
            Pos2::new(cell.left(), cell.top() + 20.0),
            Vec2::new(cw, 3.0),
        );
        paint_meter(p, bar, g.frac.unwrap_or(0.0), g.color);
    }
}

/// Readings side by side in equal cells: a small label over each value.
/// A missing value is drawn dim and keeps its cell.
pub fn stats(ui: &mut Ui, cells: &[(&str, String, Color32)]) {
    let t = tokens();
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 34.0), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let p = ui.painter();
    let cw = w / cells.len().max(1) as f32;
    for (i, (label, value, color)) in cells.iter().enumerate() {
        let x = rect.left() + i as f32 * cw;
        paint_text(
            p,
            Pos2::new(x, rect.top() + 9.0),
            Align2::LEFT_CENTER,
            label,
            prop_font(10.0),
            t.muted,
            cw - 6.0,
        );
        let color = if value == crate::ufmt::MISSING {
            t.faint
        } else {
            *color
        };
        paint_text(
            p,
            Pos2::new(x, rect.top() + 23.0),
            Align2::LEFT_CENTER,
            value,
            mono_font(12.5),
            color,
            cw - 6.0,
        );
    }
}

/// A column of a [`matrix`]. One column may have no width: it takes what
/// the others leave.
pub struct MatrixCol {
    pub title: &'static str,
    pub width: f32,
    pub right: bool,
}

pub const fn mcol(title: &'static str, width: f32, right: bool) -> MatrixCol {
    MatrixCol {
        title,
        width,
        right,
    }
}

/// Where [`matrix`] put its rows.
pub struct MatrixOut {
    pub response: egui::Response,
    row_h: f32,
    top: f32,
    per_side: usize,
    side_w: f32,
    rows: usize,
}

impl MatrixOut {
    /// The row under the pointer.
    pub fn hovered_row(&self) -> Option<usize> {
        let pos = self.response.hover_pos()?;
        let rect = self.response.rect;
        if pos.y < self.top {
            return None;
        }
        let side = ((pos.x - rect.left()) / (self.side_w + MATRIX_GAP)) as usize;
        let row = ((pos.y - self.top) / self.row_h) as usize;
        let i = side * self.per_side + row;
        (row < self.per_side && i < self.rows).then_some(i)
    }
}

const MATRIX_GAP: f32 = 16.0;
const MATRIX_HEAD: f32 = 18.0;

/// A painted table of `rows` rows in one area, set side by side `sides`
/// times with the rows running down each side. `cell` paints one cell and
/// gets its rect; a cell without a reading paints `—` and keeps its place.
pub fn matrix(
    ui: &mut Ui,
    cols: &[MatrixCol],
    rows: usize,
    sides: usize,
    row_h: f32,
    mut cell: impl FnMut(&egui::Painter, usize, usize, Rect),
) -> MatrixOut {
    let t = tokens();
    let sides = sides.clamp(1, rows.max(1));
    let per_side = rows.div_ceil(sides).max(1);
    let w = ui.available_width();
    let side_w = (w - MATRIX_GAP * (sides as f32 - 1.0)) / sides as f32;
    let fixed: f32 = cols.iter().map(|c| c.width).sum();
    let flex = (side_w - fixed).max(0.0);
    let (rect, response) = ui.allocate_exact_size(
        Vec2::new(w, MATRIX_HEAD + per_side as f32 * row_h),
        Sense::hover(),
    );
    let out = MatrixOut {
        response,
        row_h,
        top: rect.top() + MATRIX_HEAD,
        per_side,
        side_w,
        rows,
    };
    if !ui.is_rect_visible(rect) {
        return out;
    }
    let p = ui.painter();
    for side in 0..sides {
        let left = rect.left() + side as f32 * (side_w + MATRIX_GAP);
        if side > 0 {
            p.vline(
                left - MATRIX_GAP / 2.0,
                rect.y_range(),
                Stroke::new(1.0_f32, t.separator),
            );
        }
        p.hline(
            left..=left + side_w,
            rect.top() + MATRIX_HEAD - 0.5,
            Stroke::new(1.0_f32, t.separator),
        );
        let mut x = left;
        let mut edges = Vec::with_capacity(cols.len());
        for c in cols {
            let cw = if c.width > 0.0 { c.width } else { flex };
            edges.push((x, x + cw));
            x += cw;
        }
        for (c, &(l, r)) in cols.iter().zip(&edges) {
            let y = rect.top() + MATRIX_HEAD / 2.0 - 0.5;
            let (pos, align) = if c.right {
                (Pos2::new(r - 4.0, y), Align2::RIGHT_CENTER)
            } else {
                (Pos2::new(l + 2.0, y), Align2::LEFT_CENTER)
            };
            paint_text(
                p,
                pos,
                align,
                c.title,
                prop_font(10.5),
                t.muted,
                r - l - 4.0,
            );
        }
        for n in 0..per_side {
            let i = side * per_side + n;
            if i >= rows {
                break;
            }
            let top = out.top + n as f32 * row_h;
            if n % 2 == 1 {
                p.rect_filled(
                    Rect::from_x_y_ranges(left..=left + side_w, top..=top + row_h),
                    0,
                    t.stripe,
                );
            }
            for (k, &(l, r)) in edges.iter().enumerate() {
                cell(p, i, k, Rect::from_x_y_ranges(l..=r, top..=top + row_h));
            }
        }
    }
    out
}

/// Text in a [`matrix`] cell, at the side its column is aligned to.
pub fn cell_text(p: &egui::Painter, cell: Rect, right: bool, text: &str, color: Color32) {
    let (pos, align) = if right {
        (
            Pos2::new(cell.right() - 4.0, cell.center().y),
            Align2::RIGHT_CENTER,
        )
    } else {
        (
            Pos2::new(cell.left() + 2.0, cell.center().y),
            Align2::LEFT_CENTER,
        )
    };
    let color = if text == crate::ufmt::MISSING {
        tokens().faint
    } else {
        color
    };
    paint_text(
        p,
        pos,
        align,
        text,
        mono_font(11.5),
        color,
        cell.width() - 4.0,
    );
}
