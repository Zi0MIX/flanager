//! Host rows shared by the sidebar and the fleet table, and the Hardware and
//! Containers tabs, the per-core strip and the connection block shown for a
//! host that is not connected.

#[cfg(test)]
mod hardware_tests;
mod ryzen;

use std::collections::HashMap;
use std::sync::Arc;

use eframe::egui::{self, Align2, Color32, RichText, Sense, Ui, Vec2};
use egui_extras::{Column, TableBuilder};

use flanager_proto::{HostDetail, HostSummary, OsKind, ProcessContext};

use crate::attention::{self, Severity};
use crate::model::{ConnState, Freshness, HostState};
use crate::theme::tokens;
use crate::ufmt;
use crate::widgets::{
    Status, dim, kv, mono_font, paint_meter, paint_status, paint_text, section, severity_color,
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
        .corner_radius(4)
        .inner_margin(egui::Margin {
            left: 14,
            right: 12,
            top: 10,
            bottom: 10,
        });
    let r = frame.show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            let (g, _) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
            paint_status(ui.painter(), g.center(), status);
            ui.label(RichText::new(title).size(14.0).color(color));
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
        r.response.rect.left() + 1.5,
        r.response.rect.y_range().shrink(1.0),
        egui::Stroke::new(3.0_f32, color),
    );
    clicked
}

fn hw_grid(ui: &mut Ui, id: &str, add: impl FnOnce(&mut Ui)) {
    egui::Grid::new(id)
        .num_columns(2)
        .spacing([16.0, 5.0])
        .show(ui, add);
}

fn capacity_bar(ui: &mut Ui, used: u64, total: u64, color: Color32, warn: f32, bad: f32) {
    let t = tokens();
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 18.0), Sense::hover());
    let pct = if total > 0 {
        used as f32 / total as f32 * 100.0
    } else {
        0.0
    };
    let col = capacity_color(pct, warn, bad, color);
    let p = ui.painter();
    paint_text(
        p,
        rect.left_top(),
        Align2::LEFT_TOP,
        &ufmt::cap_pair(used, total),
        mono_font(12.0),
        t.text,
        w * 0.7,
    );
    paint_text(
        p,
        rect.right_top(),
        Align2::RIGHT_TOP,
        &ufmt::pct(pct),
        mono_font(12.0),
        if col == color { t.text2 } else { col },
        w * 0.3,
    );
    let (bar, _) = ui.allocate_exact_size(Vec2::new(w, 4.0), Sense::hover());
    paint_meter(ui.painter(), bar, pct / 100.0, col);
    ui.add_space(4.0);
}

/// One Hardware card, drawn into the column it lands in.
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
/// back to the top. Keep interactive expanders outside the reservation.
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

