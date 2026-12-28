//! The eframe application: the shell (the docked fleet matrix and the bar
//! with the selected host and its tabs), keyboard handling, subscriptions and
//! repaint scheduling.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, Key, Pos2, Rect, RichText, Sense, Stroke, Ui, Vec2};

use flanager_proto::config::Theme;
use flanager_proto::{HostDetail, HostSummary, OsKind};

use crate::attention::{self, Finding, HostWatch, Severity, Target};
use crate::fleet::Fleet;
use crate::fleet_table::{self, FleetCol};
use crate::model::{ConnState, Freshness, HostCommand, HostState};
use crate::overview::{self, OverviewAction, OverviewState};
use crate::processes::{self, HostCtx, ProcAction, ProcCol, ProcView};
use crate::repaint::Repainter;
use crate::restart::RestartDialog;
use crate::sidebar;
use crate::theme::{self, tokens};
use crate::ufmt;
use crate::updates::{Next, Updates};
use crate::views::{self, ContainerCounts, HostRow};
use crate::widgets::{
    Status, dim, mono_font, paint_status, pill, segmented, severity_color, tab_strip,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Overview,
    Processes,
    Hardware,
    Containers,
}

const TABS: [Tab; 4] = [
    Tab::Overview,
    Tab::Processes,
    Tab::Hardware,
    Tab::Containers,
];

/// Below this window width the host list moves into a popup.
const NARROW: f32 = 1120.0;
/// Height of the bars that head the fleet matrix and the workspace.
const BAR_H: f32 = 30.0;

struct KillRequest {
    host_id: String,
    host_name: String,
    is_local: bool,
    pid: u32,
    start_time_unix: u64,
    name: String,
    user: Option<String>,
    cmdline: String,
    force: bool,
    windows: bool,
}

fn kill_problem(
    req: &KillRequest,
    s: &HostState,
    paused: bool,
    now: Instant,
) -> Option<&'static str> {
    if req.is_local != s.is_local || req.host_id != s.entry.id {
        Some("The target host changed.")
    } else if !s.allow_actions {
        Some("This agent is read-only.")
    } else if s.freshness(now) != Freshness::Live {
        Some("The host's data is not current.")
    } else if paused {
        Some("Live data is paused.")
    } else if req.start_time_unix == 0
        || !s.detail.as_ref().is_some_and(|d| {
            d.processes
                .iter()
                .any(|p| p.pid == req.pid && p.start_time_unix == req.start_time_unix)
        })
    {
        Some("The process is no longer running.")
    } else {
        None
    }
}

#[test]
fn confirmation_rechecks_identity_freshness_and_permissions() {
    use flanager_proto::{ProcState, ProcessContext, ProcessRow};
    let mut state = HostState::new(
        flanager_proto::config::HostEntry {
            id: "desk".into(),
            display: "Desk".into(),
            tags: vec![],
            endpoints: vec![],
            linked_guests: vec![],
        },
        true,
        60,
    );
    state.allow_actions = true;
    state.set_detail(HostDetail {
        processes: vec![ProcessRow {
            pid: 8,
            ppid: None,
            start_time_unix: 123,
            name: "work".into(),
            context: ProcessContext::Host,
            user: None,
            state: ProcState::Running,
            cpu_pct: 0.,
            gpu_pct: None,
            gpu_vram_bytes: None,
            mem_rss_bytes: 0,
            disk_read_bps: None,
            disk_write_bps: None,
            threads: None,
            cmdline: String::new(),
        }],
        ..Default::default()
    });
    let mut req = KillRequest {
        host_id: "desk".into(),
        host_name: "Desk".into(),
        is_local: true,
        pid: 8,
        start_time_unix: 123,
        name: "work".into(),
        user: None,
        cmdline: String::new(),
        force: true,
        windows: false,
    };
    let now = Instant::now();
    assert!(kill_problem(&req, &state, false, now).is_none());
    assert!(kill_problem(&req, &state, true, now).is_some());
    assert!(kill_problem(&req, &state, false, now + Duration::from_secs(60)).is_some());
    state.allow_actions = false;
    assert!(kill_problem(&req, &state, false, now).is_some());
    state.allow_actions = true;
    req.is_local = false;
    assert!(kill_problem(&req, &state, false, now).is_some());
    req.is_local = true;
    req.start_time_unix -= 1;
    assert!(kill_problem(&req, &state, false, now).is_some());
}

/// Frozen readings of the selected host while paused (Space).
struct Paused {
    host_id: String,
    detail: Option<Arc<HostDetail>>,
    history: Vec<HostSummary>,
    latest: HostSummary,
    revision: u64,
    at: Instant,
}

/// Things the detail view asks for once its borrows end.
enum Nav {
    Select(String),
    Tab(Tab),
    TogglePause,
    Reconnect,
    Kill(KillRequest),
    RestartAgent(String),
    Banner(String),
}

pub struct FlanagerApp {
    first_frame_logged: bool,
    fleet: Fleet,
    repaint: Repainter,
    selected: Option<String>,
    fleet_mode: bool,
    host_filter: String,
    tag: Option<String>,
    tags: Vec<String>,
    tab: Tab,
    procs: ProcView,
    hardware: views::Hardware,
    overview: OverviewState,
    containers: ContainerCounts,
    fleet_sort: (FleetCol, bool),
    paused: Option<Paused>,
    host_list_focus: bool,
    focus_search: bool,
    focus_host_filter: bool,
    pending_kill: Option<KillRequest>,
    restart_agent: Option<RestartDialog>,
    updates: Updates,
    theme: Theme,
    banner: Option<String>,
    watches: HashMap<String, HostWatch>,
    pause_seq: u64,
    perf: crate::perf::Perf,
    last_frame: Option<Instant>,
    /// Closing so that an update can finish.
    restarting: bool,
}

