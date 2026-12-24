//! Finding releases and installing them on this machine and on agents.
//!
//! All work runs on the fleet's runtime. The UI thread only reads the shared
//! state, and is woken when something in it changes.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText, Ui};
use parking_lot::Mutex;

use flanager_proto::AgentUpdate;
use flanager_proto::config::UpdatesConfig;
use flanager_update::fetch::{Source, write_signed};
use flanager_update::push::{Step, cache_dir, update_agent};
use flanager_update::{
    Component, Installed, Layout, SignedManifest, TRUSTED_KEYS, Version, current_version, elevate,
    now_unix,
};

use crate::fleet::Fleet;
use crate::repaint::Repainter;
use crate::theme::tokens;
use crate::ufmt;
use crate::widgets::{dim, link_button};

/// After the window is up, so a check never slows down startup.
const FIRST_CHECK: Duration = Duration::from_secs(5);
const CHECK_EVERY: Duration = Duration::from_secs(24 * 3600);
/// How often to see whether a check is due. Coarse: it wakes the CPU.
const CHECK_TICK: Duration = Duration::from_secs(900);

/// Progress of the desktop app's own update.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum Own {
    #[default]
    Idle,
    Downloading(u8),
    /// Waiting for the system's elevation prompt and the verification.
    Confirming,
    /// Prepared (Windows) or installed (Linux): the app must restart now.
    Restart,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Job {
    Queued,
    Running(Step),
    Done(Version),
    Failed(String),
    /// An earlier host failed, so this one was left alone.
    Skipped,
}

#[derive(Default)]
struct Shared {
    config: UpdatesConfig,
    checking: bool,
    checked_at: Option<Instant>,
    /// `None` before the first check and when nothing has been published.
    release: Option<Arc<SignedManifest>>,
    /// Where `release` came from.
    source: Source,
    error: Option<String>,
    own: Own,
    jobs: HashMap<String, Job>,
}

impl Shared {
    fn own_busy(&self) -> bool {
        matches!(
            self.own,
            Own::Downloading(_) | Own::Confirming | Own::Restart
        )
    }

    fn agents_busy(&self) -> bool {
        self.jobs
            .values()
            .any(|j| matches!(j, Job::Queued | Job::Running(_)))
    }
}

#[derive(Clone)]
struct Worker {
    shared: Arc<Mutex<Shared>>,
    repaint: Repainter,
}

impl Worker {
    fn set(&self, change: impl FnOnce(&mut Shared)) {
        change(&mut self.shared.lock());
        self.repaint.request();
    }

    async fn check(&self) {
        let config = {
            let mut s = self.shared.lock();
            if s.checking {
                return;
            }
            s.checking = true;
            s.config.source.clone()
        };
        self.repaint.request();
        let found = tokio::task::spawn_blocking(move || {
            let source = Source::parse(config.as_deref())?;
            let release = source.latest(TRUSTED_KEYS)?;
            Ok::<_, String>((source, release))
        })
        .await
        .unwrap_or_else(|e| Err(format!("internal error: {e}")));
        self.set(|s| {
            s.checking = false;
            s.checked_at = Some(Instant::now());
            match found {
                Ok((source, release)) => {
                    s.source = source;
                    s.release = release.map(Arc::new);
                    s.error = None;
                }
                Err(e) => {
                    tracing::warn!("update check: {e}");
                    s.error = Some(e);
                }
            }
        });
    }

    fn update_app(
        &self,
        source: &Source,
        release: &SignedManifest,
        installed: &[(Component, Installed)],
    ) -> Result<(), String> {
        let cache = cache_dir(&release.version)?;
        write_signed(&cache, release)?;
        let mut assets = Vec::new();
        for (component, i) in installed {
            if release.version <= i.version {
                continue;
            }
            assets.push(release.asset(*component, &i.target()).ok_or_else(|| {
                format!("release {} has no {} package", release.version, i.target())
            })?);
        }
        let total: u64 = assets.iter().map(|a| a.size).sum();
        let mut before = 0;
        let mut shown = 0;
        for a in assets {
            source.download(release, a, &cache, |n| {
                let percent = ((before + n) * 100 / total.max(1)).min(100) as u8;
                if percent != shown {
                    shown = percent;
                    self.set(|s| s.own = Own::Downloading(percent));
                }
            })?;
            before += a.size;
        }
        self.set(|s| s.own = Own::Confirming);
        elevate::install(&cache)
    }