/// Hardware tab: cards in one to three columns depending on width.
pub fn hardware_tab(
    ui: &mut Ui,
    s: &HostState,
    latest: Option<&HostSummary>,
    d: Option<&HostDetail>,
    state: &mut Hardware,
) {
    let cols = if ui.available_width() >= 1500.0 {
        3
    } else if ui.available_width() >= 760.0 {
        2
    } else {
        1
    };
    let top = ui.cursor().top();
    let width = ui.available_width();
    let bottom = ui.available_rect_before_wrap().bottom();
    let same_size = state.width == width && state.bottom == bottom;
    let mut area = egui::ScrollArea::vertical()
        .id_salt(("hardware", &s.entry.id))
        .auto_shrink([false, false]);
    // The host's attention strip can appear or clear above a scrolled
    // viewport. Keep the content at the same screen position.
    if same_size && state.offset > 0. && top != state.top {
        area = area.vertical_scroll_offset((state.offset + top - state.top).max(0.));
    }
    let out = area.show_viewport(ui, |ui, viewport| {
        if viewport.top() <= 0. || !same_size {
            state.heights = [0.; 4];
        }
        let [cpu_height, sensor_block, memory_height, gpu_height] = &mut state.heights;
        let addresses = &mut state.addresses;
        let mut cards: Vec<Card<'_>> = Vec::new();
        if let Some(i) = &s.info {
            cards.push(Box::new(move |ui: &mut Ui| {
                section(ui, "System", |ui| {
                    hw_grid(ui, "hw-sys", |ui| {
                        kv(ui, "Hostname", i.hostname.as_str());
                        kv(ui, "OS", i.os_version.as_str());
                        kv(ui, "Kernel", i.kernel_version.as_str());
                        if let Some(l) = latest {
                            kv(ui, "Uptime", ufmt::duration(l.uptime_secs));
                        }
                        kv(
                            ui,
                            "Agent",
                            if s.is_local {
                                "in-process".to_string()
                            } else {
                                i.agent_version.clone()
                            },
                        );
                        kv(
                            ui,
                            "Process actions",
                            if s.allow_actions {
                                "enabled"
                            } else {
                                "read-only"
                            },
                        );
                    });
                });
            }));
            cards.push(Box::new(move |ui: &mut Ui| {
                section(ui, "CPU", |ui| {
                    hw_grid(ui, "hw-cpu", |ui| {
                        kv(ui, "Model", i.cpu_model.as_str());
                        kv(
                            ui,
                            "Cores",
                            format!("{} physical, {} logical", i.physical_cores, i.logical_cores),
                        );
                        if let Some(d) = d {
                            kv(
                                ui,
                                "Clock",
                                ufmt::opt(d.cpu_freq_mhz, |f| format!("{f} MHz")),
                            );
                            if let Some([a, b, c]) = d.load_avg {
                                kv(ui, "Load 1/5/15 min", format!("{a:.2}  {b:.2}  {c:.2}"));
                            }
                        }
                        let temp = latest.and_then(|l| l.cpu_temp_c);
                        let thermal = d.and_then(|d| d.ryzen.as_ref()?.thermal_limit_c);
                        if let (Some(v), Some(limit)) = (temp, thermal) {
                            kv(
                                ui,
                                "Package / limit",
                                format!("{} / {}", ufmt::temp(v), ufmt::temp(limit)),
                            );
                        } else {
                            kv(ui, "Package temperature", ufmt::opt(temp, ufmt::temp));
                        }
                    });
                    if let Some(d) = d {
                        ui.add_space(6.0);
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
                            ui.label(dim(note));
                        }
                        // A whole sample may be missing while the worker is
                        // busy. On valid samples always follow manual collapse.
                        if d.ryzen.is_some() || d.linux_cpu.is_some() {
                            *sensor_block = ui.min_rect().bottom() - start;
                        } else if *sensor_block > 0. {
                            ui.expand_to_include_y(start + *sensor_block);
                        }
                    }
                });
            }));
        }
        if let Some(d) = d {
            cards.push(Box::new(move |ui: &mut Ui| {
                live_section(ui, memory_height, |ui| memory_card(ui, d))
            }));
            cards.push(Box::new(move |ui: &mut Ui| {
                live_section(ui, gpu_height, |ui| gpu_card(ui, d))
            }));
            cards.push(Box::new(move |ui: &mut Ui| storage_card(ui, d)));
            cards.push(Box::new(move |ui: &mut Ui| network_card(ui, d, addresses)));
            if !d.sensors.is_empty() {
                cards.push(Box::new(move |ui: &mut Ui| {
                    section(ui, "Temperatures", |ui| {
                        hw_grid(ui, "hw-sensors", |ui| {
                            for t in &d.sensors {
                                kv(ui, &t.label, ufmt::temp(t.temp_c));
                            }
                        });
                    });
                }));
            }
            if !d.notes.is_empty() {
                cards.push(Box::new(move |ui: &mut Ui| {
                    section(ui, "What this agent cannot see", |ui| {
                        for n in &d.notes {
                            ui.add(egui::Label::new(dim(n)).wrap());
                        }
                    });
                }));
            }
        }
        if cards.is_empty() {
            ui.add_space(12.0);
            ui.label(dim("Hardware details appear once the host has connected."));
            return;
        }
        let mut columns: Vec<Vec<Card<'_>>> = (0..cols).map(|_| Vec::new()).collect();
        for (i, c) in cards.into_iter().enumerate() {
            columns[i % cols].push(c);
        }
        ui.columns(cols, |uis| {
            for (ui, cards) in uis.iter_mut().zip(columns) {
                for c in cards {
                    c(ui);
                    ui.add_space(10.0);
                }
            }
        });
        if d.is_none() {
            ui.label(dim(
                "Live hardware readings appear once the host is connected.",
            ));
        } else if viewport.top() > 0. && same_size {
            // A shorter notes/sensors card can clamp the scroll offset for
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

fn memory_card(ui: &mut Ui, d: &HostDetail) {
    let t = tokens();
    section(ui, "Memory", |ui| {
        let m = &d.memory;
        capacity_bar(
            ui,
            m.used_bytes,
            m.total_bytes,
            t.ram,
            attention::RAM_WARN,
            attention::RAM_BAD,
        );
        hw_grid(ui, "hw-mem", |ui| {
            if let Some(stats) = &d.ryzen {
                ryzen::memory(ui, stats);
            }
            kv(ui, "Available", ufmt::cap(m.available_bytes));
            kv(ui, "Cached", ufmt::opt(m.cached_bytes, ufmt::cap));
            kv(
                ui,
                "Committed",
                match (m.committed_bytes, m.commit_limit_bytes) {
                    (Some(c), Some(l)) => ufmt::cap_pair(c, l),
                    (Some(c), None) => ufmt::cap(c),
                    _ => ufmt::MISSING.into(),
                },
            );
            kv(
                ui,
                "Swap",
                if m.swap_total_bytes > 0 {
                    ufmt::cap_pair(m.swap_used_bytes, m.swap_total_bytes)
                } else {
                    "none".into()
                },
            );
        });
    });
}

fn gpu_card(ui: &mut Ui, d: &HostDetail) {
    let t = tokens();
    section(ui, "GPU", |ui| {
        if d.gpus.is_empty() {
            ui.label(dim("No GPU telemetry on this host."));
            return;
        }
        let virt = d.processes.iter().any(|p| {
            matches!(
                p.context,
                ProcessContext::Wsl { .. } | ProcessContext::Vm { .. }
            )
        });
        for (n, g) in d.gpus.iter().enumerate() {
            if n > 0 {
                ui.add_space(6.0);
            }
            ui.label(RichText::new(&g.name).color(t.text));
            if let (Some(u), Some(tot)) = (g.vram_used_bytes, g.vram_total_bytes) {
                capacity_bar(ui, u, tot, t.gpu_mem, attention::GPU_MEM_WARN, 101.0);
            }
            hw_grid(ui, &format!("hw-gpu-{n}"), |ui| {
                kv(ui, "Utilization", ufmt::opt(g.util_pct, ufmt::pct));
                kv(ui, "Temperature", ufmt::opt(g.temp_c, ufmt::temp));
                kv(
                    ui,
                    "Power",
                    ufmt::opt(g.power_watts, |w| format!("{w:.0} W")),
                );
                if g.unattributed_util_pct.is_some() || g.unattributed_vram_bytes.is_some() {
                    let label = if virt {
                        "Unattributed (WSL / VM)"
                    } else {
                        "Unattributed"
                    };
                    ui.label(dim(label)).on_hover_text(
                        "Device load no verified host process owns, for example a CUDA job \
                         inside WSL2 or a VM. It is shown here, not blamed on a host process.",
                    );
                    ui.label(format!(
                        "{} util, {}",
                        ufmt::opt(g.unattributed_util_pct, ufmt::pct),
                        ufmt::opt(g.unattributed_vram_bytes, ufmt::cap)
                    ));
                    ui.end_row();
                }
            });
        }
    });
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

/// One mount: path, free space and percentage above a meter.
pub fn mount_row(ui: &mut Ui, pct: f32, m: &flanager_proto::MountStats) {
    let t = tokens();
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 30.0), Sense::hover());
    let p = ui.painter();
    let col = capacity_color(pct, attention::MOUNT_WARN, attention::MOUNT_BAD, t.disk);
    let right = format!(
        "{} free · {}",
        ufmt::cap(m.total_bytes.saturating_sub(m.used_bytes)),
        ufmt::pct(pct)
    );
    let rr = paint_text(
        p,
        rect.right_top() + Vec2::new(0.0, 4.0),
        Align2::RIGHT_TOP,
        &right,
        mono_font(11.5),
        if col == t.disk { t.muted } else { col },
        w * 0.55,
    );
    paint_text(
        p,
        rect.left_top() + Vec2::new(0.0, 4.0),
        Align2::LEFT_TOP,
        &m.mount_point,
        mono_font(12.0),
        t.text,
        (w - rr.width() - 12.0).max(20.0),
    );
    let bar = egui::Rect::from_min_size(
        egui::pos2(rect.left(), rect.bottom() - 7.0),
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

fn storage_card(ui: &mut Ui, d: &HostDetail) {
    section(ui, "Storage", |ui| {
        if d.disks.is_empty() && d.mounts.is_empty() {
            ui.label(dim("No storage data."));
            return;
        }
        for (pct, m) in mounts_by_fill(d, false) {
            mount_row(ui, pct, m);
        }
        if !d.disks.is_empty() {
            ui.add_space(6.0);
            egui::Grid::new("hw-disks")
                .num_columns(4)
                .spacing([14.0, 4.0])
                .show(ui, |ui| {
                    ui.label(dim("Device"));
                    ui.label(dim("Read/s"));
                    ui.label(dim("Write/s"));
                    ui.label(dim("Busy"));
                    ui.end_row();
                    for disk in &d.disks {
                        ui.label(RichText::new(&disk.device).font(mono_font(12.0)));
                        ui.label(RichText::new(ufmt::rate(disk.read_bps)).font(mono_font(12.0)));
                        ui.label(RichText::new(ufmt::rate(disk.write_bps)).font(mono_font(12.0)));
                        ui.label(
                            RichText::new(ufmt::opt(disk.busy_pct, ufmt::pct))
                                .font(mono_font(12.0)),
                        );
                        ui.end_row();
                    }
                });
        }
    });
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
    section(ui, "Network", |ui| {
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
        ui.spacing_mut().item_spacing = Vec2::new(gap, 6.0);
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
        assert_eq!(masks[1].y - pos.y, 26.0);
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
