//! The dialog that restarts an agent, so that its changed settings take effect.

use std::sync::Arc;
use std::time::Instant;

use eframe::egui::{self, RichText};
use parking_lot::Mutex;

use flanager_proto::client::restart_agent;

use crate::fleet::Fleet;
use crate::model::{ActionOutcome, HostCommand};
use crate::repaint::Repainter;
use crate::theme::tokens;
use crate::widgets::dim;

#[derive(Clone, PartialEq, Eq)]
enum Step {
    Ask,
    Running,
    Failed(String),
    Done,
}

pub struct RestartDialog {
    host_id: String,
    name: String,
    step: Arc<Mutex<Step>>,
}

impl RestartDialog {
    pub fn new(host_id: String, name: String) -> Self {
        Self {
            host_id,
            name,
            step: Arc::new(Mutex::new(Step::Ask)),
        }
    }

    /// Returns false once the dialog is finished. A restart goes on without it.
    pub fn show(&self, ctx: &egui::Context, fleet: &Fleet, repaint: &Repainter) -> bool {
        let t = tokens();
        let step = self.step.lock().clone();
        if step == Step::Done {
            return false;
        }
        let mut close = false;
        let mut start = false;
        let resp = egui::Modal::new(egui::Id::new("restart-agent")).show(ctx, |ui| {
            ui.set_width(460.0_f32.min(ctx.content_rect().width() - 60.0));
            let title = match step {
                Step::Ask | Step::Done => format!("Restart the agent on {}?", self.name),
                Step::Running => format!("Restarting the agent on {}…", self.name),
                Step::Failed(_) => format!("Restarting the agent on {} failed", self.name),
            };
            ui.label(RichText::new(title).size(17.0).color(t.text));
            ui.add_space(8.0);
            match &step {
                Step::Failed(why) => {
                    ui.add(egui::Label::new(RichText::new(why).color(t.bad)).wrap());
                }
                _ => {
                    ui.label(dim(
                        "Changes in its agent.toml take effect. Readings pause for a few seconds, and this host's graphs start again.",
                    ));
                }
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                let label = if step == Step::Ask { "Cancel" } else { "Close" };
                let cancel = ui.button(label);
                if !ui.memory(|m| m.focused().is_some()) {
                    cancel.request_focus();
                }
                close = cancel.clicked();
                match step {
                    Step::Ask => start = ui.button("Restart agent").clicked(),
                    Step::Running => drop(ui.spinner()),
                    Step::Failed(_) => start = ui.button("Try again").clicked(),
                    Step::Done => {}
                }
            });
        });
        if start {
            self.start(fleet, repaint.clone());
        }
        !(close || resp.should_close())
    }

    fn start(&self, fleet: &Fleet, repaint: Repainter) {
        let (target, host) = match (fleet.agent_target(&self.host_id), fleet.find(&self.host_id)) {
            (Ok(target), Some(i)) => (target, &fleet.hosts[i]),
            (Err(e), _) => {
                *self.step.lock() = Step::Failed(e);
                return;
            }
            (_, None) => return,
        };
        *self.step.lock() = Step::Running;
        let (step, state, tx) = (self.step.clone(), host.state.clone(), host.tx.clone());
        fleet.runtime().spawn(async move {
            let result = restart_agent(&target).await;
            // Also shown when the dialog was closed meanwhile.
            state.write().action = Some(ActionOutcome {
                ok: result.is_ok(),
                message: match &result {
                    Ok(()) => "Agent restarted".into(),
                    Err(e) => format!("Agent restart failed: {e}"),
                },
                at: Instant::now(),
            });
            if result.is_ok() {
                let _ = tx.send(HostCommand::Reconnect);
            }
            *step.lock() = result.map_or_else(Step::Failed, |()| Step::Done);
            repaint.request();
        });
    }
}
