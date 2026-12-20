//! On-demand only. No process or handle walks in the regular sampling loop.
use std::collections::HashMap;
use std::time::{Duration, Instant};

use flanager_proto::{ProcessInspection, RelatedProcess};

pub fn inspect_process(pid: u32, start_time_unix: u64) -> Result<ProcessInspection, String> {
    if pid == 0 || start_time_unix == 0 {
        return Err("Process identity unavailable".into());
    }
    // Shared across sessions. A client disconnect cannot leave a queue of
    // expensive scans behind it.
    static SCAN: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    let _guard = SCAN.try_lock().ok_or("Another inspection is in progress")?;
    let mut scan = Scan {
        pid,
        start: start_time_unix,
        deadline: Instant::now() + Duration::from_secs(3),
        identities: HashMap::new(),
        report: ProcessInspection::default(),
    };
    #[cfg(windows)]
    crate::os::windows::procs::scan(&mut scan)?;
    #[cfg(target_os = "linux")]
    crate::os::linux::inspect::scan(&mut scan)?;
    #[cfg(not(any(windows, target_os = "linux")))]
    return Err("Process inspection requires Windows or Linux".into());

    scan.report
        .related
        .sort_by_key(|r| (r.reference_only, r.pid));
    Ok(scan.report)
}

pub(crate) struct Scan {
    pub pid: u32,
    pub start: u64,
    pub deadline: Instant,
    // Snapshot taken before looking up owners. Never attach an old finding
    // to the current occupant of a PID in the UI.
    pub identities: HashMap<u32, (u64, String)>,
    pub report: ProcessInspection,
}

impl Scan {
    pub fn check(&self, start: Option<u64>) -> Result<(), String> {
        if start == Some(self.start) {
            Ok(())
        } else {
            Err("The selected process exited or its identity changed".into())
        }
    }

    pub fn note(&mut self, message: impl Into<String>) {
        let message = message.into();
        if self.report.notes.len() < 12 && !self.report.notes.contains(&message) {
            self.report.notes.push(message);
        }
    }

    pub fn add(&mut self, pid: u32, evidence: impl Into<String>, reference_only: bool) {
        if pid == self.pid || pid == 0 {
            return;
        }
        let Some((start, name)) = self.identities.get(&pid) else {
            self.note(format!(
                "PID {pid} was not in the process snapshot. Refresh to check again."
            ));
            return;
        };
        let evidence = evidence.into();
        if self
            .report
            .related
            .iter()
            .any(|r| r.pid == pid && r.evidence == evidence)
        {
            return;
        }
        if self.report.related.len() >= 256 {
            self.note("Only the first 256 relationships are shown.");
            return;
        }
        self.report.related.push(RelatedProcess {
            pid,
            start_time_unix: *start,
            name: name.clone(),
            evidence,
            reference_only,
        });
    }
}