impl FlanagerApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        fleet_builder: impl FnOnce(Repainter) -> std::io::Result<Fleet>,
        banner: Option<String>,
        config_path: Option<std::path::PathBuf>,
    ) -> std::io::Result<Self> {
        let repaint = Repainter::new(cc.egui_ctx.clone());
        let fleet = fleet_builder(repaint.clone())?;
        let theme = fleet.config.ui.theme;
        theme::install_fonts(&cc.egui_ctx);
        theme::apply(&cc.egui_ctx, theme);
        let mut selected = fleet.hosts.first().map(|h| h.id.clone());
        let mut tab = Tab::Overview;
        let mut fleet_mode = false;
        let mut updates = Updates::new(&fleet, repaint.clone(), config_path);
        if let Some((view, host)) = crate::perf::start_view() {
            match view.as_str() {
                "processes" => tab = Tab::Processes,
                "hardware" => tab = Tab::Hardware,
                "containers" => tab = Tab::Containers,
                "fleet" => fleet_mode = true,
                "updates" => updates.open = true,
                _ => {}
            }
            if let Some(h) = host.filter(|h| fleet.find(h).is_some()) {
                selected = Some(h);
            }
        }
        let tags = fleet.config.all_tags();
        Ok(Self {
            first_frame_logged: false,
            fleet,
            repaint,
            selected,
            fleet_mode,
            host_filter: String::new(),
            tag: None,
            tags,
            tab,
            procs: ProcView::default(),
            hardware: views::Hardware::default(),
            overview: OverviewState::default(),
            containers: ContainerCounts::default(),
            fleet_sort: (FleetCol::Host, false),
            paused: None,
            host_list_focus: false,
            focus_search: false,
            focus_host_filter: false,
            pending_kill: None,
            restart_agent: None,
            updates,
            theme,
            banner,
            watches: HashMap::new(),
            pause_seq: 0,
            perf: crate::perf::Perf::from_env(),
            last_frame: None,
            restarting: false,
        })
    }

    /// What is on screen, as [`crate::perf::start_view`] takes it.
    pub fn view(&self) -> String {
        let view = match self.tab {
            _ if self.fleet_mode => "fleet",
            Tab::Overview => "overview",
            Tab::Processes => "processes",
            Tab::Hardware => "hardware",
            Tab::Containers => "containers",
        };
        match &self.selected {
            Some(host) => format!("{view}@{host}"),
            None => view.into(),
        }
    }

    /// An update is being sent or installed; ending now would cut it off.
    pub fn updating(&self) -> bool {
        self.updates.busy()
    }

    /// Start the updated program if it is waiting for this one to end. If so,
    /// the caller must end it, whether or not the start worked.
    pub fn restart_for_update(&mut self) -> bool {
        if !self.restarting && self.updates.must_restart() {
            self.restarting = true;
            self.fleet.shutdown();
            if let Err(e) = self.updates.restart() {
                tracing::error!("{e}");
            }
        }
        self.restarting
    }

    fn matches_filter(&self, r: &HostRow) -> bool {
        sidebar::matches(r, &self.host_filter, self.tag.as_deref())
    }

    fn select(&mut self, id: &str) {
        if self.selected.as_deref() != Some(id) {
            self.selected = Some(id.to_string());
            self.paused = None;
            self.procs.reset_for_host();
            self.overview.picked = None;
            self.hardware.clear();
        }
    }

    fn handle_keys(&mut self, ctx: &egui::Context, rows: &[HostRow]) {
        if ctx.input(|i| i.key_pressed(Key::F1)) {
            self.fleet_mode = !self.fleet_mode;
        }
        if ctx.wants_keyboard_input()
            || self.pending_kill.is_some()
            || self.restart_agent.is_some()
            || self.updates.open
        {
            self.host_list_focus = false;
            return;
        }
        if ctx.input(|i| i.key_pressed(Key::Space)) && !self.fleet_mode {
            self.toggle_pause();
        }
        if ctx.input(|i| i.key_pressed(Key::Escape)) && self.procs.selected.is_some() {
            self.procs.selected = None;
            self.procs.inspection = None;
        }
        if ctx.input(|i| i.key_pressed(Key::Slash)) {
            if self.fleet_mode {
                self.focus_host_filter = true;
            } else {
                self.tab = Tab::Processes;
                self.focus_search = true;
            }
        }
        if self.host_list_focus && !rows.is_empty() {
            let up = ctx.input(|i| i.key_pressed(Key::ArrowUp));
            let down = ctx.input(|i| i.key_pressed(Key::ArrowDown));
            if up || down {
                let cur = rows
                    .iter()
                    .position(|r| Some(&r.id) == self.selected.as_ref());
                let next = match (cur, up) {
                    (None, _) => 0,
                    (Some(c), true) => c.saturating_sub(1),
                    (Some(c), false) => (c + 1).min(rows.len() - 1),
                };
                let id = rows[next].id.clone();
                self.select(&id);
            }
        }
    }

    fn toggle_pause(&mut self) {
        if self.paused.is_some() {
            self.paused = None;
            return;
        }
        let Some(id) = self.selected.clone() else {
            return;
        };
        let Some(i) = self.fleet.find(&id) else {
            return;
        };
        let s = self.fleet.hosts[i].state.read();
        let Some(latest) = s.latest.clone() else {
            return;
        };
        self.pause_seq += 1;
        self.paused = Some(Paused {
            host_id: id,
            detail: s.detail.clone(),
            history: s.history.iter().cloned().collect(),
            latest,
            // Distinct from any live revision so cached traces rebuild.
            revision: u64::MAX - self.pause_seq,
            at: Instant::now(),
        });
    }

    /// Update each host's attention watch, build its row, and find when the
    /// display next changes on its own.
    fn scan_hosts(&mut self, now: Instant) -> (Vec<HostRow>, Option<Duration>) {
        let mut rows = Vec::with_capacity(self.fleet.hosts.len());
        let mut next: Option<Duration> = None;
        let mut soon = |d: Duration| next = Some(next.map_or(d, |n: Duration| n.min(d)));
        for (i, h) in self.fleet.hosts.iter().enumerate() {
            let s = h.state.read();
            let watch = self.watches.entry(h.id.clone()).or_default();
            let gap = s.stale_after().as_millis() as u64;
            watch.update(s.revision, &s.history, s.total_mem(), gap);
            rows.push(HostRow::from_state(i, &s, now, Some(watch)));
            if let Some(d) = s.next_freshness_change(now) {
                soon(d);
            }
            // Ages on stale and offline hosts tick over coarsely.
            match s.freshness(now) {
                Freshness::Stale(_) | Freshness::Waiting(_) => soon(Duration::from_secs(5)),
                Freshness::Down if s.last_seen.is_some() => soon(Duration::from_secs(10)),
                _ => {}
            }
            if let Some(a) = &s.action {
                let left = Duration::from_secs(8).saturating_sub(a.at.elapsed());
                if !left.is_zero() {
                    soon(left);
                }
            }
        }
        if self.watches.len() > self.fleet.hosts.len() {
            let ids: Vec<&str> = self.fleet.hosts.iter().map(|h| h.id.as_str()).collect();
            self.watches.retain(|k, _| ids.contains(&k.as_str()));
        }
        for parent in &self.fleet.hosts {
            let state = parent.state.read();
            for id in &state.entry.linked_guests {
                if let Some(child) = rows.iter_mut().find(|r| r.id == *id && r.id != parent.id) {
                    let kind = crate::fleet::guest_kind(&child.tags, &child.id).unwrap_or("Guest");
                    child.parent = Some((state.display().to_owned(), parent.id.clone(), kind));
                }
            }
        }
        (rows, next)
    }

    /// The fleet's name plate: brand, how many hosts are live, what needs
    /// attention, and the switch to the fleet table. It heads the docked
    /// matrix; without the dock it runs across the window and also holds the
    /// host list as a popup.
    fn fleet_bar(
        &mut self,
        ui: &mut Ui,
        all: &[HostRow],
        shown: &[HostRow],
        issues: &[(usize, String, Finding)],
        docked: bool,
    ) {
        let t = tokens();
        let rect = bar_rect(ui);
        let mut select: Option<String> = None;
        let mut right = bar_side(ui, "fleet-right", rect, true);
        if self.fleet_mode {
            self.global_controls(&mut right);
        }
        let label = if self.fleet_mode { "Hosts" } else { "Fleet" };
        if right
            .add(egui::Button::new(label).selected(self.fleet_mode))
            .on_hover_text("Switch between one host and the whole fleet (F1)")
            .clicked()
        {
            self.fleet_mode = !self.fleet_mode;
        }
        let room = Rect::from_min_max(
            rect.min,
            Pos2::new(right.min_rect().left() - 4.0, rect.bottom()),
        );
        let mut left = bar_side(ui, "fleet-left", room, false);
        let ui = &mut left;
        ui.label(RichText::new("flanager").size(13.5).color(t.text));
        let count = |status: &[Status]| all.iter().filter(|r| status.contains(&r.status)).count();
        let live = count(&[Status::Live]);
        let stale = count(&[Status::Stale]);
        let down = count(&[Status::Offline, Status::Failed]);
        let color = if live == all.len() { t.ok } else { t.text2 };
        pill(ui, &format!("{live}/{}", all.len()), color).on_hover_text(format!(
            "{} hosts: {live} live, {stale} stale, {down} offline",
            all.len()
        ));
        if !issues.is_empty() {
            let worst = issues
                .iter()
                .map(|i| i.2.severity)
                .max()
                .unwrap_or(Severity::Warn);
            let n = issues.len();
            let resp = pill(ui, &format!("! {n}"), severity_color(worst)).on_hover_text(format!(
                "{n} {} attention",
                if n == 1 { "host needs" } else { "hosts need" }
            ));
            egui::Popup::menu(&resp).width(380.0).show(|ui| {
                if let Some(i) = fleet_table::issues_list(ui, issues) {
                    select = Some(self.fleet.hosts[i].id.clone());
                    ui.close();
                }
            });
        }
        if !docked && !self.fleet_mode {
            let name = self
                .selected
                .as_ref()
                .and_then(|id| all.iter().find(|r| &r.id == id))
                .map_or("Hosts".to_string(), |r| r.name.clone());
            let resp = ui.add(egui::Button::new(format!("Host: {name}")).truncate());
            egui::Popup::menu(&resp)
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                .width(320.0)
                .show(|ui| {
                    sidebar::filter_bar(
                        ui,
                        "host-filter-popup",
                        &mut self.host_filter,
                        &mut self.tag,
                        &self.tags,
                        false,
                        300.0,
                    );
                    ui.add_space(4.0);
                    let h =
                        (shown.len() as f32 * sidebar::ROW_H + sidebar::HEAD_H + 26.0).min(460.0);
                    ui.allocate_ui(Vec2::new(320.0, h), |ui| {
                        if let Some(id) =
                            sidebar::host_list(ui, shown, self.selected.as_deref(), false)
                        {
                            select = Some(id);
                            ui.close();
                        }
                    });
                });
        }
        if let Some(id) = select {
            self.select(&id);
            self.fleet_mode = false;
        }
    }

    /// Updates, the colour theme and the shortcuts, laid out from the right.
    fn global_controls(&mut self, ui: &mut Ui) {
        let t = tokens();
        let resp = ui.button("?").on_hover_text("Keyboard shortcuts");
        egui::Popup::menu(&resp).show(|ui| {
            egui::Grid::new("shortcuts")
                .num_columns(2)
                .spacing([18.0, 6.0])
                .show(ui, |ui| {
                    for (k, v) in [
                        ("F1", "One host / the whole fleet"),
                        ("/", "Search processes (filter hosts in Fleet)"),
                        ("Ctrl", "Hold to freeze processes, release to unfreeze"),
                        ("Space", "Pause or resume the selected host"),
                        ("Up / Down", "Next host, after clicking the list"),
                        ("Esc", "Close the process inspector"),
                    ] {
                        ui.label(RichText::new(k).font(mono_font(12.0)).color(t.text));
                        ui.label(dim(v));
                        ui.end_row();
                    }
                });
        });
        let other = match self.theme {
            Theme::Dark => Theme::Light,
            Theme::Light => Theme::Dark,
        };
        if crate::widgets::theme_button(ui, other == Theme::Light).clicked() {
            self.theme = other;
            theme::apply(ui.ctx(), other);
        }
        let update = match self.updates.available(&self.fleet) {
            Some(v) => RichText::new(format!("Update to {v}")).color(t.accent),
            None => RichText::new("Updates"),
        };
        if ui.button(update).clicked() {
            self.updates.open = true;
        }
    }

    /// The workspace's one bar: the selected host and its tabs at the left;
    /// the span of the traces, Pause, the agent and the global controls at
    /// the right. What does not fit is left out, the tabs last.
    fn host_bar(&mut self, ui: &mut Ui, row: Option<&HostRow>) {
        let t = tokens();
        let rect = bar_rect(ui);
        let mut right = bar_side(ui, "host-right", rect, true);
        self.global_controls(&mut right);
        let room = |right: &Ui| {
            Rect::from_min_max(
                rect.min,
                Pos2::new(right.min_rect().left() - 6.0, rect.bottom()),
            )
        };
        let (Some(id), Some(row)) = (self.selected.clone(), row) else {
            bar_side(ui, "host-left", room(&right), false).label(dim("No hosts configured"));
            return;
        };
        let Some(idx) = self.fleet.find(&id) else {
            return;
        };
        let handle = self.fleet.hosts[idx].state.clone();
        let mut nav: Vec<Nav> = Vec::new();
        {
            let s = handle.read();
            let paused = self.paused.as_ref().filter(|p| p.host_id == id);
            let paused_at = paused.map(|p| p.at);
            let detail = match paused {
                Some(p) => p.detail.as_deref(),
                None => s.detail.as_deref(),
            };
            let latest = paused.map(|p| &p.latest).or(s.latest.as_ref());

            if s.info.is_some() || s.is_local {
                agent_menu(&mut right, &s, &mut nav);
            }
            let (label, tip) = match paused_at {
                Some(at) => (
                    format!("Resume · {}", ufmt::duration(at.elapsed().as_secs())),
                    "Paused: show live data again (Space)",
                ),
                None => ("Pause".into(), "Freeze this host's readings (Space)"),
            };
            let button = if paused_at.is_some() {
                egui::Button::new(RichText::new(label).color(t.warn))
                    .stroke(Stroke::new(1.0_f32, t.warn.gamma_multiply(0.6)))
            } else {
                egui::Button::new(label)
            };
            if right
                .add_enabled(s.latest.is_some() || paused_at.is_some(), button)
                .on_hover_text(tip)
                .clicked()
            {
                nav.push(Nav::TogglePause);
            }
            if self.tab == Tab::Overview && latest.is_some() {
                const SPANS: [overview::Span; 3] = [
                    overview::Span::Min1,
                    overview::Span::Min5,
                    overview::Span::All,
                ];
                let at = SPANS.iter().position(|x| *x == self.overview.span);
                if let Some(i) = segmented(&mut right, &["1m", "5m", "All"], at.unwrap_or(1)) {
                    self.overview.span = SPANS[i];
                }
            }

            let room = room(&right);
            let mut left = bar_side(ui, "host-left", room, false);
            let ui = &mut left;
            let width = room.width() - 16.0;
            let (g, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
            paint_status(ui.painter(), g.center(), row.status);
            // Tabs come first: counts, the uptime and then the end of the
            // name make way for them.
            let counts = width >= 640.0;
            let tabs = if counts { 400.0 } else { 330.0 };
            let live = row.fresh == Freshness::Live;
            host_name(
                ui,
                &s,
                row,
                latest.filter(|_| live),
                (width - tabs - 40.0).clamp(48.0, 240.0),
                self.tab == Tab::Hardware,
                &mut nav,
            );
            let (state, color) = match latest {
                Some(l) if live => (
                    format!("up {}", ufmt::duration_short(l.uptime_secs)),
                    t.muted,
                ),
                _ => row.state_text(),
            };
            if ui.available_width() >= tabs + 90.0 {
                ui.label(RichText::new(state).size(11.5).color(color));
            }
            let (line, _) = ui.allocate_exact_size(Vec2::new(1.0, 14.0), Sense::hover());
            ui.painter().vline(
                line.center().x,
                line.y_range(),
                Stroke::new(1.0_f32, t.separator),
            );
            let count = |n: Option<usize>| n.filter(|_| counts).map(|n| n.to_string());
            let labels = [
                ("Overview", None),
                ("Processes", count(detail.map(|d| d.processes.len()))),
                ("Hardware", None),
                (
                    "Containers",
                    count(detail.map(|d| d.containers.len()).filter(|n| *n > 0)),
                ),
            ];
            let sel = TABS.iter().position(|x| *x == self.tab).unwrap_or(0);
            if let Some(i) = tab_strip(ui, &labels, sel, BAR_H) {
                nav.push(Nav::Tab(TABS[i]));
            }
            if let Some(a) = &s.action
                && a.at.elapsed() < Duration::from_secs(8)
                && ui.available_width() > 60.0
            {
                let color = if a.ok { t.ok } else { t.bad };
                ui.add(
                    egui::Label::new(RichText::new(&a.message).size(12.0).color(color)).truncate(),
                )
                .on_hover_text(&a.message);
            }
        }
        self.apply_nav(idx, &id, nav);
    }

    fn apply_nav(&mut self, idx: usize, id: &str, nav: Vec<Nav>) {
        for n in nav {
            match n {
                Nav::Select(g) => self.select(&g),
                Nav::Tab(tab) => self.tab = tab,
                Nav::TogglePause => self.toggle_pause(),
                Nav::Reconnect => self.fleet.hosts[idx].send(HostCommand::Reconnect),
                Nav::Kill(k) => self.pending_kill = Some(k),
                Nav::RestartAgent(name) => {
                    self.restart_agent = Some(RestartDialog::new(id.to_owned(), name));
                }
                Nav::Banner(b) => self.banner = Some(b),
            }
        }
    }

    fn banners(&mut self, ui: &mut Ui) {
        let t = tokens();
        let mut msgs: Vec<(Option<usize>, String)> = self
            .fleet
            .config_messages
            .iter()
            .cloned()
            .enumerate()
            .map(|(i, m)| (Some(i), m))
            .collect();
        if let Some(b) = &self.banner {
            msgs.push((None, b.clone()));
        }
        let mut dismiss: Option<Option<usize>> = None;
        ui.spacing_mut().item_spacing.y = 0.0;
        for (key, m) in msgs {
            crate::widgets::hairline(ui);
            let frame = egui::Frame::new()
                .fill(t.warn.gamma_multiply(0.08))
                .inner_margin(egui::Margin {
                    left: 12,
                    right: 6,
                    top: 3,
                    bottom: 3,
                });
            let r = frame.show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(egui::Button::new("×").frame(false))
                            .on_hover_text("Dismiss")
                            .clicked()
                        {
                            dismiss = Some(key);
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.add(egui::Label::new(RichText::new(&m).color(t.text2)).wrap());
                        });
                    });
                });
            });
            ui.painter().vline(
                r.response.rect.left() + 1.0,
                r.response.rect.y_range(),
                Stroke::new(2.0_f32, t.warn),
            );
        }
        match dismiss {
            Some(Some(i)) if i < self.fleet.config_messages.len() => {
                self.fleet.config_messages.remove(i);
            }
            Some(None) => self.banner = None,
            _ => {}
        }
    }

    /// The docked fleet matrix: name plate, filter, one line per host, and
    /// the fleet's totals pinned at the bottom.
    fn sidebar(
        &mut self,
        ui: &mut Ui,
        all: &[HostRow],
        shown: &[HostRow],
        issues: &[(usize, String, Finding)],
        selected_hidden: bool,
    ) {
        let t = tokens();
        ui.spacing_mut().item_spacing.y = 0.0;
        self.fleet_bar(ui, all, shown, issues, true);
        crate::widgets::hairline(ui);
        egui::TopBottomPanel::bottom("fleet-totals")
            .frame(egui::Frame::new())
            .exact_height(sidebar::FOOTER_H)
            .resizable(false)
            .show_separator_line(false)
            .show_inside(ui, |ui| sidebar::fleet_footer(ui, all));
        ui.add_space(5.0);
        let focus = std::mem::take(&mut self.focus_host_filter);
        let w = ui.available_width() - 12.0;
        ui.horizontal(|ui| {
            ui.add_space(6.0);
            sidebar::filter_bar(
                ui,
                "host-filter",
                &mut self.host_filter,
                &mut self.tag,
                &self.tags,
                focus,
                w,
            );
        });
        if selected_hidden {
            ui.horizontal(|ui| {
                ui.add_space(6.0);
                ui.label(
                    RichText::new("Selected host is filtered out")
                        .size(11.5)
                        .color(t.muted),
                );
                if crate::widgets::link_button(ui, "Clear").clicked() {
                    self.host_filter.clear();
                    self.tag = None;
                }
            });
        }
        ui.add_space(3.0);
        let scroll = self.host_list_focus;
        if let Some(id) = sidebar::host_list(ui, shown, self.selected.as_deref(), scroll) {
            self.select(&id);
            self.host_list_focus = true;
        }
    }

    fn detail_view(&mut self, ui: &mut Ui, row: Option<&HostRow>) {
        let (Some(id), Some(row)) = (self.selected.clone(), row) else {
            ui.centered_and_justified(|ui| ui.label(dim("No hosts configured")));
            return;
        };
        let Some(idx) = self.fleet.find(&id) else {
            return;
        };
        let handle = self.fleet.hosts[idx].state.clone();
        let mut nav: Vec<Nav> = Vec::new();
        {
            let s = handle.read();
            let paused = self.paused.as_ref().filter(|p| p.host_id == id);
            let detail: Option<Arc<HostDetail>> = match paused {
                Some(p) => p.detail.clone(),
                None => s.detail.clone(),
            };
            let (h0, h1): (&[HostSummary], &[HostSummary]) = match paused {
                Some(p) => (&p.history, &[]),
                None => s.history.as_slices(),
            };
            let latest = paused.map(|p| &p.latest).or(s.latest.as_ref());
            let revision = paused.map_or(s.revision, |p| p.revision);
            let live = row.fresh == Freshness::Live;

            // What is wrong with the host now; a paused view is not now.
            let found = if s.conn.is_live() && paused.is_none() {
                let watch = self.watches.get(&id);
                attention::findings(&s.conn, row.fresh, watch, detail.as_deref())
            } else {
                Vec::new()
            };
            if !s.conn.is_live() {
                if views::connection_block(ui, &s, self.tab == Tab::Hardware) {
                    nav.push(Nav::Reconnect);
                }
                ui.add_space(6.0);
            } else if let Some(target) = attention_strip(ui, &found) {
                follow(target, &mut self.procs, &mut nav);
            }

            let os = s.info.as_ref().map(|i| i.os_kind);
            let host_ctx = HostCtx {
                os,
                has_gpu: latest.is_some_and(|l| l.gpu_max_pct.is_some()),
                inspect: if !s.supports_inspection() {
                    Err("Requires flanager-agent 0.1 or newer")
                } else if paused.is_some() || !live {
                    Err("Resume live data to inspect processes")
                } else {
                    Ok(())
                },
                actions: if !s.allow_actions {
                    Err("This agent is read-only (allow_actions = false)")
                } else if paused.is_some() {
                    Err("Resume live data (Space) to act on processes")
                } else if !live {
                    Err("The host's data is not current")
                } else {
                    Ok(())
                },
            };
            let mut action: Option<ProcAction> = None;
            let nothing_yet = latest.is_none() && detail.is_none() && s.info.is_none();
            match self.tab {
                // The connection block already says everything there is.
                _ if nothing_yet && !s.conn.is_live() => {}
                Tab::Overview => {
                    let inp = overview::Input {
                        host_id: &id,
                        revision,
                        paused: paused.is_some(),
                        history: (h0, h1),
                        latest,
                        detail: detail.as_ref(),
                        info: s.info.as_ref(),
                        mem_total: s.total_mem(),
                        gap_ms: s.stale_after().as_millis() as u64,
                        live,
                        ram_level: row.ram_level,
                        gpu_mem_level: row.gpu_mem_level,
                        alerts: &found,
                        host: &host_ctx,
                    };
                    match overview::show(ui, &mut self.overview, &inp) {
                        Some(OverviewAction::OpenProcess {
                            pid,
                            start_time_unix,
                            sort,
                        }) => {
                            if let Some(d) = &detail {
                                self.procs.reveal((pid, start_time_unix), sort, d);
                            }
                            nav.push(Nav::Tab(Tab::Processes));
                        }
                        Some(OverviewAction::AllProcesses { sort }) => {
                            procs_sorted(&mut self.procs, sort, &mut nav);
                        }
                        Some(OverviewAction::Hardware) => nav.push(Nav::Tab(Tab::Hardware)),
                        Some(OverviewAction::Follow(target)) => {
                            follow(target, &mut self.procs, &mut nav);
                        }
                        Some(OverviewAction::Proc(a)) => {
                            // The report of an inspection is shown with the
                            // process, in Processes.
                            if let (ProcAction::Inspect(key), Some(d)) = (&a, &detail) {
                                self.procs.reveal(*key, self.overview.top.sort_col(), d);
                                nav.push(Nav::Tab(Tab::Processes));
                            }
                            action = Some(a);
                        }
                        None => {}
                    }
                }
                Tab::Processes => match &detail {
                    Some(displayed) => {
                        let d = &self.procs.freeze.display(displayed);
                        let shown = self.procs.rows(d).len();
                        let focus = std::mem::take(&mut self.focus_search);
                        processes::toolbar(ui, &mut self.procs, shown, d, focus, &host_ctx);
                        if self.procs.selected.is_some() {
                            egui::TopBottomPanel::bottom("inspector")
                                .frame(egui::Frame::new())
                                .resizable(false)
                                .show_separator_line(false)
                                .show_inside(ui, |ui| {
                                    if let Some(a) = processes::inspector(
                                        ui,
                                        &mut self.procs,
                                        d,
                                        s.detail.as_deref().unwrap_or(displayed),
                                        &host_ctx,
                                    ) {
                                        action = Some(a);
                                    }
                                });
                        }
                        if let Some(a) = processes::table(ui, &mut self.procs, d, &host_ctx) {
                            action = Some(a);
                        }
                    }
                    None => empty_state(ui, &s, "Process data"),
                },
                Tab::Hardware => {
                    views::hardware_tab(ui, &s, latest, detail.as_deref(), &mut self.hardware)
                }
                Tab::Containers => match &detail {
                    Some(d) => {
                        if let Some((cid, name)) =
                            views::containers_tab(ui, d, &mut self.containers)
                        {
                            action = Some(ProcAction::FilterContainer { id: cid, name });
                        }
                    }
                    None => empty_state(ui, &s, "Container data"),
                },
            }

            match action {
                Some(ProcAction::Inspect(key)) => {
                    self.procs.inspect(key, &self.fleet.hosts[idx]);
                }
                Some(ProcAction::Kill {
                    pid,
                    start_time_unix,
                    name,
                    user,
                    cmdline,
                    force,
                }) => nav.push(Nav::Kill(KillRequest {
                    host_id: id.clone(),
                    host_name: s.display().to_string(),
                    is_local: s.is_local,
                    pid,
                    start_time_unix,
                    name,
                    user,
                    cmdline,
                    force,
                    windows: os == Some(OsKind::Windows),
                })),
                Some(ProcAction::FilterContainer { id: cid, name }) => {
                    self.procs.container = Some((cid, name));
                    self.procs.ctx = processes::CtxFilter::All;
                    nav.push(Nav::Tab(Tab::Processes));
                }
                Some(ProcAction::JumpWsl { distro }) => {
                    let linked: Vec<_> = s
                        .entry
                        .linked_guests
                        .iter()
                        .filter(|id| {
                            self.fleet
                                .config
                                .hosts
                                .iter()
                                .find(|h| h.id == **id)
                                .is_some_and(|h| {
                                    matches!(
                                        crate::fleet::guest_kind(&h.tags, &h.id),
                                        Some("WSL") | None
                                    )
                                })
                        })
                        .cloned()
                        .collect();
                    let target = match &distro {
                        Some(d) => linked
                            .iter()
                            .find(|g| g.contains(&d.to_lowercase()))
                            .or(linked.first())
                            .cloned(),
                        None => linked.first().cloned(),
                    };
                    match target {
                        Some(g) if self.fleet.find(&g).is_some() => nav.push(Nav::Select(g)),
                        _ => nav.push(Nav::Banner(
                            "No linked WSL agent for this host. Add `linked_guests = [\"<guest-host-id>\"]` \
                             to its [[hosts]] entry and run flanager-agent inside the distro to see its processes."
                                .into(),
                        )),
                    }
                }
                None => {}
            }
        }
        self.apply_nav(idx, &id, nav);
    }

    fn kill_dialog(&mut self, ctx: &egui::Context) {
        let t = tokens();
        let Some(req) = &self.pending_kill else {
            return;
        };
        // Check again now: the host, its permissions and the process itself.
        let problem: Option<&str> = match self.fleet.find(&req.host_id) {
            None => Some("The host is no longer configured."),
            Some(i) => {
                let s = self.fleet.hosts[i].state.read();
                kill_problem(
                    req,
                    &s,
                    self.paused
                        .as_ref()
                        .is_some_and(|p| p.host_id == req.host_id),
                    Instant::now(),
                )
            }
        };
        let mut confirm = false;
        let mut cancel = false;
        let resp = egui::Modal::new(egui::Id::new("kill-confirm")).show(ctx, |ui| {
            ui.set_width(460.0);
            let verb = if req.windows {
                "Force kill (TerminateProcess)"
            } else if req.force {
                "Force kill (SIGKILL)"
            } else {
                "Terminate (SIGTERM)"
            };
            ui.label(RichText::new(format!("{verb}?")).size(17.0).color(t.text));
            ui.add_space(8.0);
            egui::Grid::new("kill-facts")
                .num_columns(2)
                .spacing([14.0, 4.0])
                .show(ui, |ui| {
                    crate::widgets::kv(ui, "Process", RichText::new(&req.name).color(t.text));
                    crate::widgets::kv(
                        ui,
                        "PID",
                        RichText::new(req.pid.to_string()).font(mono_font(12.5)),
                    );
                    crate::widgets::kv(ui, "Host", req.host_name.as_str());
                    crate::widgets::kv(
                        ui,
                        if req.is_local {
                            "Local ID"
                        } else {
                            "Remote ID"
                        },
                        req.host_id.as_str(),
                    );
                    if let Some(u) = &req.user {
                        crate::widgets::kv(ui, "User", u.as_str());
                    }
                });
            if !req.cmdline.is_empty() {
                ui.add_space(6.0);
                egui::Frame::new()
                    .fill(t.inset)
                    .corner_radius(3)
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        let mut cmd = req.cmdline.clone();
                        if cmd.len() > 400 {
                            let cut = (0..=400)
                                .rev()
                                .find(|i| cmd.is_char_boundary(*i))
                                .unwrap_or(0);
                            cmd.truncate(cut);
                            cmd.push('…');
                        }
                        ui.add(
                            egui::Label::new(
                                RichText::new(cmd).font(mono_font(11.5)).color(t.text2),
                            )
                            .wrap(),
                        );
                    });
            }
            ui.add_space(6.0);
            match problem {
                Some(p) => {
                    ui.label(RichText::new(p).color(t.bad));
                }
                None => {
                    if req.force {
                        ui.label(
                            RichText::new(
                                "No chance to save changes or clean up. Unsaved work may be lost.",
                            )
                            .color(t.warn),
                        );
                    }
                    ui.label(dim(
                        "The agent checks the process start time before sending the request.",
                    ));
                }
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                let cancel_btn = ui.button("Cancel");
                if !ui.memory(|m| m.focused().is_some()) {
                    cancel_btn.request_focus();
                }
                if cancel_btn.clicked() {
                    cancel = true;
                }
                let danger = egui::Button::new(RichText::new(verb).color(egui::Color32::WHITE))
                    .fill(t.danger_fill);
                if ui.add_enabled(problem.is_none(), danger).clicked() {
                    confirm = true;
                }
            });
        });
        if resp.should_close() {
            cancel = true;
        }
        if confirm {
            if let Some(i) = self.fleet.find(&req.host_id) {
                self.fleet.hosts[i].send(HostCommand::Kill {
                    pid: req.pid,
                    start_time_unix: req.start_time_unix,
                    force: req.force,
                });
            }
            self.pending_kill = None;
        } else if cancel {
            self.pending_kill = None;
        }
    }
}

