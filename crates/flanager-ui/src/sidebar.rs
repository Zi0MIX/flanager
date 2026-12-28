//! The docked fleet matrix: one painted line per host with CPU, RAM, GPU and
//! temperature columns, the fleet's totals pinned under it, and the filter
//! bar shared with the fleet table.

use eframe::egui::{self, Align2, Color32, Pos2, Rect, RichText, Sense, Stroke, Ui, Vec2};

use crate::model::Freshness;
use crate::theme::tokens;
use crate::ufmt;
use crate::views::HostRow;
use crate::widgets::{
    Status, mono_font, paint_meter, paint_status, paint_text, prop_font, severity_color,
};

/// Height of a host's line.
pub const ROW_H: f32 = 27.0;
/// Height of the column headings above the list.
pub const HEAD_H: f32 = 20.0;
/// Height of the fleet totals under the list.
pub const FOOTER_H: f32 = 96.0;
/// Width of each of the four reading columns.
const METRIC_W: f32 = 38.0;
const PAD: f32 = 6.0;

/// Whether a host passes the filter box and the tag menu. Words of the
/// filter must all match: `#word` a tag that starts with it, any other word
/// a part of the host's name or ID.
pub fn matches(r: &HostRow, filter: &str, tag: Option<&str>) -> bool {
    if tag.is_some_and(|t| !r.tags.iter().any(|x| x == t)) {
        return false;
    }
    let name = r.name.to_lowercase();
    filter.split_whitespace().all(|word| {
        let word = word.to_lowercase();
        match word.strip_prefix('#') {
            Some(tag) => r.tags.iter().any(|t| t.to_lowercase().starts_with(tag)),
            None => name.contains(&word) || r.id.contains(&word),
        }
    })
}

/// Host filter box with the tag menu beside it.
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
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        let label = match tag {
            Some(x) => format!("#{x}"),
            None => "#".into(),
        };
        let font = mono_font(11.5);
        let tag_w = if tags.is_empty() {
            0.0
        } else {
            let text = ui
                .painter()
                .layout_no_wrap(label.clone(), font.clone(), t.text);
            (text.size().x + 2.0 * ui.spacing().button_padding.x).min(width * 0.45) + 4.0
        };
        let r = ui.add(
            egui::TextEdit::singleline(filter)
                .id_salt(id)
                .hint_text("Filter hosts or #tag…")
                // The box adds its own margin around the text.
                .desired_width((width - tag_w - 8.0).max(40.0)),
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
        let color = if tag.is_some() { t.accent } else { t.muted };
        let resp = ui
            .add(egui::Button::new(RichText::new(label).font(font).color(color)).truncate())
            .on_hover_text("Show only hosts with a tag");
        egui::Popup::menu(&resp).show(|ui| {
            if ui.selectable_label(tag.is_none(), "all hosts").clicked() {
                *tag = None;
            }
            for name in tags {
                let on = tag.as_deref() == Some(name.as_str());
                if ui.selectable_label(on, format!("#{name}")).clicked() {
                    *tag = if on { None } else { Some(name.clone()) };
                }
            }
        });
    });
}

/// Right edges of the CPU, RAM, GPU and temperature columns.
fn columns(rect: Rect) -> [f32; 4] {
    let right = rect.right() - PAD;
    [
        right - 3.0 * METRIC_W,
        right - 2.0 * METRIC_W,
        right - METRIC_W,
        right,
    ]
}