    /// One at a time, stopping at the first failure: a bad release should
    /// not take down every machine.
    async fn update_agents(
        &self,
        source: Source,
        release: Arc<SignedManifest>,
        agents: Vec<flanager_proto::client::Target>,
    ) {
        let cache = cache_dir(&release.version);
        let mut failed = false;
        for agent in agents {
            let id = agent.host_id.clone();
            if failed {
                self.set(|s| drop(s.jobs.insert(id, Job::Skipped)));
                continue;
            }
            let result = match &cache {
                Err(e) => Err(e.clone()),
                Ok(cache) => {
                    let (me, host) = (self.clone(), id.clone());
                    let step = move |step| {
                        let next = Job::Running(step);
                        let mut s = me.shared.lock();
                        if s.jobs.get(&host) != Some(&next) {
                            s.jobs.insert(host.clone(), next);
                            drop(s);
                            me.repaint.request();
                        }
                    };
                    update_agent(&agent, &source, &release, cache, step).await
                }
            };
            let job = match result {
                Ok(()) => Job::Done(release.version.clone()),
                Err(e) => {
                    tracing::warn!("updating {id}: {e}");
                    failed = true;
                    Job::Failed(e)
                }
            };
            self.set(|s| drop(s.jobs.insert(id, job)));
        }
    }
}

/// What can be done about one agent's version.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Offer {
    Current,
    Ready,
    /// Why this agent cannot be updated from here.
    No(String),
}

fn offer(live: bool, version: &str, update: Option<&AgentUpdate>, release: &Version) -> Offer {
    if Version::parse(version).is_ok_and(|v| *release <= v) {
        return Offer::Current;
    }
    if !live {
        return Offer::No("Not connected".into());
    }
    match update {
        None => {
            Offer::No("Too old to update itself. Install the new package on it by hand once".into())
        }
        Some(u) => match &u.blocked {
            Some(why) => Offer::No(why.chars().take(300).collect()),
            None => Offer::Ready,
        },
    }
}

struct AgentRow {
    id: String,
    name: String,
    version: String,
    offer: Offer,
}

pub struct Updates {
    worker: Worker,
    rt: tokio::runtime::Handle,
    /// This program's package, if it was installed from one.
    app: Option<Installed>,
    /// Everything installed from a package on this machine.
    installed: Vec<(Component, Installed)>,
    /// Arguments that open this window again.
    args: Vec<String>,
    pub open: bool,
}

/// What the app has to do after drawing.
#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    Nothing,
    /// The update needs this process to end. See [`Updates::restart`].
    Restart,
}

impl Updates {
    pub fn new(fleet: &Fleet, repaint: Repainter, config_path: Option<PathBuf>) -> Self {
        let layout = Layout::system();
        let app = layout.running(Component::Desktop);
        let installed = Component::ALL
            .into_iter()
            .filter_map(|c| Some((c, layout.installed(c)?)))
            .collect();
        let shared = Shared {
            config: fleet.config.updates.clone(),
            ..Default::default()
        };
        let me = Self {
            worker: Worker {
                shared: Arc::new(Mutex::new(shared)),
                repaint,
            },
            rt: fleet.runtime(),
            app,
            installed,
            args: restart_args(config_path),
            open: false,
        };
        let worker = me.worker.clone();
        me.rt.spawn(async move {
            tokio::time::sleep(FIRST_CHECK).await;
            loop {
                let due = {
                    let s = worker.shared.lock();
                    s.config.check && s.checked_at.is_none_or(|t| t.elapsed() >= CHECK_EVERY)
                };
                if due {
                    worker.check().await;
                }
                tokio::time::sleep(CHECK_TICK).await;
            }
        });
        me
    }

    /// Follow a configuration reload.
    pub fn configure(&mut self, config: &UpdatesConfig) {
        let mut s = self.worker.shared.lock();
        if s.config == *config {
            return;
        }
        let moved = s.config.source != config.source;
        s.config = config.clone();
        if moved && !s.own_busy() && !s.agents_busy() {
            s.release = None;
            s.error = None;
            s.checked_at = None;
        }
        let check = moved && config.check;
        drop(s);
        if check {
            self.check();
        }
    }