/// Open the Processes tab sorted by `sort`, largest first.
fn procs_sorted(procs: &mut ProcView, sort: ProcCol, nav: &mut Vec<Nav>) {
    if procs.sort != sort {
        procs.sort = sort;
        procs.desc = true;
    }
    nav.push(Nav::Tab(Tab::Processes));
}

/// Where a finding leads.
fn follow(target: Target, procs: &mut ProcView, nav: &mut Vec<Nav>) {
    match target {
        Target::Cpu => procs_sorted(procs, ProcCol::Cpu, nav),
        Target::Ram => procs_sorted(procs, ProcCol::Ram, nav),
        Target::Gpu => procs_sorted(procs, ProcCol::Gpu, nav),
        Target::GpuMem => procs_sorted(procs, ProcCol::Vram, nav),
        Target::Storage => nav.push(Nav::Tab(Tab::Hardware)),
        Target::Connection => {}
    }
}

/// Room for a bar across the available width.
fn bar_rect(ui: &mut Ui) -> Rect {
    ui.allocate_exact_size(Vec2::new(ui.available_width(), BAR_H), Sense::hover())
        .0
}

/// One side of a bar: its widgets run from the left edge of `rect`, or from
/// the right one, centred on its height. What does not fit is cut off.
fn bar_side(ui: &mut Ui, id: &str, rect: Rect, from_right: bool) -> Ui {
    let rect = rect.shrink2(Vec2::new(8.0, 0.0));
    let layout = if from_right {
        egui::Layout::right_to_left(egui::Align::Center)
    } else {
        egui::Layout::left_to_right(egui::Align::Center)
    };
    let mut side = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(id)
            .max_rect(rect)
            .layout(layout),
    );
    side.set_clip_rect(rect.expand2(Vec2::new(1.0, 0.0)).intersect(ui.clip_rect()));
    side
}

