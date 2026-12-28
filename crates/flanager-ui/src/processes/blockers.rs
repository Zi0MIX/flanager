//! A single on-demand snapshot, tied to the selected process and host.
use std::time::{Duration, Instant};

use flanager_proto::{ProcessInspection, RelatedProcess};
use tokio::sync::oneshot::{self, error::TryRecvError};

use super::*;
use crate::model::{HostCommand, HostHandle};

type Report = Result<ProcessInspection, String>;

pub struct Inspection {
    pub target: ProcKey,
    started: Instant,
    reply: oneshot::Receiver<Report>,
    result: Option<Report>,
}

impl ProcView {
    pub fn inspect(&mut self, target: ProcKey, host: &HostHandle) {
        let (reply, receiver) = oneshot::channel();
        self.inspection = Some(Inspection {
            target,
            started: Instant::now(),
            reply: receiver,
            result: None,
        });
        host.send(HostCommand::Inspect {
            pid: target.0,
            start_time_unix: target.1,
            reply,
        });
    }
}

pub(super) fn button(ui: &mut Ui, p: &ProcessRow, host: &HostCtx, label: &str) -> bool {
    let available = host.inspect.and(if p.start_time_unix == 0 {
        Err("Process identity unavailable")
    } else {
        Ok(())
    });
    ui.add_enabled(available.is_ok(), egui::Button::new(label))
        .on_disabled_hover_text(available.err().unwrap_or_default())
        .on_hover_text("Check what this process is waiting for and who holds a reference to it")
        .clicked()
}

fn current(detail: &HostDetail, key: ProcKey) -> Option<&ProcessRow> {
    detail
        .processes
        .iter()
        .find(|p| (p.pid, p.start_time_unix) == key && key.1 != 0)
}

impl Inspection {
    pub fn show(
        &mut self,
        ui: &mut Ui,
        live: &HostDetail,
        host: &HostCtx,
        hide: &mut bool,
    ) -> Option<ProcAction> {
        let mut action = None;
        let elapsed = self.started.elapsed();
        if self.result.is_none() {
            self.result = match self.reply.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Closed) => Some(Err("Inspection interrupted. Try again.".into())),
                Err(TryRecvError::Empty) if elapsed >= Duration::from_secs(10) => {
                    Some(Err("Inspection timed out.".into()))
                }
                Err(TryRecvError::Empty) => {
                    ui.ctx()
                        .request_repaint_after(Duration::from_secs(10) - elapsed);
                    None
                }
            };
        }
        let target_live = current(live, self.target).is_some();
        ui.separator();
        ui.horizontal(|ui| {
            ui.strong("Waits and references");
            if self.result.is_some() {
                ui.label(dim(format!("Checked {}", ufmt::ago(elapsed.as_secs()))));
                if ui
                    .add_enabled(
                        host.inspect.is_ok() && target_live,
                        egui::Button::new("Refresh"),
                    )
                    .on_disabled_hover_text(
                        host.inspect
                            .err()
                            .unwrap_or("The selected process is no longer in the live list"),
                    )
                    .clicked()
                {
                    action = Some(ProcAction::Inspect(self.target));
                }
            } else {
                ui.label(dim("Checking…"));
            }
            if ui.button("Hide").clicked() {
                *hide = true;
            }
        });
        if !target_live {
            ui.label(dim("The selected process is no longer in the live list."));
            return action;
        }
        let report = match &self.result {
            Some(Ok(report)) => report,
            Some(Err(e)) => {
                ui.label(RichText::new(e).color(tokens().warn));
                return action;
            }
            None => return action,
        };
        egui::ScrollArea::vertical().id_salt(("blockers", self.target))
            .max_height((ui.ctx().content_rect().height() * 0.21).min(220.0))
            .auto_shrink([false,true]).show(ui, |ui| {
                let refs = report.related.iter().filter(|r| r.reference_only).count();
                if refs == report.related.len() {
                    ui.label(dim("No direct dependency found in the visible data."));
                }
                let mut row = |ui: &mut Ui, related: &RelatedProcess| {
                    ui.horizontal_wrapped(|ui| {
                        ui.strong(format!("{} ({})", related.name, related.pid));
                        ui.label(&related.evidence);
                        if let Some(p) = current(live, (related.pid, related.start_time_unix)) {
                            if let Some(a) = kill_buttons(ui, p, host) { action = Some(a); }
                        } else {
                            ui.label(dim("No longer in the live list"));
                        }
                    });
                };
                for r in report.related.iter().filter(|r| !r.reference_only) {
                    row(ui, r);
                }
                if refs > 0 {
                    egui::CollapsingHeader::new(format!("Open references ({refs})"))
                        .id_salt(("references", self.target)).show(ui, |ui| {
                            ui.label(dim("An open reference alone does not prevent exit. Check the owner before ending it."));
                            for r in report.related.iter().filter(|r| r.reference_only) {
                                row(ui, r);
                            }
                        });
                }
                for note in &report.notes {
                    ui.label(RichText::new(note).size(12.0).color(tokens().warn));
                }
            });
        action
    }
}
