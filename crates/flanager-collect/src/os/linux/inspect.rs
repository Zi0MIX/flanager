//! Process references, tracing and actual blocked file-lock requests.
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::MetadataExt;
use std::time::Instant;

use crate::inspect::Scan;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

pub(crate) fn scan(scan: &mut Scan) -> Result<(), String> {
    let target = Pid::from_u32(scan.pid);
    let kind = ProcessRefreshKind::nothing().without_tasks();
    let mut system = System::new();
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    scan.check(system.process(target).map(|p| p.start_time()))?;
    for (pid, p) in system.processes() {
        scan.identities.insert(
            pid.as_u32(),
            (p.start_time(), p.name().to_string_lossy().into_owned()),
        );
    }
    let status = fs::read_to_string(format!("/proc/{}/status", scan.pid))
        .map_err(|e| format!("Cannot read process status: {e}"))?;
    if let Some(tracer) = number(&status, "TracerPid:").filter(|p| *p != 0) {
        scan.add(tracer, "Attached tracer or debugger", false);
    }
    match status
        .lines()
        .find_map(|s| s.strip_prefix("State:"))
        .and_then(|s| s.trim().chars().next())
    {
        Some('Z') => {
            scan.note("Zombie: already exited. Its parent must collect the exit status.");
            if let Some(parent) = number(&status, "PPid:") {
                scan.add(parent, "Parent responsible for reaping this zombie", false);
            }
        }
        Some('D') => {
            let channel =
                fs::read_to_string(format!("/proc/{}/wchan", scan.pid)).unwrap_or_default();
            scan.note(format!(
                "Uninterruptible kernel wait ({}). SIGKILL may remain pending until the wait ends.",
                match channel.trim() {
                    "" | "0" => "unknown",
                    name => name,
                }
            ));
        }
        Some('T') => {
            scan.note("Stopped by a signal. A stopped process cannot handle SIGTERM until resumed.")
        }
        _ => {}
    }
    match fs::File::open("/proc/locks") {
        Ok(file) => locks(scan, BufReader::new(file)),
        Err(_) => scan.note("Kernel file locks are not visible."),
    }
    references(scan);
    system.refresh_processes_specifics(ProcessesToUpdate::Some(&[target]), true, kind);
    scan.check(system.process(target).map(|p| p.start_time()))
}

fn number(text: &str, key: &str) -> Option<u32> {
    text.lines()
        .find_map(|s| s.strip_prefix(key))?
        .trim()
        .parse()
        .ok()
}

// /proc/locks places blocked requests under the lock that blocks them,
// with the same numeric prefix and one more "->" for each nesting level.
fn locks(scan: &mut Scan, reader: impl BufRead) {
    let mut owners: Vec<Option<u32>> = Vec::new();
    let mut group = String::new();
    for line in reader.lines() {
        if Instant::now() >= scan.deadline {
            scan.note("File-lock scan timed out.");
            break;
        }
        let Ok(line) = line else {
            scan.note("Could not read all file locks.");
            break;
        };
        let mut fields = line.split_whitespace().peekable();
        let Some(id) = fields.next() else { continue };
        if id != group {
            group = id.to_owned();
            owners.clear();
        }
        let mut depth = 0;
        while fields.next_if_eq(&"->").is_some() {
            depth += 1;
        }
        let Some(kind) = fields.next() else { continue };
        let pid = fields.nth(2).and_then(|s| s.parse().ok());
        let Some(resource) = fields.next() else {
            continue;
        };
        if depth > 0 && pid == Some(scan.pid) {
            let file =
                lock_path(scan, resource).unwrap_or_else(|| format!("device:inode {resource}"));
            match owners.get(depth - 1).copied().flatten() {
                Some(owner) => scan.add(owner, format!("Waiting for {kind} lock on {file}"), false),
                None => scan.note(format!(
                    "Waiting for {kind} lock on {file}. Owner PID unavailable."
                )),
            }
        }
        owners.truncate(depth);
        if depth == owners.len() {
            owners.push(pid);
        }
    }
}

fn lock_path(scan: &Scan, resource: &str) -> Option<String> {
    for entry in fs::read_dir(format!("/proc/{}/fd", scan.pid))
        .ok()?
        .flatten()
    {
        if Instant::now() >= scan.deadline {
            break;
        }
        let Ok(m) = fs::metadata(entry.path()) else {
            continue;
        };
        let dev = m.dev();
        if format!(
            "{:02x}:{:02x}:{}",
            libc::major(dev),
            libc::minor(dev),
            m.ino()
        ) == resource
        {
            return fs::read_link(entry.path())
                .ok()
                .map(|p| p.to_string_lossy().into_owned());
        }
    }
    None
}

fn references(scan: &mut Scan) {
    let mut skipped = 0;
    let proc_dir = format!("/proc/{}", scan.pid);
    for owner in scan.identities.keys().copied().collect::<Vec<_>>() {
        if owner == scan.pid {
            continue;
        }
        let Ok(entries) = fs::read_dir(format!("/proc/{owner}/fd")) else {
            skipped += 1;
            continue;
        };
        let mut pidfds = 0;
        let mut proc_files = 0;
        for fd in entries.flatten() {
            if Instant::now() >= scan.deadline {
                scan.note("Time limit reached. Some file descriptors were not inspected.");
                return;
            }
            let Ok(path) = fs::read_link(fd.path()) else {
                skipped += 1;
                continue;
            };
            if path.starts_with(&proc_dir) && owner != std::process::id() {
                proc_files += 1;
            } else if path.as_os_str() == "anon_inode:[pidfd]" || path.as_os_str() == "pidfd" {
                let info = format!("/proc/{owner}/fdinfo/{}", fd.file_name().to_string_lossy());
                let mut text = String::new();
                if fs::File::open(info)
                    .and_then(|f| f.take(4096).read_to_string(&mut text))
                    .is_err()
                {
                    skipped += 1;
                } else if number(&text, "Pid:") == Some(scan.pid) {
                    pidfds += 1;
                }
            }
        }
        if pidfds > 0 {
            scan.add(owner, format!("Open pidfds: {pidfds}"), true);
        }
        if proc_files > 0 {
            scan.add(owner, format!("Open /proc entries: {proc_files}"), true);
        }
    }
    if skipped > 0 {
        scan.note(format!(
            "Skipped {skipped} inaccessible or vanished descriptor entries or directories."
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_blocked_request_links_to_the_lock_owner() {
        let mut scan = Scan {
            pid: 12345678,
            start: 1,
            deadline: Instant::now() + std::time::Duration::from_secs(2),
            identities: [(44, (5, "owner".into()))].into(),
            report: Default::default(),
        };
        locks(&mut scan, &b"1: POSIX ADVISORY WRITE 44 00:01:2 0 EOF\n1: -> POSIX ADVISORY WRITE 12345678 00:01:2 0 EOF\n2: FLOCK ADVISORY READ 12345678 00:01:3 0 EOF\n"[..]);
        assert_eq!(scan.report.related.len(), 1);
        assert_eq!(scan.report.related[0].pid, 44);
        assert!(!scan.report.related[0].reference_only);
    }
}