/// The host's name, at most `max_width` wide. It opens what the bar has no
/// room for: state, system, where it is connected, and its linked guests.
fn host_name(
    ui: &mut Ui,
    s: &HostState,
    row: &HostRow,
    live: Option<&HostSummary>,
    max_width: f32,
    hide_addresses: bool,
    nav: &mut Vec<Nav>,
) {
    let t = tokens();
    let mut job = egui::text::LayoutJob::single_section(
        s.display().to_owned(),
        egui::TextFormat::simple(egui::FontId::proportional(13.5), t.text),
    );
    job.wrap = egui::text::TextWrapping {
        max_width,
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    let galley = ui.painter().layout_job(job);
    let size = Vec2::new(galley.size().x + 18.0, BAR_H - 8.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, s.display()));
    let p = ui.painter();
    if resp.hovered() {
        p.rect_filled(rect, 2, t.hover);
    }
    let y = rect.center().y - galley.size().y / 2.0;
    p.galley(Pos2::new(rect.left() + 3.0, y), galley, t.text);
    crate::widgets::paint_sort_arrow(
        p,
        Pos2::new(rect.right() - 7.0, rect.center().y + 0.5),
        true,
        t.muted,
    );
    egui::Popup::menu(&resp).show(|ui| {
        ui.set_min_width(190.0);
        let (state, color) = row.state_text();
        ui.label(RichText::new(state).color(color));
        if let Some(i) = &s.info {
            ui.label(dim(&i.os_version));
        }
        if let Some(l) = live {
            ui.label(dim(format!("Up {}", ufmt::duration(l.uptime_secs))));
        }
        if !hide_addresses {
            match (&s.conn, &s.last_error) {
                (ConnState::Online { endpoint }, _) => {
                    ui.label(dim(format!("Connected to {endpoint}")));
                }
                (_, Some(e)) => {
                    ui.set_max_width(360.0);
                    ui.add(egui::Label::new(dim(e)).wrap());
                }
                _ => {}
            }
        }
        if let Some((name, id, kind)) = &row.parent {
            ui.separator();
            if ui.button(format!("{kind} on {name}")).clicked() {
                nav.push(Nav::Select(id.clone()));
            }
        }
        if !s.entry.linked_guests.is_empty() {
            ui.separator();
            ui.label(dim("Linked guests"));
            for g in &s.entry.linked_guests {
                if ui.button(g).clicked() {
                    nav.push(Nav::Select(g.clone()));
                }
            }
        }
    });
}

