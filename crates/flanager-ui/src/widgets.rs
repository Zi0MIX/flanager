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

/// Underlined tab strip. `labels` pairs a label with an optional muted
/// count. Returns the clicked index.
pub fn tab_strip(ui: &mut Ui, labels: &[(&str, Option<String>)], selected: usize) -> Option<usize> {
    let t = tokens();
    let mut clicked = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        for (i, (label, count)) in labels.iter().enumerate() {
            let font = prop_font(13.5);
            let active = i == selected;
            let color = if active { t.text } else { t.muted };
            let g = ui.painter().layout_no_wrap(label.to_string(), font, color);
            let cg = count.as_ref().map(|c| {
                ui.painter()
                    .layout_no_wrap(c.clone(), mono_font(11.0), t.faint)
            });
            let w = g.size().x + cg.as_ref().map_or(0.0, |c| c.size().x + 5.0) + 20.0;
            let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 28.0), Sense::click());
            let p = ui.painter();
            if resp.hovered() && !active {
                p.rect_filled(rect.shrink2(Vec2::new(0.0, 2.0)), 3, t.hover);
            }
            let x = rect.left() + 10.0;
            let y = rect.center().y - g.size().y / 2.0;
            let gw = g.size().x;
            p.galley(Pos2::new(x, y), g, color);
            if let Some(cg) = cg {
                let cy = rect.center().y - cg.size().y / 2.0;
                p.galley(Pos2::new(x + gw + 5.0, cy), cg, t.faint);
            }
            if active {
                p.hline(
                    rect.x_range().shrink(6.0),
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
    let font = prop_font(12.5);
    let gs: Vec<_> = options
        .iter()
        .map(|o| {
            ui.painter()
                .layout_no_wrap(o.to_string(), font.clone(), t.text)
        })
        .collect();
    let widths: Vec<f32> = gs.iter().map(|g| g.size().x + 18.0).collect();
    let h = 24.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(widths.iter().sum(), h), Sense::hover());
    let p = ui.painter();
    p.rect(
        rect,
        CornerRadius::same(4),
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
                r.shrink(2.0),
                CornerRadius::same(3),
                t.selected,
                Stroke::new(1.0_f32, t.accent.gamma_multiply(0.6)),
                egui::StrokeKind::Inside,
            );
        } else if resp.hovered() {
            p.rect_filled(r.shrink(2.0), CornerRadius::same(3), t.hover);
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

/// A titled section card used by Hardware and the offline view.
pub fn section(ui: &mut Ui, title: &str, add: impl FnOnce(&mut Ui)) {
    let t = tokens();
    egui::Frame::new()
        .fill(t.panel)
        .stroke(Stroke::new(1.0_f32, t.separator))
        .corner_radius(4)
        .inner_margin(egui::Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).size(14.0).color(t.text));
            ui.add_space(6.0);
            add(ui);
        });
}

/// Key/value row inside a [`section`] grid.
pub fn kv(ui: &mut Ui, k: &str, v: impl Into<egui::WidgetText>) {
    ui.label(dim(k));
    ui.label(v);
    ui.end_row();
}