    fn check(&self) {
        let worker = self.worker.clone();
        self.rt.spawn(async move { worker.check().await });
    }

    fn app_offer(&self, release: &Version) -> Offer {
        if current_version() >= *release
            && self.installed.iter().all(|(_, i)| i.version >= *release)
        {
            return Offer::Current;
        }
        if self.app.is_some() {
            return Offer::Ready;
        }
        Offer::No(
            "This copy was not installed from a package, so it cannot update itself. \
             Download the installer for this system from the release"
                .into(),
        )
    }

    fn agent_rows(fleet: &Fleet, release: &Version) -> Vec<AgentRow> {
        let mut rows = Vec::new();
        for h in &fleet.hosts {
            let s = h.state.read();
            // The agent on this machine is updated together with the app.
            if s.is_local {
                continue;
            }
            let version = s.info.as_ref().map_or(String::new(), |i| {
                i.agent_version.chars().take(40).collect()
            });
            rows.push(AgentRow {
                id: h.id.clone(),
                name: s.display().to_owned(),
                offer: offer(
                    s.conn.is_live(),
                    &version,
                    s.info.as_ref().and_then(|i| i.update.as_ref()),
                    release,
                ),
                version,
            });
        }
        rows
    }

    /// The version to advertise in the top bar: something here can be
    /// updated with a click.
    pub fn available(&self, fleet: &Fleet) -> Option<String> {
        let release = self.worker.shared.lock().release.clone()?;
        let v = &release.version;
        let ready = self.app_offer(v) == Offer::Ready
            || Self::agent_rows(fleet, v)
                .iter()
                .any(|r| r.offer == Offer::Ready);
        ready.then(|| v.to_string())
    }

    fn start_app(&self) {
        let (source, release) = {
            let mut s = self.worker.shared.lock();
            let Some(release) = s.release.clone().filter(|_| !s.own_busy()) else {
                return;
            };
            s.own = Own::Downloading(0);
            (s.source.clone(), release)
        };
        let worker = self.worker.clone();
        let installed = self.installed.clone();
        self.rt.spawn_blocking(move || {
            let result = worker.update_app(&source, &release, &installed);
            worker.set(|s| {
                s.own = match result {
                    Ok(()) => Own::Restart,
                    Err(e) => Own::Failed(e),
                }
            });
        });
    }

    fn start_agents(&self, fleet: &Fleet, ids: Vec<String>) {
        let mut agents = Vec::new();
        let (source, release) = {
            let mut s = self.worker.shared.lock();
            let Some(release) = s.release.clone().filter(|_| !s.agents_busy()) else {
                return;
            };
            s.jobs.clear();
            for id in ids {
                match fleet.agent_target(&id) {
                    Ok(a) => {
                        s.jobs.insert(id, Job::Queued);
                        agents.push(a);
                    }
                    Err(e) => {
                        s.jobs.insert(id, Job::Failed(e));
                    }
                }
            }
            (s.source.clone(), release)
        };
        let worker = self.worker.clone();
        self.rt
            .spawn(async move { worker.update_agents(source, release, agents).await });
    }

    pub fn busy(&self) -> bool {
        let s = self.worker.shared.lock();
        s.own_busy() || s.agents_busy()
    }

    /// The update waits for this process to end. Not under a running agent
    /// update: that would cut off the package half way through.
    pub fn must_restart(&self) -> bool {
        let s = self.worker.shared.lock();
        s.own == Own::Restart && !s.agents_busy()
    }

    /// End this process for the update. Returns only if the new version could
    /// not be started; on Windows the caller must still quit, because the
    /// installer is waiting for it.
    pub fn restart(&self) -> Result<(), String> {
        elevate::restart_after_update(&self.args)
    }

    pub fn dialog(&mut self, ctx: &egui::Context, fleet: &Fleet) -> Next {
        if self.must_restart() {
            return Next::Restart;
        }
        if !self.open {
            return Next::Nothing;
        }
        let mut close = false;
        let resp = egui::Modal::new(egui::Id::new("updates")).show(ctx, |ui| {
            ui.set_width(560.0_f32.min(ctx.content_rect().width() - 60.0));
            self.contents(ui, fleet);
            ui.add_space(10.0);
            close = ui.button("Close").clicked();
        });
        if close || resp.should_close() {
            self.open = false;
        }
        Next::Nothing
    }