/// The agent's version, what it allows, and restarting it.
fn agent_menu(ui: &mut Ui, s: &HostState, nav: &mut Vec<Nav>) {
    let t = tokens();
    // The bar is laid out from the right, so this comes after the button.
    let (mode, color, tip) = if s.allow_actions {
        ("RW", t.write, "Read-write: this agent can end processes")
    } else {
        (
            "R",
            t.ok,
            "Read-only: this agent does not accept process actions",
        )
    };
    crate::widgets::pill(ui, mode, color).on_hover_text(tip);
    let button = ui.button("Agent");
    egui::Popup::menu(&button).show(|ui| {
        let version: String = match &s.info {
            Some(i) if !s.is_local => i.agent_version.chars().take(40).collect(),
            _ => "in this program".into(),
        };
        ui.label(dim(format!("Version {version}")));
        let link = if s.is_local {
            "Link local"
        } else {
            "Link mTLS 1.3"
        };
        ui.label(dim(link));
        let (text, tip) = if s.allow_actions {
            ("Actions enabled", "This agent can end processes")
        } else {
            ("Read-only", "This agent does not accept process actions")
        };
        ui.label(dim(text)).on_hover_text(tip);
        let Some(info) = s.info.as_ref().filter(|_| !s.is_local) else {
            return;
        };
        let problem = if !s.conn.is_live() {
            Some("The host is not connected.".to_string())
        } else {
            match &info.restart {
                None => Some("This agent is too old to be restarted from here.".into()),
                Some(r) => r.blocked.as_ref().map(|why| {
                    format!(
                        "Not possible: {}",
                        why.chars().take(300).collect::<String>()
                    )
                }),
            }
        };
        let restart = ui.add_enabled(problem.is_none(), egui::Button::new("Restart agent…"));
        if restart.clicked() {
            nav.push(Nav::RestartAgent(s.display().to_owned()));
        }
        match problem {
            Some(why) => restart.on_disabled_hover_text(why),
            None => restart.on_hover_text("Apply changes made in its agent.toml"),
        };
    });
}

