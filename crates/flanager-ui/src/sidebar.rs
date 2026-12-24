//! The host list: one painted row per host with aligned CPU, RAM, GPU and
//! GPU memory columns, plus the filter bar shared with the fleet table.

use eframe::egui::{self, Align2, Pos2, Rect, RichText, Sense, Ui, Vec2};

use crate::attention::Severity;
use crate::theme::tokens;
use crate::ufmt;
use crate::views::{HostRow, load_shade, os_label};
use crate::widgets::{
    mono_font, paint_meter, paint_status, paint_text, pill, prop_font, severity_color,
};

/// Rows grow to show network, disk and uptime from this panel width.
const WIDE: f32 = 320.0;

/// Host filter box and tag pills (a menu when there are many tags).
pub fn filter_bar(
    ui: &mut Ui,
    id: &str,
    filter: &mut String,
    tag: &mut Option<String>,
    tags: &[String],
    focus: bool,
    width: f32,
) {
    let t = tokens();
    let r = ui.add(
        egui::TextEdit::singleline(filter)
            .id_salt(id)
            .hint_text("Filter hosts")
            .desired_width(width),
    );
    if focus {
        r.request_focus();
    }
    if r.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        filter.clear();
        r.surrender_focus();
    }
    if tags.is_empty() {
        return;
    }
    if tags.len() <= 5 {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
            let all = tag.is_none();
            if pill(ui, "all", if all { t.accent } else { t.muted }).clicked() {
                *tag = None;
            }
            for name in tags {
                let on = tag.as_deref() == Some(name.as_str());
                if pill(ui, name, if on { t.accent } else { t.muted }).clicked() {
                    *tag = if on { None } else { Some(name.clone()) };
                }
            }
        });
    } else {
        let label = match tag {
            Some(x) => format!("Tag: {x}"),
            None => "Tag: all".into(),
        };
        let resp = ui.button(label);
        egui::Popup::menu(&resp).show(|ui| {
            if ui.selectable_label(tag.is_none(), "all").clicked() {
                *tag = None;
            }
            for name in tags {
                let on = tag.as_deref() == Some(name.as_str());
                if ui.selectable_label(on, name).clicked() {
                    *tag = Some(name.clone());
                }
            }
        });
    }
}

fn columns(left: f32, right: f32) -> [f32; 5] {
    let w = (right - left) / 4.0;
    [left, left + w, left + 2.0 * w, left + 3.0 * w, right]
}

/// The list. Returns the id of a clicked host.
pub fn host_list(
    ui: &mut Ui,
    rows: &[HostRow],
    selected: Option<&str>,
    scroll_to_selected: bool,
) -> Option<String> {
    let t = tokens();
    let width = ui.available_width();
    let wide = width >= WIDE;
    let row_h = if wide { 80.0 } else { 60.0 };
    // Leave room for nested guides without shifting the metrics between rows.
    let depth = rows.iter().map(|r| r.depth).max().unwrap_or(0).min(3);
    let gutter = 26.0 + depth.saturating_sub(1) as f32 * crate::fleet_table::TREE_STEP;
    // Column headings.
    let (head, _) = ui.allocate_exact_size(Vec2::new(width, 18.0), Sense::hover());
    let x = columns(head.left() + gutter, head.right() - 8.0);
    let p = ui.painter();
    for (i, label) in ["CPU", "RAM", "GPU", "GPU mem"].iter().enumerate() {
        paint_text(
            p,
            Pos2::new(x[i], head.center().y),
            Align2::LEFT_CENTER,
            label,
            prop_font(10.5),
            t.faint,
            x[i + 1] - x[i] - 4.0,
        );
    }
    p.hline(
        head.x_range(),
        head.bottom(),
        egui::Stroke::new(1.0_f32, t.separator),
    );

    let mut clicked = None;
    egui::ScrollArea::vertical()
        .id_salt("host-list")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for r in rows {
                let is_sel = selected == Some(r.id.as_str());
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, row_h), Sense::click());
                if is_sel && scroll_to_selected {
                    resp.scroll_to_me(None);
                }
                if ui.is_rect_visible(rect) {
                    paint_row(ui, rect, r, is_sel, resp.hovered(), gutter);
                }
                let resp = resp.on_hover_ui_at_pointer(|ui| host_tooltip(ui, r));
                if resp.clicked() {
                    clicked = Some(r.id.clone());
                }
            }
            if rows.is_empty() {
                ui.add_space(8.0);
                ui.label(RichText::new("No hosts match the filter.").color(t.muted));
            }
        });
    clicked
}