    fn contents(&self, ui: &mut Ui, fleet: &Fleet) {
        let t = tokens();
        let s = self.worker.shared.lock();
        let (release, source) = (s.release.clone(), s.source.clone());
        let (checking, checked_at, error) = (s.checking, s.checked_at, s.error.clone());
        let (own, own_busy, agents_busy) = (s.own.clone(), s.own_busy(), s.agents_busy());
        let jobs = s.jobs.clone();
        drop(s);
        let rows = release
            .as_ref()
            .map_or(Vec::new(), |r| Self::agent_rows(fleet, &r.version));
        let ready: Vec<String> = rows
            .iter()
            .filter(|r| r.offer == Offer::Ready)
            .map(|r| r.id.clone())
            .collect();

        ui.horizontal(|ui| {
            let title = match &release {
                Some(r) if r.version > current_version() || !ready.is_empty() => {
                    format!("flanager {} is available", r.version)
                }
                Some(_) => "flanager is up to date".into(),
                None => "Updates".into(),
            };
            ui.label(RichText::new(title).size(17.0).color(t.text));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let idle = !checking && !own_busy && !agents_busy;
                if ui
                    .add_enabled(idle, egui::Button::new("Check now"))
                    .clicked()
                {
                    self.check();
                }
            });
        });
        ui.horizontal_wrapped(|ui| {
            let status = if checking {
                "Checking…".to_string()
            } else {
                match (&release, checked_at) {
                    (Some(r), _) => format!(
                        "Released {}, signature verified.",
                        ufmt::ago(now_unix().saturating_sub(r.published_unix))
                    ),
                    (None, None) => "Not checked yet.".into(),
                    (None, Some(_)) if error.is_some() => String::new(),
                    (None, Some(_)) => "No release has been published yet.".into(),
                }
            };
            ui.label(dim(status));
            if let (Some(r), Source::GitHub(base)) = (&release, &source) {
                ui.hyperlink_to("Release notes", format!("{base}/tag/v{}", r.version));
            }
        });
        if let Some(e) = &error {
            ui.add(egui::Label::new(RichText::new(e).color(t.warn)).wrap());
        }
        ui.add_space(12.0);

        ui.label(RichText::new("This computer").size(14.0).color(t.text));
        ui.add_space(4.0);
        let offer = release
            .as_ref()
            .map_or(Offer::Current, |r| self.app_offer(&r.version));
        let (text, color) = match (&own, &offer) {
            (Own::Downloading(p), _) => (format!("Downloading, {p}%"), t.text2),
            (Own::Confirming, _) => ("Waiting for administrator approval".into(), t.text2),
            (Own::Restart, _) => ("Restarting when the agents are done".into(), t.text2),
            (Own::Failed(e), _) => (e.clone(), t.bad),
            (Own::Idle, Offer::No(why)) => (why.clone(), t.muted),
            (Own::Idle, Offer::Ready) => ("Closes and reopens this window".into(), t.muted),
            (Own::Idle, Offer::Current) => (String::new(), t.muted),
        };
        let button = (offer == Offer::Ready && !own_busy).then_some("Update and restart");
        if row(
            ui,
            "flanager",
            &current_version().to_string(),
            (&text, color),
            button,
            !agents_busy,
        ) {
            self.start_app();
        }

        let Some(release) = release else {
            return;
        };
        if rows.is_empty() {
            return;
        }
        ui.add_space(12.0);
        let idle = !agents_busy && !own_busy;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Agents").size(14.0).color(t.text));
            if ready.len() > 1 {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let label = format!("Update all {}", ready.len());
                    if ui
                        .add_enabled(idle, egui::Button::new(label))
                        .on_hover_text("One at a time, stopping at the first failure")
                        .clicked()
                    {
                        self.start_agents(fleet, ready.clone());
                    }
                });
            }
        });
        ui.add_space(4.0);
        let height = (ui.ctx().content_rect().height() - 360.0).max(120.0);
        egui::ScrollArea::vertical()
            .max_height(height)
            .show(ui, |ui| {
                for r in &rows {
                    let job = jobs.get(&r.id);
                    let (text, color) = match (job, &r.offer) {
                        (Some(Job::Queued), _) => ("Waiting for its turn".into(), t.muted),
                        (Some(Job::Running(step)), _) => (progress(*step), t.text2),
                        (Some(Job::Failed(e)), _) => (e.chars().take(400).collect(), t.bad),
                        (Some(Job::Done(v)), _) if *v == release.version => {
                            (format!("Updated to {v}"), t.ok)
                        }
                        (Some(Job::Skipped), Offer::Ready) => (
                            "Not updated, because an earlier agent failed".into(),
                            t.warn,
                        ),
                        (_, Offer::Current) => ("Up to date".into(), t.muted),
                        (_, Offer::No(why)) => (why.clone(), t.muted),
                        (_, Offer::Ready) => (String::new(), t.muted),
                    };
                    let working = matches!(job, Some(Job::Queued | Job::Running(_)));
                    let button = (r.offer == Offer::Ready && !working).then_some("Update");
                    if row(ui, &r.name, &r.version, (&text, color), button, idle) {
                        self.start_agents(fleet, vec![r.id.clone()]);
                    }
                }
            });
    }
}

