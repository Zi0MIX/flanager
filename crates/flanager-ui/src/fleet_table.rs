//! Full-window fleet table: one painted 36 pt row per host, a value and a
//! thin meter per utilization cell, sortable headings, and columns that drop
//! in a fixed order when the window is narrow.

use eframe::egui::{self, Align2, Pos2, Rect, Sense, Ui, Vec2};

use crate::attention::{self, Finding};
use crate::theme::tokens;
use crate::ufmt;
use crate::views::{HostRow, capacity_color, load_shade, os_label};
use crate::widgets::{
    dim, mono_font, paint_meter, paint_sort_arrow, paint_status, paint_text, prop_font,
    severity_color,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FleetCol {
    Host,
    State,
    Cpu,
    Ram,
    Gpu,
    GpuMem,
    Disk,
    Net,
    Procs,
    Uptime,
    Temp,
    Load,
}

/// Columns in display order: key, heading, width, right-aligned, tooltip.
const COLS: [(FleetCol, &str, f32, bool, Option<&str>); 12] = [
    (FleetCol::Host, "HOST", 190.0, false, None),
    (FleetCol::State, "STATE", 130.0, false, None),
    (FleetCol::Cpu, "CPU", 92.0, false, None),
    (FleetCol::Ram, "RAM", 150.0, false, None),
    (
        FleetCol::Gpu,
        "GPU",
        84.0,
        false,
        Some("GPU load, added up: 100% for each card"),
    ),
    (
        FleetCol::GpuMem,
        "GPU MEM",
        150.0,
        false,
        Some("GPU memory in use, all GPUs; integrated GPUs include shared memory"),
    ),
    (
        FleetCol::Disk,
        "DISK R / W",
        104.0,
        true,
        Some("Disk read / write, bytes per second"),
    ),
    (
        FleetCol::Net,
        "NET RX / TX",
        104.0,
        true,
        Some("Network receive / send, bytes per second"),
    ),
    (FleetCol::Procs, "PROCS", 64.0, true, None),
    (FleetCol::Uptime, "UPTIME", 76.0, true, None),
    (FleetCol::Temp, "TEMP", 64.0, true, Some("CPU package")),
    (
        FleetCol::Load,
        "LOAD",
        60.0,
        true,
        Some("1-minute load average (Linux)"),
    ),
];

/// Dropped first to last when the columns do not fit.
const DROP_ORDER: [FleetCol; 8] = [
    FleetCol::Load,
    FleetCol::Temp,
    FleetCol::Uptime,
    FleetCol::Procs,
    FleetCol::Disk,
    FleetCol::Net,
    FleetCol::GpuMem,
    FleetCol::Gpu,
];

const ROW_H: f32 = 36.0;
const HEAD_H: f32 = 24.0;
const PAD: f32 = 8.0;
/// The host column shrinks to this width before other columns drop, and
/// grows with the window up to `HOST_MAX`.
const HOST_MIN: f32 = 150.0;
const HOST_MAX: f32 = 300.0;

fn key(col: FleetCol, r: &HostRow) -> f64 {
    let s = r.current();
    match col {
        FleetCol::Cpu => s.map(|s| s.cpu_total_pct as f64),
        FleetCol::Ram => r.ram_pct().map(f64::from),
        FleetCol::Gpu => s.and_then(|s| s.gpu_load()).map(|l| l.total_pct.into()),
        FleetCol::GpuMem => r.gpu_mem_pct().map(f64::from),
        FleetCol::Temp => s.and_then(|s| s.cpu_temp_c).map(f64::from),
        FleetCol::Disk => s.map(|s| (s.disk_read_bps + s.disk_write_bps) as f64),
        FleetCol::Net => s.map(|s| (s.net_rx_bps + s.net_tx_bps) as f64),
        FleetCol::Load => s.and_then(|s| s.load_avg_1m).map(f64::from),
        FleetCol::Procs => s.map(|s| s.process_count as f64),
        FleetCol::Uptime => s.map(|s| s.uptime_secs as f64),
        FleetCol::Host | FleetCol::State => None,
    }
    .unwrap_or(-1.0)
}

fn state_rank(r: &HostRow) -> u8 {
    use crate::widgets::Status::*;
    match r.status {
        Failed => 0,
        Stale => 1,
        Offline => 2,
        Connecting | Waiting => 3,
        Live => 4,
    }
}

pub fn sort_fleet(rows: &mut [HostRow], col: FleetCol, desc: bool) {
    rows.sort_by(|a, b| {
        let o = match col {
            FleetCol::Host => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            FleetCol::State => state_rank(a).cmp(&state_rank(b)),
            _ => key(col, a).total_cmp(&key(col, b)),
        };
        let o = if desc { o.reverse() } else { o };
        o.then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    group_guests(rows);
}

/// Preserve the current ordering among siblings and keep original fleet
/// indices for navigation. A filtered child can stand alone. Missing parents
/// and cycles cannot drop rows.
pub fn group_guests(rows: &mut [HostRow]) {
    if !rows.iter().any(|r| r.parent.is_some()) {
        return;
    }
    let mut order = Vec::with_capacity(rows.len());
    let mut stack = Vec::new();
    for (i, row) in rows.iter().enumerate().rev() {
        if !row
            .parent
            .as_ref()
            .is_some_and(|(_, p, _)| rows.iter().any(|r| r.id == *p))
        {
            stack.push((i, 0));
        }
    }
    let mut seen = vec![false; rows.len()];
    while let Some((i, depth)) = stack.pop() {
        if std::mem::replace(&mut seen[i], true) {
            continue;
        }
        rows[i].depth = depth;
        order.push(i);
        for (j, child) in rows.iter().enumerate().rev() {
            if child
                .parent
                .as_ref()
                .is_some_and(|(_, p, _)| *p == rows[i].id)
            {
                stack.push((j, depth + 1));
            }
        }
    }
    for (i, row) in rows.iter_mut().enumerate() {
        if !seen[i] {
            row.depth = 0;
            order.push(i);
        }
    }
    // Move the existing rows in place, avoiding clones of histories or tags.
    let mut destination = vec![0; rows.len()];
    for (to, from) in order.into_iter().enumerate() {
        destination[from] = to;
    }
    for i in 0..destination.len() {
        while destination[i] != i {
            let j = destination[i];
            rows.swap(i, j);
            destination.swap(i, j);
        }
    }
    // A guide continues up from each child until it reaches its parent.
    // Work from the bottom so a last sibling ends in a curve, without a tail.
    let mut guides = [false; 3];
    for row in rows.iter_mut().rev() {
        row.guides = guides;
        guides[row.depth.min(3)..].fill(false);
        if (1..=3).contains(&row.depth) {
            guides[row.depth - 1] = true;
        }
    }
}

pub const TREE_STEP: f32 = 18.0;

/// Draw the visible portion of the tree in this row, including when its
/// parent has scrolled out of view. The origin is the root status centre.
pub fn branch(p: &egui::Painter, origin: Pos2, rect: Rect, row: &HostRow) -> f32 {
    let stroke = egui::Stroke::new(1.0_f32, tokens().outline.gamma_multiply(0.7));
    let y = p.round_to_pixel_center(origin.y);
    for (level, &continues) in row.guides.iter().enumerate() {
        let x = p.round_to_pixel_center(origin.x + TREE_STEP * level as f32);
        if continues {
            let from = if level == row.depth {
                y + 8.0
            } else {
                rect.top()
            };
            p.vline(x, from..=rect.bottom(), stroke);
        }
        if level + 1 == row.depth {
            // One continuous rounded elbow, tangent to the vertical guide.
            let from = if continues { y - 6.0 } else { rect.top() };
            p.add(egui::Shape::line(
                vec![
                    Pos2::new(x, from),
                    Pos2::new(x, y - 5.0),
                    Pos2::new(x + 0.7, y - 2.5),
                    Pos2::new(x + 2.5, y - 0.7),
                    Pos2::new(x + 5.0, y),
                    Pos2::new(x + TREE_STEP - 8.0, y),
                ],
                stroke,
            ));
        }
    }
    row.depth.min(3) as f32 * TREE_STEP
}

/// Visible columns and their widths for `avail` points.
fn layout(avail: f32) -> Vec<(usize, f32)> {
    let mut on = [true; 12];
    let total = |on: &[bool; 12]| -> f32 {
        COLS.iter()
            .zip(on)
            .filter(|(_, o)| **o)
            .map(|(c, _)| if c.0 == FleetCol::Host { HOST_MIN } else { c.2 })
            .sum()
    };
    for d in DROP_ORDER {
        if total(&on) <= avail {
            break;
        }
        if let Some(i) = COLS.iter().position(|c| c.0 == d) {
            on[i] = false;
        }
    }
    let extra = (avail - total(&on)).clamp(0.0, HOST_MAX - HOST_MIN);
    COLS.iter()
        .enumerate()
        .filter(|(i, _)| on[*i])
        .map(|(i, c)| (i, if i == 0 { HOST_MIN + extra } else { c.2 }))
        .collect()
}

/// The table. Returns the index of a clicked host.
pub fn fleet_table(ui: &mut Ui, rows: &[HostRow], sort: &mut (FleetCol, bool)) -> Option<usize> {
    let t = tokens();
    let avail = ui.available_width();
    let cols = layout(avail);
    let width: f32 = cols.iter().map(|c| c.1).sum::<f32>().min(avail);

    // Header.
    let (head, _) = ui.allocate_exact_size(Vec2::new(width, HEAD_H), Sense::hover());
    let mut x = head.left();
    for &(i, w) in &cols {
        let (col, title, _, right, tip) = COLS[i];
        let cell = Rect::from_x_y_ranges(x..=x + w, head.y_range());
        let resp = ui.interact(cell, ui.id().with(("fleet-col", i)), Sense::click());
        let active = sort.0 == col;
        let color = if active || resp.hovered() {
            t.text
        } else {
            t.muted
        };
        let p = ui.painter();
        let tr = if right {
            paint_text(
                p,
                Pos2::new(cell.right() - PAD, cell.center().y),
                Align2::RIGHT_CENTER,
                title,
                prop_font(11.0),
                color,
                w - 2.0 * PAD,
            )
        } else {
            paint_text(
                p,
                Pos2::new(cell.left() + PAD, cell.center().y),
                Align2::LEFT_CENTER,
                title,
                prop_font(11.0),
                color,
                w - 2.0 * PAD,
            )
        };
        if active {
            let ax = if right {
                tr.left() - 7.0
            } else {
                tr.right() + 7.0
            };
            paint_sort_arrow(p, Pos2::new(ax, cell.center().y), sort.1, t.text2);
        }
        let resp = match tip {
            Some(tip) => resp.on_hover_text(tip),
            None => resp,
        };
        if resp.clicked() {
            if active {
                sort.1 = !sort.1;
            } else {
                *sort = (col, !matches!(col, FleetCol::Host));
            }
        }
        x += w;
    }
    ui.painter().hline(
        head.x_range(),
        head.bottom() - 0.5,
        egui::Stroke::new(1.0_f32, t.separator),
    );

    let mut clicked = None;
    egui::ScrollArea::vertical()
        .id_salt("fleet-table")
        .auto_shrink([false, true])
        .max_height(ui.available_height())
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for (n, r) in rows.iter().enumerate() {
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::click());
                if ui.is_rect_visible(rect) {
                    let p = ui.painter();
                    if resp.hovered() {
                        p.rect_filled(rect, 0, t.hover);
                    } else if n % 2 == 1 {
                        p.rect_filled(rect, 0, t.stripe);
                    }
                    let mut x = rect.left();
                    for &(i, w) in &cols {
                        let cell = Rect::from_x_y_ranges(x..=x + w, rect.y_range());
                        paint_cell(p, cell, COLS[i].0, r);
                        x += w;
                    }
                }
                let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                if resp.clicked() {
                    clicked = Some(r.idx);
                }
            }
            if rows.is_empty() {
                ui.add_space(8.0);
                ui.label(dim("No hosts match the filter."));
            }
        });
    clicked
}