fn paint_row(ui: &Ui, rect: Rect, r: &HostRow, selected: bool, hovered: bool, gutter: f32) {
    let t = tokens();
    let p = ui.painter();
    if selected {
        p.rect_filled(rect, 0, t.selected);
        p.vline(
            rect.left() + 1.0,
            rect.y_range(),
            egui::Stroke::new(2.0_f32, t.accent),
        );
    } else if hovered {
        p.rect_filled(rect, 0, t.hover);
    }
    let divider = if r.guides.contains(&true) {
        gutter
    } else {
        0.0
    };
    p.hline(
        rect.left() + divider..=rect.right(),
        rect.bottom() - 0.5,
        egui::Stroke::new(1.0_f32, t.separator.gamma_multiply(0.6)),
    );
    let top = rect.top();
    let indent = crate::fleet_table::branch(p, Pos2::new(rect.left() + 13.0, top + 16.0), rect, r);
    paint_status(
        p,
        Pos2::new(rect.left() + indent + 13.0, top + 16.0),
        r.status,
    );
    let os = r
        .parent
        .as_ref()
        .map_or_else(|| os_label(r.os), |(_, _, kind)| *kind);
    let os_rect = paint_text(
        p,
        Pos2::new(rect.right() - 8.0, top + 16.0),
        Align2::RIGHT_CENTER,
        os,
        prop_font(11.0),
        t.faint,
        70.0,
    );
    paint_text(
        p,
        Pos2::new(rect.left() + indent + 26.0, top + 16.0),
        Align2::LEFT_CENTER,
        &r.name,
        prop_font(13.5),
        t.text,
        (os_rect.left() - rect.left() - indent - 34.0).max(30.0),
    );

    let x = columns(rect.left() + gutter, rect.right() - 8.0);
    let Some(s) = r.current() else {
        let (text, color) = r.state_text();
        paint_text(
            p,
            Pos2::new(x[0], top + 38.0),
            Align2::LEFT_CENTER,
            &text,
            prop_font(12.0),
            color,
            x[4] - x[0],
        );
        return;
    };
    // Each reading with the value that fills its meter.
    let cells: [(Option<f32>, f32, egui::Color32, Option<Severity>); 4] = [
        (Some(s.cpu_total_pct), 100.0, t.cpu, None),
        (r.ram_pct(), 100.0, t.ram, r.ram_level),
        (
            s.gpu_load().map(|l| l.total_pct),
            s.gpu_load().map_or(100.0, |l| l.full_pct()),
            t.gpu,
            None,
        ),
        (r.gpu_mem_pct(), 100.0, t.gpu_mem, r.gpu_mem_level),
    ];
    for (i, (v, full, hue, level)) in cells.into_iter().enumerate() {
        let cw = x[i + 1] - x[i] - 8.0;
        match v {
            Some(v) => {
                let col = level.map_or(t.text, severity_color);
                paint_text(
                    p,
                    Pos2::new(x[i], top + 35.0),
                    Align2::LEFT_CENTER,
                    &ufmt::pct(v),
                    mono_font(12.0),
                    col,
                    cw,
                );
                let meter = Rect::from_min_size(Pos2::new(x[i], top + 45.0), Vec2::new(cw, 2.0));
                let frac = v / full;
                let fill = level.map_or_else(|| load_shade(hue, frac * 100.0), severity_color);
                paint_meter(p, meter, frac, fill);
            }
            None => {
                paint_text(
                    p,
                    Pos2::new(x[i], top + 35.0),
                    Align2::LEFT_CENTER,
                    ufmt::MISSING,
                    mono_font(12.0),
                    t.faint,
                    cw,
                );
            }
        }
    }
    if rect.width() >= WIDE {
        let text = format!(
            "net {}  disk {}  up {}",
            ufmt::rate_short(s.net_rx_bps + s.net_tx_bps),
            ufmt::rate_short(s.disk_read_bps + s.disk_write_bps),
            ufmt::duration(s.uptime_secs)
        );
        paint_text(
            p,
            Pos2::new(x[0], top + 63.0),
            Align2::LEFT_CENTER,
            &text,
            mono_font(11.0),
            t.muted,
            x[4] - x[0],
        );
    }
}

