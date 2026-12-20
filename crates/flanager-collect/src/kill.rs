//! Process termination with PID + start-time identity check.

/// Terminate `pid` only if it still has `start_time_unix` as its start time,
/// so a recycled PID never hits the wrong process.
///
/// On Linux `force = false` sends SIGTERM and `force = true` SIGKILL. On
/// Windows both call `TerminateProcess`, which has no graceful variant; the
/// start time is checked on the same handle that terminates, and it matches
/// the native process table, which also covers processes sysinfo cannot open.
/// On Linux the process is pinned with a pidfd before the check, for the same
/// reason.
pub fn kill_process(pid: u32, start_time_unix: u64, force: bool) -> Result<String, String> {
    if pid <= 1 {
        return Err(format!("refusing to signal PID {pid}"));
    }
    if pid == std::process::id() {
        return Err("refusing to terminate the agent itself".into());
    }
    if start_time_unix == 0 {
        // Without an identity there is nothing to check a recycled PID against.
        return Err(format!(
            "refusing to signal PID {pid} without its start time; nothing was terminated"
        ));
    }
    #[cfg(windows)]
    if pid == 4 {
        return Err("refusing to terminate the System process".into());
    }
    #[cfg(windows)]
    {
        let _ = force;
        crate::os::terminate_process(pid, start_time_unix)
    }
    #[cfg(not(windows))]
    kill_with_sysinfo(pid, start_time_unix, force)
}

#[cfg(not(windows))]
fn kill_with_sysinfo(pid: u32, start_time_unix: u64, force: bool) -> Result<String, String> {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

    // Pin the process before checking who it is, so that the signal cannot
    // reach a process that took over the PID after the check.
    #[cfg(target_os = "linux")]
    let pinned = pidfd::open(pid)?;

    let spid = Pid::from_u32(pid);
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[spid]),
        true,
        ProcessRefreshKind::nothing().with_user(UpdateKind::Always),
    );
    let Some(p) = sys.process(spid) else {
        return Err(format!("process {pid} no longer exists"));
    };
    if p.start_time() != start_time_unix {
        return Err(format!(
            "PID {pid} now belongs to a different process (start time changed); nothing was terminated"
        ));
    }
    let name = p.name().to_string_lossy().into_owned();
    let uid = p.user_id().map(|u| **u);
    if let Some(why) = essential_unix_process(&name, uid) {
        return Err(format!("refusing to terminate {name} ({pid}): {why}"));
    }

    let (signal, label) = if force {
        (libc::SIGKILL, "SIGKILL")
    } else {
        (libc::SIGTERM, "SIGTERM")
    };
    #[cfg(target_os = "linux")]
    let sent = match pinned {
        Some(fd) => pidfd::send_signal(&fd, signal),
        None => p.kill_with(to_sysinfo(signal)).unwrap_or(false),
    };
    #[cfg(not(target_os = "linux"))]
    let sent = p.kill_with(to_sysinfo(signal)).unwrap_or(false);
    if sent {
        Ok(format!("sent {label} to {name} ({pid})"))
    } else {
        Err(format!(
            "could not send {label} to {name} ({pid}): permission denied or it already exited"
        ))
    }
}

#[cfg(not(windows))]
fn to_sysinfo(signal: i32) -> sysinfo::Signal {
    if signal == libc::SIGKILL {
        sysinfo::Signal::Kill
    } else {
        sysinfo::Signal::Term
    }
}

/// Processes whose loss leaves the machine broken until a reboot: the
/// system message bus (systemctl, logind and most services talk through
/// it, and it is not restarted). Matched by name only for system accounts,
/// so users cannot make their own processes unkillable.
#[cfg(not(windows))]
fn essential_unix_process(name: &str, uid: Option<u32>) -> Option<&'static str> {
    // SYS_UID_MAX in the default login.defs of current distributions.
    const SYS_UID_MAX: u32 = 999;
    let system_account = uid.is_some_and(|u| u <= SYS_UID_MAX);
    let bus = name.starts_with("dbus-broker") || name == "dbus-daemon";
    (system_account && bus).then_some(
        "it runs the system message bus, which is not restarted and without which the \
         machine needs a reboot",
    )
}