/// The list under its column headings. Returns the id of a clicked host.
pub fn host_list(
    ui: &mut Ui,
    rows: &[HostRow],
    selected: Option<&str>,
    scroll_to_selected: bool,
) -> Option<String> {
    let t = tokens();
    let width = ui.available_width();
    let (head, _) = ui.allocate_exact_size(Vec2::new(width, HEAD_H), Sense::hover());
    let p = ui.painter();
    let font = prop_font(10.0);
    let y = head.center().y;
    p.text(
        Pos2::new(head.left() + 21.0, y),
        Align2::LEFT_CENTER,
        "HOST",
        font.clone(),
        t.muted,
    );
    for (x, label) in columns(head).into_iter().zip(["CPU", "RAM", "GPU", "TEMP"]) {
        p.text(
            Pos2::new(x, y),
            Align2::RIGHT_CENTER,
            label,
            font.clone(),
            t.muted,
        );
    }
    p.hline(
        head.x_range(),
        head.bottom() - 0.5,
        Stroke::new(1.0_f32, t.separator),
    );

    let mut clicked = None;
    egui::ScrollArea::vertical()
        .id_salt("host-list")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for (n, r) in rows.iter().enumerate() {
                let is_sel = selected == Some(r.id.as_str());
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::click());
                if is_sel && scroll_to_selected {
                    resp.scroll_to_me(None);
                }
                if ui.is_rect_visible(rect) {
                    let p = ui.painter();
                    if is_sel {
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
                    paint_row(p, rect, r);
                }
                resp.widget_info(|| {
                    egui::WidgetInfo::selected(egui::WidgetType::Button, true, is_sel, &r.name)
                });
                let resp = resp.on_hover_ui_at_pointer(|ui| host_tooltip(ui, r));
                if resp.clicked() {
                    clicked = Some(r.id.clone());
                }
            }
            if rows.is_empty() {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.add_space(8.0);
                    ui.label(RichText::new("No hosts match the filter.").color(t.muted));
                });
            }
        });
    clicked
}

/// What a host that has no current readings shows across the reading
/// columns: `offline · 3h`, `no data · 12s`.
fn state_note(r: &HostRow) -> String {
    match r.status {
        Status::Failed => "refused".into(),
        Status::Connecting => "connecting".into(),
        Status::Waiting => "waiting".into(),
        Status::Stale => match r.fresh {
            Freshness::Stale(s) => format!("no data · {}", ufmt::duration(s)),
            _ => "no data".into(),
        },
        Status::Offline | Status::Live => match r.seen_ago {
            Some(age) => format!("offline · {}", ufmt::duration(age)),
            None => "offline · never seen".into(),
        },
    }
}

/// The GPU reading: load added up over the cards, `zzz` for cards that are
/// powered down, a dash for a host without any.
fn gpu_cell(r: &HostRow) -> (String, Color32) {
    let t = tokens();
    match r.current().and_then(|s| s.gpu_load()) {
        Some(l) => (ufmt::pct(l.total_pct), value_color(l.share_pct())),
        None if r.gpu_asleep => ("zzz".into(), t.muted),
        None => (ufmt::MISSING.into(), t.faint),
    }
}

/// Idle readings step back, so that the busy ones stand out.
fn value_color(pct: f32) -> Color32 {
    let t = tokens();
    if pct < 1.0 {
        t.muted
    } else if pct < 50.0 {
        t.text2
    } else {
        t.text
    }
}