/// One line of findings for the selected host. Returns the clicked target.
fn attention_strip(ui: &mut Ui, found: &[Finding]) -> Option<Target> {
    let t = tokens();
    let first = found.first()?;
    let mut clicked = None;
    let color = severity_color(first.severity);
    let frame = egui::Frame::new()
        .fill(color.gamma_multiply(0.08))
        .stroke(Stroke::new(1.0_f32, t.separator))
        .inner_margin(egui::Margin {
            left: 10,
            right: 8,
            top: 2,
            bottom: 2,
        });
    let r = frame.show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for (i, f) in found.iter().take(3).enumerate() {
                if i > 0 {
                    ui.label(dim("·"));
                }
                let r = ui
                    .add(
                        egui::Label::new(RichText::new(&f.text).color(severity_color(f.severity)))
                            .sense(Sense::click()),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                if r.clicked() {
                    clicked = Some(f.target);
                }
            }
            if found.len() > 3 {
                ui.label(dim(format!("+{} more", found.len() - 3)));
            }
        });
    });
    ui.painter().vline(
        r.response.rect.left() + 1.0,
        r.response.rect.y_range(),
        Stroke::new(2.0_f32, color),
    );
    ui.add_space(4.0);
    clicked
}

fn empty_state(ui: &mut Ui, s: &HostState, what: &str) {
    ui.add_space(16.0);
    let text = if s.conn.is_live() {
        format!("{what} appears with the next detailed sample.")
    } else {
        format!("{what} appears once the host is connected.")
    };
    ui.label(dim(text));
}