fn paint_cell(p: &egui::Painter, cell: Rect, col: FleetCol, r: &HostRow) {
    let t = tokens();
    let inner = cell.shrink2(Vec2::new(PAD, 0.0));
    let w = inner.width();
    let top = cell.top();
    let line1 = top + 14.0;
    let line2 = top + 27.0;
    let mono = mono_font(12.0);
    let missing = |p: &egui::Painter, right: bool| {
        let (pos, a) = if right {
            (
                Pos2::new(inner.right(), cell.center().y),
                Align2::RIGHT_CENTER,
            )
        } else {
            (
                Pos2::new(inner.left(), cell.center().y),
                Align2::LEFT_CENTER,
            )
        };
        paint_text(p, pos, a, ufmt::MISSING, mono_font(12.0), t.faint, w);
    };
    let s = r.current();
    match col {
        FleetCol::Host => {
            let indent = branch(p, Pos2::new(inner.left() + 4.0, line1), cell, r);
            let w = w - indent;
            let x = inner.left() + indent;
            paint_status(p, Pos2::new(x + 4.0, line1), r.status);
            paint_text(
                p,
                Pos2::new(x + 16.0, line1),
                Align2::LEFT_CENTER,
                &r.name,
                prop_font(13.5),
                t.text,
                w - 16.0,
            );
            let os = os_label(r.os);
            let mut sub = match &r.parent {
                Some((name, _, kind)) => format!("{kind} on {name} · {os}"),
                None => os.to_string(),
            };
            for tag in r
                .tags
                .iter()
                .filter(|t| r.parent.is_none() && !t.eq_ignore_ascii_case(os))
            {
                if !sub.is_empty() {
                    sub.push_str(" · ");
                }
                sub.push_str(tag);
            }
            paint_text(
                p,
                Pos2::new(x + 16.0, line2),
                Align2::LEFT_CENTER,
                &sub,
                prop_font(10.5),
                t.faint,
                w - 16.0,
            );
        }
        FleetCol::State => {
            let (text, color) = r.state_text();
            paint_text(
                p,
                Pos2::new(inner.left(), cell.center().y),
                Align2::LEFT_CENTER,
                &text,
                prop_font(12.0),
                color,
                w,
            );
        }
        FleetCol::Cpu | FleetCol::Gpu => {
            // The reading, and how much of the host's capacity it is.
            let (v, hue) = match col {
                FleetCol::Cpu => (s.map(|s| (s.cpu_total_pct, s.cpu_total_pct)), t.cpu),
                _ => (
                    s.and_then(|s| s.gpu_load())
                        .map(|l| (l.total_pct, l.share_pct())),
                    t.gpu,
                ),
            };
            match v {
                Some((v, share)) => {
                    paint_text(
                        p,
                        Pos2::new(inner.left(), line1),
                        Align2::LEFT_CENTER,
                        &ufmt::pct(v),
                        mono,
                        t.text,
                        w,
                    );
                    let m = Rect::from_min_size(
                        Pos2::new(inner.left(), line2 - 1.0),
                        Vec2::new(w, 3.0),
                    );
                    paint_meter(p, m, share / 100.0, load_shade(hue, share));
                }
                None => missing(p, false),
            }
        }
        FleetCol::Ram | FleetCol::GpuMem => {
            let (pair, level, hue, warn, bad) = match col {
                FleetCol::Ram => (
                    s.zip(r.mem_total)
                        .filter(|(_, m)| *m > 0)
                        .map(|(s, m)| (s.mem_used_bytes, m)),
                    r.ram_level,
                    t.ram,
                    attention::RAM_WARN,
                    attention::RAM_BAD,
                ),
                _ => (
                    r.gpu_mem(),
                    r.gpu_mem_level,
                    t.gpu_mem,
                    attention::GPU_MEM_WARN,
                    101.0,
                ),
            };
            match pair {
                Some((u, tot)) => {
                    let pct = u as f32 / tot as f32 * 100.0;
                    let vcol = level.map_or(t.text, severity_color);
                    let lr = paint_text(
                        p,
                        Pos2::new(inner.left(), line1),
                        Align2::LEFT_CENTER,
                        &ufmt::pct(pct),
                        mono.clone(),
                        vcol,
                        w,
                    );
                    paint_text(
                        p,
                        Pos2::new(inner.right(), line1),
                        Align2::RIGHT_CENTER,
                        &ufmt::cap_pair_short(u, tot),
                        mono_font(11.0),
                        t.muted,
                        (w - lr.width() - 6.0).max(10.0),
                    );
                    let fill = level.map_or_else(
                        || capacity_color(pct, warn, bad, load_shade(hue, pct)),
                        severity_color,
                    );
                    let m = Rect::from_min_size(
                        Pos2::new(inner.left(), line2 - 1.0),
                        Vec2::new(w, 3.0),
                    );
                    paint_meter(p, m, pct / 100.0, fill);
                }
                None => missing(p, false),
            }
        }
        FleetCol::Disk | FleetCol::Net => {
            let pair = s.map(|s| match col {
                FleetCol::Disk => (s.disk_read_bps, s.disk_write_bps),
                _ => (s.net_rx_bps, s.net_tx_bps),
            });
            match pair {
                Some((a, b)) => {
                    let text = format!("{} / {}", ufmt::rate_short(a), ufmt::rate_short(b));
                    let color = if a == 0 && b == 0 { t.faint } else { t.text };
                    paint_text(
                        p,
                        Pos2::new(inner.right(), cell.center().y),
                        Align2::RIGHT_CENTER,
                        &text,
                        mono,
                        color,
                        w,
                    );
                }
                None => missing(p, true),
            }
        }
        FleetCol::Procs | FleetCol::Uptime | FleetCol::Temp | FleetCol::Load => {
            let text = s.and_then(|s| match col {
                FleetCol::Procs => Some(s.process_count.to_string()),
                FleetCol::Uptime => Some(ufmt::duration(s.uptime_secs)),
                FleetCol::Temp => s.cpu_temp_c.map(ufmt::temp),
                _ => s.load_avg_1m.map(|l| format!("{l:.2}")),
            });
            match text {
                Some(text) => {
                    paint_text(
                        p,
                        Pos2::new(inner.right(), cell.center().y),
                        Align2::RIGHT_CENTER,
                        &text,
                        mono,
                        t.text2,
                        w,
                    );
                }
                None => missing(p, true),
            }
        }
    }
}