fn progress(step: Step) -> String {
    match step {
        Step::Connecting => "Connecting".into(),
        Step::Downloading(p) => format!("Downloading, {p}%"),
        Step::Sending(p) => format!("Sending, {p}%"),
        Step::Installing => "Installing and restarting".into(),
    }
}

/// Name and version, a status that wraps, and an optional action.
fn row(
    ui: &mut Ui,
    name: &str,
    version: &str,
    status: (&str, egui::Color32),
    button: Option<&str>,
    enabled: bool,
) -> bool {
    let t = tokens();
    let mut clicked = false;
    ui.horizontal(|ui| {
        ui.set_min_height(24.0);
        ui.label(RichText::new(name).color(t.text));
        ui.label(dim(if version.is_empty() { "?" } else { version }));
        if let Some(b) = button {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                clicked = ui
                    .add_enabled_ui(enabled, |ui| link_button(ui, b))
                    .inner
                    .clicked();
            });
        }
    });
    if !status.0.is_empty() {
        ui.add(egui::Label::new(RichText::new(status.0).size(12.0).color(status.1)).wrap());
    }
    ui.add_space(4.0);
    clicked
}

/// The working directory changes across the restart, so paths must not
/// depend on it.
fn restart_args(config: Option<PathBuf>) -> Vec<String> {
    let path = config.and_then(|p| std::path::absolute(p).ok());
    match path.as_deref().and_then(|p| p.to_str()) {
        Some(p) => vec!["--config".into(), p.into()],
        None => Vec::new(),
    }
}

/// The result of the update that just restarted this app.
pub fn finished_message() -> Option<String> {
    std::env::var_os(elevate::RESTARTED_ENV)?;
    let outcome = flanager_update::apply::read_outcome(&Layout::system())?;
    Some(if outcome.ok {
        format!("{}.", outcome.message)
    } else {
        format!("The update did not install: {}", outcome.message)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agents_are_offered_only_what_they_can_install() {
        let new: Version = "0.3.0".parse().unwrap();
        let yes = AgentUpdate::default();
        let no = AgentUpdate {
            blocked: Some("off".into()),
            ..Default::default()
        };
        assert_eq!(offer(true, "0.2.0", Some(&yes), &new), Offer::Ready);
        assert_eq!(offer(true, "0.3.0", Some(&yes), &new), Offer::Current);
        assert_eq!(offer(false, "0.4.0", None, &new), Offer::Current);
        assert_eq!(
            offer(true, "0.2.0", Some(&no), &new),
            Offer::No("off".into())
        );
        for (live, version, update) in [(false, "0.2.0", Some(&yes)), (true, "0.1.0", None)] {
            assert!(matches!(offer(live, version, update, &new), Offer::No(_)));
        }
        // A strange version must not count as current.
        assert_eq!(offer(true, "junk", Some(&yes), &new), Offer::Ready);
    }

    #[test]
    fn restart_keeps_the_configuration_independent_of_the_directory() {
        assert!(restart_args(None).is_empty());
        let args = restart_args(Some("some.toml".into()));
        assert_eq!(args[0], "--config");
        assert!(PathBuf::from(&args[1]).is_absolute());
    }
}