fn host_tooltip(ui: &mut Ui, r: &HostRow) {
    let t = tokens();
    let (state, color) = r.state_text();
    ui.label(RichText::new(&r.name).color(t.text));
    ui.label(RichText::new(state).color(color));
    if let Some((parent, _, kind)) = &r.parent {
        ui.label(format!("{kind} on {parent}"));
    }
    if let Some(ep) = &r.endpoint {
        ui.label(RichText::new(ep).color(t.muted).font(mono_font(11.5)));
    }
    if let Some(s) = r.current() {
        let mut lines = vec![
            format!("CPU      {}", ufmt::pct(s.cpu_total_pct)),
            format!(
                "RAM      {}",
                r.mem_total.map_or_else(
                    || ufmt::cap(s.mem_used_bytes),
                    |m| ufmt::cap_pair(s.mem_used_bytes, m)
                )
            ),
        ];
        if let Some(l) = s.gpu_load() {
            let mut line = format!("GPU      {}", ufmt::pct(l.total_pct));
            if l.cards > 1 {
                line.push_str(&format!(
                    " of {} ({} cards)",
                    ufmt::pct(l.full_pct()),
                    l.cards
                ));
            }
            lines.push(line);
        }
        if let Some((u, tot)) = r.gpu_mem() {
            lines.push(format!("GPU mem  {}", ufmt::cap_pair(u, tot)));
        }
        lines.push(format!(
            "Net      {} in, {} out",
            ufmt::rate(s.net_rx_bps),
            ufmt::rate(s.net_tx_bps)
        ));
        lines.push(format!(
            "Disk     {} read, {} write",
            ufmt::rate(s.disk_read_bps),
            ufmt::rate(s.disk_write_bps)
        ));
        lines.push(format!("Uptime   {}", ufmt::duration(s.uptime_secs)));
        ui.label(RichText::new(lines.join("\n")).font(mono_font(11.5)));
    } else if let Some(e) = &r.error {
        ui.label(RichText::new(e).color(t.muted).small());
    }
    if !r.tags.is_empty() {
        ui.label(RichText::new(r.tags.join(" · ")).color(t.faint).small());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flanager_proto::types::HostSummary;

    /// The GPU reading of a host and the filled share of its meter.
    fn gpu_cell(cards: &[f32]) -> (String, f32) {
        let mut latest = HostSummary::default();
        latest.set_gpu_load(cards.iter().copied().map(Some));
        let mut row = crate::fleet_table::tests::row(0, None);
        row.latest = Some(latest);
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx);
        crate::theme::apply(&ctx, flanager_proto::config::Theme::Dark);
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(260.0, 200.0))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    host_list(ui, std::slice::from_ref(&row), None, false);
                });
            },
        );
        let shapes: Vec<_> = out.shapes.iter().map(|s| &s.shape).collect();
        let text = shapes.iter().find_map(|s| match s {
            egui::Shape::Text(t) if t.galley.text().ends_with('%') && t.galley.text() != "0%" => {
                Some((t.galley.text().to_owned(), t.pos.x))
            }
            _ => None,
        });
        let (text, x) = text.expect("GPU reading");
        // The meter's track, then its fill, start below the reading.
        let bars: Vec<f32> = shapes
            .iter()
            .filter_map(|s| match s {
                egui::Shape::Rect(r)
                    if r.rect.height() == 2.0 && (r.rect.left() - x).abs() < 1.0 =>
                {
                    Some(r.rect.width())
                }
                _ => None,
            })
            .collect();
        assert_eq!(bars.len(), 2, "track and fill");
        (text, bars[1] / bars[0])
    }

    #[test]
    fn gpu_load_adds_up_over_cards() {
        for (cards, text, fill) in [
            (&[100.0][..], "100%", 1.0),
            (&[50.0, 100.0], "150%", 0.75),
            (&[100.0, 100.0], "200%", 1.0),
            (&[100.0, 100.0, 100.0], "300%", 1.0),
        ] {
            let (shown, frac) = gpu_cell(cards);
            assert_eq!(shown, text);
            assert!((frac - fill).abs() < 0.01, "{text}: {frac}");
        }
    }
}