fn paint_row(p: &egui::Painter, rect: Rect, r: &HostRow) {
    let t = tokens();
    let y = rect.center().y;
    let indent = crate::fleet_table::branch(p, Pos2::new(rect.left() + 11.0, y), rect, r);
    paint_status(p, Pos2::new(rect.left() + indent + 11.0, y), r.status);
    let name_x = rect.left() + indent + 21.0;
    let x = columns(rect);
    let mono = mono_font(11.5);
    let Some(s) = r.current() else {
        let note = paint_text(
            p,
            Pos2::new(x[3], y),
            Align2::RIGHT_CENTER,
            &state_note(r),
            prop_font(11.5),
            r.status.color(),
            4.0 * METRIC_W,
        );
        paint_text(
            p,
            Pos2::new(name_x, y),
            Align2::LEFT_CENTER,
            &r.name,
            prop_font(12.5),
            t.text2,
            (note.left() - name_x - 6.0).max(24.0),
        );
        return;
    };
    paint_text(
        p,
        Pos2::new(name_x, y),
        Align2::LEFT_CENTER,
        &r.name,
        prop_font(12.5),
        t.text,
        (x[0] - METRIC_W - name_x - 2.0).max(24.0),
    );
    let ram = match r.ram_pct() {
        Some(v) => (
            ufmt::pct(v),
            r.ram_level.map_or(value_color(v), severity_color),
        ),
        None => (ufmt::MISSING.into(), t.faint),
    };
    let temp = match s.cpu_temp_c {
        Some(c) => (
            format!("{c:.0}°"),
            crate::views::capacity_color(c, 85.0, 95.0, t.text2),
        ),
        None => (ufmt::MISSING.into(), t.faint),
    };
    let cells = [
        (ufmt::pct(s.cpu_total_pct), value_color(s.cpu_total_pct)),
        ram,
        gpu_cell(r),
        temp,
    ];
    for (x, (text, color)) in x.into_iter().zip(cells) {
        paint_text(
            p,
            Pos2::new(x, y),
            Align2::RIGHT_CENTER,
            &text,
            mono.clone(),
            color,
            METRIC_W - 2.0,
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
        } else if r.gpu_asleep {
            lines.push("GPU      powered down".into());
        }
        if let Some((u, tot)) = r.gpu_mem() {
            lines.push(format!("GPU mem  {}", ufmt::cap_pair(u, tot)));
        }
        if let Some(c) = s.cpu_temp_c {
            lines.push(format!("CPU temp {}", ufmt::temp(c)));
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

/// What the fleet uses and has, over the hosts whose readings are current.
#[derive(Debug, Default, PartialEq)]
pub struct Totals {
    pub hosts: usize,
    pub live: usize,
    /// Logical processors in use and present.
    pub cores_used: f32,
    pub cores: u32,
    pub ram_used: u64,
    pub ram_total: u64,
    pub vram_used: u64,
    pub vram_total: u64,
    pub net_rx: u64,
    pub net_tx: u64,
    pub disk_read: u64,
    pub disk_write: u64,
}

impl Totals {
    /// A linked guest runs on its host's hardware, which is counted once:
    /// with the host. Its traffic and disk use are its host's too.
    pub fn of(rows: &[HostRow]) -> Self {
        let mut sum = Self {
            hosts: rows.len(),
            ..Self::default()
        };
        for r in rows {
            let Some(s) = r.current() else {
                continue;
            };
            sum.live += 1;
            if r.parent.is_some() {
                continue;
            }
            if let Some(cores) = r.cores {
                sum.cores += u32::from(cores);
                sum.cores_used += s.cpu_total_pct / 100.0 * f32::from(cores);
            }
            if let Some(total) = r.mem_total {
                sum.ram_total += total;
                sum.ram_used += s.mem_used_bytes;
            }
            if let Some((used, total)) = r.gpu_mem() {
                sum.vram_used += used;
                sum.vram_total += total;
            }
            sum.net_rx += s.net_rx_bps;
            sum.net_tx += s.net_tx_bps;
            sum.disk_read += s.disk_read_bps;
            sum.disk_write += s.disk_write_bps;
        }
        sum
    }
}

/// The fleet's totals, in the [`FOOTER_H`] under the host list.
pub fn fleet_footer(ui: &mut Ui, rows: &[HostRow]) {
    let t = tokens();
    let sum = Totals::of(rows);
    let (rect, resp) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), FOOTER_H), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, 0, t.raised);
    p.hline(
        rect.x_range(),
        rect.top() + 0.5,
        Stroke::new(1.0_f32, t.separator),
    );
    let inner = rect.shrink2(Vec2::new(8.0, 0.0));
    let mono = mono_font(11.0);
    let label = prop_font(10.0);
    let mut y = rect.top() + 12.0;
    p.text(
        Pos2::new(inner.left(), y),
        Align2::LEFT_CENTER,
        "FLEET",
        label.clone(),
        t.text2,
    );
    p.text(
        Pos2::new(inner.right(), y),
        Align2::RIGHT_CENTER,
        format!("{} of {} live", sum.live, sum.hosts),
        mono.clone(),
        t.muted,
    );
    let share = |used: f64, total: f64| {
        if total > 0.0 {
            (used / total) as f32
        } else {
            0.0
        }
    };
    let lines = [
        (
            "CPU",
            (sum.cores > 0).then(|| format!("{:.1} / {} cores", sum.cores_used, sum.cores)),
            share(sum.cores_used.into(), sum.cores.into()),
            t.cpu,
        ),
        (
            "RAM",
            (sum.ram_total > 0).then(|| ufmt::cap_pair(sum.ram_used, sum.ram_total)),
            share(sum.ram_used as f64, sum.ram_total as f64),
            t.ram,
        ),
        (
            "VRAM",
            (sum.vram_total > 0).then(|| ufmt::cap_pair(sum.vram_used, sum.vram_total)),
            share(sum.vram_used as f64, sum.vram_total as f64),
            t.gpu_mem,
        ),
    ];
    let value_right = inner.left() + (inner.width() * 0.66).max(150.0).min(inner.width());
    for (name, value, frac, color) in lines {
        y += 17.0;
        p.text(
            Pos2::new(inner.left(), y),
            Align2::LEFT_CENTER,
            name,
            label.clone(),
            t.muted,
        );
        let (text, text_color) = match &value {
            Some(v) => (v.as_str(), t.text),
            None => (ufmt::MISSING, t.faint),
        };
        paint_text(
            p,
            Pos2::new(value_right, y),
            Align2::RIGHT_CENTER,
            text,
            mono.clone(),
            text_color,
            value_right - inner.left() - 34.0,
        );
        let meter = Rect::from_x_y_ranges(value_right + 8.0..=inner.right(), y - 1.5..=y + 1.5);
        if meter.width() >= 12.0 {
            paint_meter(p, meter, frac, color);
        }
    }
    y += 17.0;
    let half = inner.width() / 2.0;
    for (i, (name, a, b)) in [
        ("NET", sum.net_rx, sum.net_tx),
        ("DISK", sum.disk_read, sum.disk_write),
    ]
    .into_iter()
    .enumerate()
    {
        let left = inner.left() + i as f32 * half;
        p.text(
            Pos2::new(left, y),
            Align2::LEFT_CENTER,
            name,
            label.clone(),
            t.muted,
        );
        let color = if a + b == 0 { t.muted } else { t.text };
        paint_text(
            p,
            Pos2::new(left + 34.0, y),
            Align2::LEFT_CENTER,
            &format!("{} / {}", ufmt::rate_short(a), ufmt::rate_short(b)),
            mono.clone(),
            color,
            half - 38.0,
        );
    }
    resp.on_hover_text(
        "Hosts with current readings. A linked guest shares its host's hardware and is \
         counted with it. NET is receive / send and DISK read / write, in bytes per second.",
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use flanager_proto::types::HostSummary;

    fn row(cards: &[f32]) -> HostRow {
        let mut latest = HostSummary::default();
        latest.set_gpu_load(cards.iter().copied().map(Some));
        let mut row = crate::fleet_table::tests::row(0, None);
        row.latest = Some(latest);
        row
    }

    /// Every text of the list drawn for `rows`, in the width of the dock.
    fn texts(rows: &[HostRow]) -> Vec<(String, Rect)> {
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx);
        crate::theme::apply(&ctx, flanager_proto::config::Theme::Dark);
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(276.0, 300.0))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::new())
                    .show(ctx, |ui| {
                        host_list(ui, rows, None, false);
                    });
            },
        );
        out.shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => {
                    Some((t.galley.text().to_owned(), t.visual_bounding_rect()))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn gpu_load_adds_up_over_cards() {
        for (cards, text) in [
            (&[100.0][..], "100%"),
            (&[50.0, 100.0], "150%"),
            (&[100.0, 100.0, 100.0], "300%"),
        ] {
            let shown = texts(&[row(cards)]);
            assert!(shown.iter().any(|(s, _)| s == text), "{text}: {shown:?}");
        }
    }

    #[test]
    fn a_host_is_one_line_whatever_its_state() {
        let mut asleep = row(&[]);
        asleep.gpu_asleep = true;
        asleep.name = "a-laptop-with-a-rather-long-name".into();
        let mut offline = row(&[]);
        offline.fresh = Freshness::Down;
        offline.status = Status::Offline;
        offline.seen_ago = Some(3 * 3600);
        let shown = texts(&[asleep, row(&[]), offline]);
        let line = |text: &str| {
            let (_, rect) = shown
                .iter()
                .find(|(s, _)| s == text)
                .unwrap_or_else(|| panic!("{text}: {shown:?}"));
            ((rect.center().y - HEAD_H) / ROW_H).floor()
        };
        assert_eq!(line("zzz"), 0.0);
        // No card and one that is asleep are told apart.
        assert_eq!(
            shown.iter().filter(|(s, _)| s == ufmt::MISSING).count(),
            2 + 3,
            "RAM and temperature of both live hosts, GPU of one: {shown:?}"
        );
        assert_eq!(line("offline · 3h"), 2.0);
        for (text, rect) in &shown {
            assert!(rect.right() <= 276.0, "{text} {rect:?}");
        }
        // A long name gives way to the readings beside it.
        let name = shown
            .iter()
            .find(|(s, _)| s.starts_with("a-laptop"))
            .unwrap();
        let cpu = shown.iter().find(|(s, _)| s == "0%").unwrap();
        assert!(name.1.right() < cpu.1.left(), "{name:?} {cpu:?}");
    }

    #[test]
    fn filter_words_match_names_and_tags() {
        let mut r = row(&[]);
        r.name = "Build Box".into();
        r.id = "build-box".into();
        r.tags = vec!["linux".into(), "gpu".into()];
        for (filter, tag, shown) in [
            ("", None, true),
            ("build", None, true),
            ("box #lin", None, true),
            ("#gpu #linux", None, true),
            ("#win", None, false),
            ("desk", None, false),
            ("build", Some("gpu"), true),
            ("build", Some("windows"), false),
        ] {
            assert_eq!(matches(&r, filter, tag), shown, "{filter:?} {tag:?}");
        }
    }

    #[test]
    fn totals_count_shared_hardware_once() {
        const G: u64 = 1 << 30;
        let host = |cpu: f32, cores: u16, ram: (u64, u64)| {
            let mut r = crate::fleet_table::tests::row(0, Some((2 * G, 8 * G)));
            let s = r.latest.as_mut().unwrap();
            s.cpu_total_pct = cpu;
            s.mem_used_bytes = ram.0;
            s.net_rx_bps = 1000;
            r.mem_total = Some(ram.1);
            r.cores = Some(cores);
            r
        };
        let mut guest = host(100.0, 16, (4 * G, 16 * G));
        guest.parent = Some(("h0".into(), "h0".into(), "WSL"));
        let mut down = host(100.0, 64, (G, 64 * G));
        down.fresh = Freshness::Down;
        let sum = Totals::of(&[host(50.0, 16, (8 * G, 32 * G)), guest, down]);
        assert_eq!(
            sum,
            Totals {
                hosts: 3,
                live: 2,
                cores_used: 8.0,
                cores: 16,
                ram_used: 8 * G,
                ram_total: 32 * G,
                vram_used: 2 * G,
                vram_total: 8 * G,
                net_rx: 1000,
                ..Default::default()
            }
        );
    }
}