impl eframe::App for FlanagerApp {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        self.perf.inject(raw_input);
    }

    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let slept = self.pace_frames(ctx);
        let started = Instant::now();
        self.update_inner(ctx);
        if self.perf.enabled() {
            self.perf
                .frame(ctx, started.elapsed(), slept, frame.info().cpu_usage);
        }
    }

    fn on_exit(&mut self) {
        self.fleet.shutdown();
    }
}

impl FlanagerApp {
    /// Input repaints at once, so moving the mouse over the window redraws at
    /// the monitor's refresh rate (144 Hz and more), each frame laying out
    /// the whole UI. A monitoring view gains nothing from that: frames are
    /// capped at `max_fps` while scrolling, dragging or typing, and at half
    /// that while the pointer only moves, where the only change is a hover
    /// highlight. Waiting here costs no CPU; input that arrives meanwhile is
    /// handled in the next frame.
    fn pace_frames(&mut self, ctx: &egui::Context) -> Duration {
        let fps = self.fleet.config.ui.max_fps.max(1) as f64;
        let fps = if hover_only(ctx) { fps / 2.0 } else { fps };
        let min = Duration::from_secs_f64(1.0 / fps);
        let mut slept = Duration::ZERO;
        if let Some(prev) = self.last_frame {
            let since = prev.elapsed();
            if since < min {
                slept = min - since;
                std::thread::sleep(slept);
            }
        }
        self.last_frame = Some(Instant::now());
        slept
    }