/// Findings across the fleet, one line each. Returns a clicked host index.
pub fn issues_list(ui: &mut Ui, issues: &[(usize, String, Finding)]) -> Option<usize> {
    let t = tokens();
    let mut clicked = None;
    if issues.is_empty() {
        return None;
    }
    ui.add_space(14.0);
    ui.label(egui::RichText::new("Issues").size(14.0).color(t.text));
    ui.add_space(4.0);
    for (idx, name, f) in issues {
        let w = ui.available_width().min(720.0);
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 24.0), Sense::click());
        let p = ui.painter();
        if resp.hovered() {
            p.rect_filled(rect, 2, t.hover);
        }
        p.vline(
            rect.left() + 1.0,
            rect.y_range().shrink(4.0),
            egui::Stroke::new(3.0_f32, severity_color(f.severity)),
        );
        let nr = paint_text(
            p,
            Pos2::new(rect.left() + 12.0, rect.center().y),
            Align2::LEFT_CENTER,
            name,
            prop_font(13.0),
            t.text,
            200.0,
        );
        paint_text(
            p,
            Pos2::new(nr.right() + 12.0, rect.center().y),
            Align2::LEFT_CENTER,
            &f.text,
            prop_font(13.0),
            severity_color(f.severity),
            w - nr.width() - 30.0,
        );
        if resp
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .clicked()
        {
            clicked = Some(*idx);
        }
    }
    clicked
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::model::{ConnState, Freshness};
    use crate::widgets::Status;
    use flanager_proto::HostSummary;

    pub(crate) fn row(idx: usize, vram: Option<(u64, u64)>) -> HostRow {
        HostRow {
            idx,
            parent: None,
            depth: 0,
            guides: [false; 3],
            id: format!("h{idx}"),
            name: format!("h{idx}"),
            os: None,
            conn: ConnState::Local,
            fresh: Freshness::Live,
            status: Status::Live,
            endpoint: None,
            latest: Some(HostSummary {
                gpu_vram_used_bytes: vram.map(|v| v.0),
                gpu_vram_total_bytes: vram.map(|v| v.1),
                ..Default::default()
            }),
            mem_total: None,
            seen_ago: None,
            tags: Vec::new(),
            error: None,
            ram_level: None,
            gpu_mem_level: None,
            cores: None,
            gpu_asleep: false,
        }
    }

    #[test]
    fn sorting_keeps_guests_with_hosts_and_preserves_original_indices() {
        let mut rows = vec![row(0, None), row(1, None), row(2, None), row(3, None)];
        rows[0].parent = Some(("h2".into(), "h2".into(), "VM"));
        rows[1].parent = Some(("h0".into(), "h0".into(), "Docker"));
        sort_fleet(&mut rows, FleetCol::Host, true);
        assert_eq!(
            rows.iter().map(|r| (r.idx, r.depth)).collect::<Vec<_>>(),
            [(3, 0), (2, 0), (0, 1), (1, 2)]
        );
        rows.retain(|r| r.idx != 2);
        sort_fleet(&mut rows, FleetCol::Host, false);
        assert_eq!(
            rows.iter().map(|r| (r.idx, r.depth)).collect::<Vec<_>>(),
            [(0, 0), (1, 1), (3, 0)]
        );
    }

    #[test]
    fn tree_guides_stop_at_the_last_visible_sibling() {
        let mut rows = vec![
            row(0, None),
            row(1, None),
            row(2, None),
            row(3, None),
            row(4, None),
        ];
        rows[1].parent = Some(("h0".into(), "h0".into(), "VM"));
        rows[2].parent = Some(("h1".into(), "h1".into(), "Docker"));
        rows[3].parent = Some(("h0".into(), "h0".into(), "VM"));
        group_guests(&mut rows);
        assert_eq!(rows[0].guides, [true, false, false]);
        assert_eq!(rows[1].guides, [true, true, false]);
        assert_eq!(rows[2].guides, [true, false, false]);
        assert_eq!(rows[3].guides, [false; 3]);
        assert_eq!(rows[4].guides, [false; 3]);
        rows.remove(3);
        group_guests(&mut rows);
        assert_eq!(rows[1].guides, [false, true, false]);
        assert_eq!(rows[2].guides, [false; 3]);
    }

    #[test]
    fn fleet_sorts_by_gpu_memory_fill() {
        const G: u64 = 1 << 30;
        let mut rows = vec![
            row(0, Some((2 * G, 8 * G))),
            row(1, None),
            row(2, Some((9 * G, 12 * G))),
        ];
        sort_fleet(&mut rows, FleetCol::GpuMem, true);
        let order: Vec<usize> = rows.iter().map(|r| r.idx).collect();
        assert_eq!(order, [2, 0, 1]);
    }

    #[test]
    fn narrow_layout_drops_load_and_temperature_first() {
        let all: f32 = COLS.iter().map(|c| c.2).sum::<f32>() - COLS[0].2 + HOST_MIN;
        assert_eq!(layout(all + 500.0).len(), 12);
        let cols = layout(all - 100.0);
        let keys: Vec<FleetCol> = cols.iter().map(|(i, _)| COLS[*i].0).collect();
        assert!(!keys.contains(&FleetCol::Load));
        assert!(!keys.contains(&FleetCol::Temp));
        assert!(keys.contains(&FleetCol::Procs));
        assert!(layout(all + 500.0)[0].1 <= HOST_MAX);
    }
}