#[cfg(target_os = "linux")]
mod pidfd {
    use std::os::fd::{FromRawFd, OwnedFd, RawFd};

    /// `Ok(None)` when the kernel has no pidfds (before 5.3); the caller then
    /// falls back to kill(2).
    pub fn open(pid: u32) -> Result<Option<OwnedFd>, String> {
        // SAFETY: plain syscall; a non-negative result is a new fd we own.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
        if fd >= 0 {
            return Ok(Some(unsafe { OwnedFd::from_raw_fd(fd as RawFd) }));
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::ENOSYS) => Ok(None),
            Some(libc::ESRCH) => Err(format!("process {pid} no longer exists")),
            _ => Err(format!("cannot open process {pid}: {err}")),
        }
    }

    pub fn send_signal(fd: &OwnedFd, signal: i32) -> bool {
        use std::os::fd::AsRawFd;
        // SAFETY: valid pidfd, no siginfo, no flags.
        let r = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                fd.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        r == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

    #[test]
    fn refuses_mismatched_start_time() {
        let mut child = spawn_sleeper();
        let pid = child.id();
        let err = kill_process(pid, 1, false).unwrap_err();
        assert!(err.contains("different process"), "{err}");
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    #[cfg(any(windows, target_os = "linux"))]
    fn inspect_real_child_and_reject_wrong_identity() {
        let mut child = spawn_sleeper();
        let pid = child.id();
        #[cfg(target_os = "linux")]
        let pinned = pidfd::open(pid).unwrap();
        let mut sys = System::new();
        let spid = Pid::from_u32(pid);
        sys.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[spid]),
            true,
            ProcessRefreshKind::nothing(),
        );
        let start = sys.process(spid).unwrap().start_time();
        let stale = crate::inspect_process(pid, 1);
        let report = crate::inspect_process(pid, start);
        let _ = child.kill();
        let _ = child.wait();
        assert!(stale.is_err());
        let report = report.unwrap();
        eprintln!("{report:?}");
        let ours = report
            .related
            .iter()
            .find(|r| r.pid == std::process::id() && r.reference_only);
        #[cfg(target_os = "linux")]
        if pinned.is_some() {
            assert!(
                ours.is_some_and(|r| r.evidence.contains("pidfd")),
                "{report:?}"
            );
        }
        #[cfg(windows)]
        assert!(ours.is_some(), "{report:?}");
    }

    #[test]
    fn kills_matching_process() {
        let mut child = spawn_sleeper();
        let pid = child.id();
        let mut sys = System::new();
        let spid = Pid::from_u32(pid);
        sys.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[spid]),
            true,
            ProcessRefreshKind::nothing(),
        );
        let start = sys.process(spid).unwrap().start_time();
        assert!(kill_process(pid, start + 1, true).is_err());
        kill_process(pid, start, true).unwrap();
        let status = child.wait().unwrap();
        assert!(!status.success());
    }

    #[test]
    fn refuses_self_and_init() {
        assert!(kill_process(std::process::id(), 0, false).is_err());
        assert!(kill_process(1, 0, false).is_err());
        let mut child = spawn_sleeper();
        let err = kill_process(child.id(), 0, true).unwrap_err();
        assert!(err.contains("start time"), "{err}");
        assert!(child.try_wait().unwrap().is_none());
        let _ = child.kill();
        let _ = child.wait();
    }

    #[cfg(not(windows))]
    #[test]
    fn system_bus_is_essential_only_for_system_accounts() {
        assert!(essential_unix_process("dbus-broker", Some(81)).is_some());
        assert!(essential_unix_process("dbus-broker-lau", Some(0)).is_some());
        assert!(essential_unix_process("dbus-daemon", Some(102)).is_some());
        assert!(essential_unix_process("dbus-broker", Some(1000)).is_none());
        assert!(essential_unix_process("dbus-daemon", None).is_none());
        assert!(essential_unix_process("sshd", Some(0)).is_none());
    }

    fn spawn_sleeper() -> std::process::Child {
        #[cfg(windows)]
        let child = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", "Start-Sleep -Seconds 30"])
            .spawn();
        #[cfg(not(windows))]
        let child = std::process::Command::new("sleep").arg("30").spawn();
        child.expect("spawn sleeper")
    }
}