    fn update_inner(&mut self, ctx: &egui::Context) {
        if !self.first_frame_logged {
            self.first_frame_logged = true;
            if let Some(t) = crate::STARTED.get() {
                tracing::info!("first frame after {} ms", t.elapsed().as_millis());
            }
        }
        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        self.repaint.set_hidden(minimized);

        if self.fleet.poll_reload() {
            self.pending_kill = None;
            self.updates.configure(&self.fleet.config.updates);
            self.paused = None;
            self.tags = self.fleet.config.all_tags();
            self.hardware.clear();
            self.procs.reset_for_host();
            if self.fleet.config.ui.theme != self.theme {
                self.theme = self.fleet.config.ui.theme;
                theme::apply(ctx, self.theme);
            }
        }
        // Keep the selection valid across reloads.
        if self
            .selected
            .as_ref()
            .is_none_or(|s| self.fleet.find(s).is_none())
        {
            self.selected = self.fleet.hosts.first().map(|h| h.id.clone());
            self.paused = None;
        }
        if self
            .paused
            .as_ref()
            .is_some_and(|p| Some(&p.host_id) != self.selected.as_ref())
        {
            self.paused = None;
        }

        let now = Instant::now();
        let (mut all, next_change) = self.scan_hosts(now);
        if self.tab == Tab::Hardware && !self.fleet_mode {
            for row in &mut all {
                row.endpoint = None;
                row.error = None;
            }
        }
        if let Some(d) = next_change
            && !minimized
        {
            ctx.request_repaint_after(d + Duration::from_millis(30));
        }
        let mut shown: Vec<HostRow> = all
            .iter()
            .filter(|r| self.matches_filter(r))
            .cloned()
            .collect();
        fleet_table::group_guests(&mut shown);
        // One reason per host, warnings and worse; detail-only findings
        // (mounts) stay with the selected host's strip.
        let issues: Vec<(usize, String, Finding)> = all
            .iter()
            .filter_map(|r| {
                let f = attention::findings(&r.conn, r.fresh, self.watches.get(&r.id), None)
                    .into_iter()
                    .next()?;
                (f.severity >= Severity::Warn).then(|| (r.idx, r.name.clone(), f))
            })
            .collect();

        self.handle_keys(ctx, &shown);
        self.procs
            .freeze
            .update(ctx.input(|i| i.focused && i.modifiers.ctrl));
        if ctx.input(|i| i.pointer.any_pressed()) {
            // Any click outside the host list drops its keyboard focus; a
            // click on a host sets it again below.
            self.host_list_focus = false;
        }
        self.fleet.sync_subscription(if self.fleet_mode {
            None
        } else {
            self.selected.as_deref()
        });

        let narrow = ctx.content_rect().width() < NARROW;
        let docked = !narrow && !self.fleet_mode;
        let t = tokens();
        let selected_row = self
            .selected
            .as_ref()
            .and_then(|id| all.iter().find(|r| &r.id == id))
            .cloned();
        // The matrix first: the bar then runs across the workspace only.
        if docked {
            let hidden = self.selected.is_some()
                && !shown.iter().any(|r| Some(&r.id) == self.selected.as_ref());
            egui::SidePanel::left("host-list")
                .resizable(true)
                .default_width(276.0)
                .width_range(244.0..=420.0)
                .frame(egui::Frame::new().fill(t.panel))
                .show(ctx, |ui| self.sidebar(ui, &all, &shown, &issues, hidden));
        }
        egui::TopBottomPanel::top("top-bar")
            .frame(egui::Frame::new().fill(t.raised))
            .show_separator_line(true)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                if !docked {
                    self.fleet_bar(ui, &all, &shown, &issues, false);
                }
                if !self.fleet_mode {
                    if !docked {
                        crate::widgets::hairline(ui);
                    }
                    self.host_bar(ui, selected_row.as_ref());
                }
                if !self.fleet.config_messages.is_empty() || self.banner.is_some() {
                    self.banners(ui);
                }
            });

        let content_frame = egui::Frame::new()
            .fill(t.bg)
            .inner_margin(egui::Margin::symmetric(8, 6));
        if self.fleet_mode {
            egui::CentralPanel::default()
                .frame(content_frame)
                .show(ctx, |ui| {
                    let mut sorted = shown.clone();
                    fleet_table::sort_fleet(&mut sorted, self.fleet_sort.0, self.fleet_sort.1);
                    ui.horizontal(|ui| {
                        let focus = std::mem::take(&mut self.focus_host_filter);
                        sidebar::filter_bar(
                            ui,
                            "fleet-filter",
                            &mut self.host_filter,
                            &mut self.tag,
                            &self.tags,
                            focus,
                            260.0,
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(dim(format!("{} of {} hosts", shown.len(), all.len())));
                        });
                    });
                    ui.add_space(4.0);
                    let mut pick = None;
                    let issues_h = if issues.is_empty() {
                        0.0
                    } else {
                        60.0 + 24.0 * issues.len() as f32
                    };
                    let table_h = (ui.available_height() - issues_h).max(120.0);
                    ui.allocate_ui(Vec2::new(ui.available_width(), table_h), |ui| {
                        pick = fleet_table::fleet_table(ui, &sorted, &mut self.fleet_sort);
                    });
                    if let Some(i) = fleet_table::issues_list(ui, &issues) {
                        pick = Some(i);
                    }
                    if let Some(i) = pick {
                        let id = self.fleet.hosts[i].id.clone();
                        self.select(&id);
                        self.fleet_mode = false;
                    }
                });
        } else {
            egui::CentralPanel::default()
                .frame(content_frame)
                .show(ctx, |ui| self.detail_view(ui, selected_row.as_ref()));
        }

        if self.fleet_mode || self.tab != Tab::Hardware {
            self.hardware.clear();
        }
        self.kill_dialog(ctx);
        if let Some(d) = &self.restart_agent
            && !d.show(ctx, &self.fleet, &self.repaint)
        {
            self.restart_agent = None;
        }
        if self.updates.dialog(ctx, &self.fleet) == Next::Restart && self.restart_for_update() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

/// True when this frame was triggered only by the pointer moving: no button
/// held, no scrolling (including a smooth scroll still settling), no keys.
fn hover_only(ctx: &egui::Context) -> bool {
    ctx.input(|i| {
        !i.events.is_empty()
            && !i.pointer.any_down()
            && i.smooth_scroll_delta == egui::Vec2::ZERO
            && i.raw_scroll_delta == egui::Vec2::ZERO
            && i.events.iter().all(|e| {
                matches!(
                    e,
                    egui::Event::PointerMoved(_)
                        | egui::Event::MouseMoved(_)
                        | egui::Event::PointerGone
                )
            })
    })
}
