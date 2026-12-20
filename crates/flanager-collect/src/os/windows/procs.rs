//! Native process table: one `NtQuerySystemInformation(SystemProcessInformation)`
//! call per sample into a reused buffer.
//!
//! sysinfo opens every process on every refresh (times, memory, I/O), about
//! 25 ms per sample with ~250 processes. The kernel's process list already
//! carries CPU times, working set, I/O transfer counts, thread states and
//! creation time, so the only per-process handle opens left are for the
//! command line and owner, done once per `(pid, create_time)` and cached.

mod inspect;
pub(crate) use inspect::scan;

use std::collections::HashMap;
use std::mem::offset_of;
use std::time::Instant;

use flanager_proto::types::{ProcState, ProcessContext, ProcessRow};
use windows::Wdk::System::SystemInformation::{NtQuerySystemInformation, SystemProcessInformation};
use windows::Wdk::System::Threading::{NtQueryInformationProcess, ProcessCommandLineInformation};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_INVALID_PARAMETER, FILETIME, HANDLE, NTSTATUS, STILL_ACTIVE, UNICODE_STRING,
};
use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
use windows::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessTimes, IsProcessCritical, OpenProcess, OpenProcessToken,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    QueryFullProcessImageNameW, TerminateProcess,
};
use windows::Win32::System::WindowsProgramming::{
    SYSTEM_PROCESS_INFORMATION, SYSTEM_THREAD_INFORMATION,
};
use windows::core::PWSTR;

use super::sys::SidNames;
use crate::util::{MAX_CMDLINE, rate, truncate_utf8};

const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;
const STATUS_BUFFER_TOO_SMALL: i32 = 0xC000_0023_u32 as i32;
const STATUS_BUFFER_OVERFLOW: i32 = 0x8000_0005_u32 as i32;

/// Seconds between the FILETIME epoch (1601) and the Unix epoch.
const FILETIME_UNIX_OFFSET_SECS: u64 = 11_644_473_600;
const FILETIME_PER_SEC: u64 = 10_000_000;

/// `SYSTEM_PROCESS_INFORMATION` with the fields the SDK leaves `Reserved`
/// named (layout from the NT headers; checked against the SDK struct below).
#[repr(C)]
#[allow(dead_code, reason = "full layout; only some fields are read")]
struct ProcessRecord {
    next_entry_offset: u32,
    number_of_threads: u32,
    working_set_private_size: i64,
    hard_fault_count: u32,
    number_of_threads_high_watermark: u32,
    cycle_time: u64,
    create_time: i64,
    user_time: i64,
    kernel_time: i64,
    image_name: UNICODE_STRING,
    base_priority: i32,
    unique_process_id: usize,
    inherited_from_unique_process_id: usize,
    handle_count: u32,
    session_id: u32,
    unique_process_key: usize,
    peak_virtual_size: usize,
    virtual_size: usize,
    page_fault_count: u32,
    peak_working_set_size: usize,
    working_set_size: usize,
    quota_peak_paged_pool_usage: usize,
    quota_paged_pool_usage: usize,
    quota_peak_non_paged_pool_usage: usize,
    quota_non_paged_pool_usage: usize,
    pagefile_usage: usize,
    peak_pagefile_usage: usize,
    private_page_count: usize,
    read_operation_count: i64,
    write_operation_count: i64,
    other_operation_count: i64,
    read_transfer_count: i64,
    write_transfer_count: i64,
    other_transfer_count: i64,
}

const _: () = {
    type Sdk = SYSTEM_PROCESS_INFORMATION;
    assert!(size_of::<ProcessRecord>() == size_of::<Sdk>());
    assert!(offset_of!(ProcessRecord, image_name) == offset_of!(Sdk, ImageName));
    assert!(offset_of!(ProcessRecord, unique_process_id) == offset_of!(Sdk, UniqueProcessId));
    assert!(
        offset_of!(ProcessRecord, inherited_from_unique_process_id) == offset_of!(Sdk, Reserved2)
    );
    assert!(offset_of!(ProcessRecord, working_set_size) == offset_of!(Sdk, WorkingSetSize));
    assert!(offset_of!(ProcessRecord, read_transfer_count) == offset_of!(Sdk, Reserved7) + 24);
};

/// Per-instance state carried between samples.
struct Known {
    create_time: i64,
    cpu_100ns: u64,
    read_bytes: u64,
    write_bytes: u64,
    cmdline: String,
    user: Option<String>,
    epoch: u64,
}

#[derive(Default)]
pub struct ProcTable {
    /// `u64` elements keep the records 8-byte aligned.
    buf: Vec<u64>,
    known: HashMap<u32, Known>,
    last: Option<(Instant, u64)>,
    epoch: u64,
}

impl ProcTable {
    /// Snapshot all processes except the System Idle Process. CPU and I/O
    /// rates cover the time since the previous call; on the first call they
    /// are 0 and `None`. `None` when the kernel query fails.
    pub fn sample(&mut self, sids: &mut SidNames) -> Option<Vec<ProcessRow>> {
        self.query()?;
        let now = Instant::now();
        let now_ft = filetime_now();
        let prev = self.last.replace((now, now_ft));
        let elapsed = prev
            .map(|(t, _)| now.duration_since(t).as_secs_f64())
            .filter(|s| *s > 0.0);
        let prev_ft = prev.map(|(_, ft)| ft);
        self.epoch += 1;
        let epoch = self.epoch;

        let mut rows = Vec::with_capacity(self.known.len() + 16);
        for (rec, threads) in Records::new(&self.buf) {
            let pid = rec.unique_process_id as u32;
            if pid == 0 {
                continue;
            }
            let cpu = (rec.kernel_time.max(0) + rec.user_time.max(0)) as u64;
            let read = rec.read_transfer_count.max(0) as u64;
            let write = rec.write_transfer_count.max(0) as u64;

            let same = self
                .known
                .get(&pid)
                .is_some_and(|k| k.create_time == rec.create_time);
            let base = if same {
                self.known
                    .get(&pid)
                    .map(|k| (k.cpu_100ns, k.read_bytes, k.write_bytes))
            } else {
                // Started after the previous sample: all of its CPU time and
                // I/O fall inside this interval.
                prev_ft
                    .filter(|ft| rec.create_time >= 0 && rec.create_time as u64 >= *ft)
                    .map(|_| (0, 0, 0))
            };
            let (cpu_pct, rd, wr) = match (elapsed, base) {
                (Some(secs), Some((c0, r0, w0))) => (
                    (cpu.saturating_sub(c0) as f64 / (secs * FILETIME_PER_SEC as f64) * 100.0)
                        as f32,
                    Some(rate(read.saturating_sub(r0), secs)),
                    Some(rate(write.saturating_sub(w0), secs)),
                ),
                _ => (0.0, None, None),
            };

            if !same {
                let (cmdline, user) = open_details(pid, rec.create_time, sids);
                self.known.insert(
                    pid,
                    Known {
                        create_time: rec.create_time,
                        cpu_100ns: 0,
                        read_bytes: 0,
                        write_bytes: 0,
                        cmdline,
                        user,
                        epoch,
                    },
                );
            }
            let Some(k) = self.known.get_mut(&pid) else {
                continue;
            };
            k.cpu_100ns = cpu;
            k.read_bytes = read;
            k.write_bytes = write;
            k.epoch = epoch;

            rows.push(ProcessRow {
                pid,
                ppid: match rec.inherited_from_unique_process_id {
                    0 => None,
                    p => Some(p as u32),
                },
                start_time_unix: filetime_to_unix(rec.create_time),
                name: image_name(rec, pid),
                context: ProcessContext::Host,
                user: k.user.clone(),
                state: state_of(threads),
                cpu_pct,
                gpu_pct: None,
                gpu_vram_bytes: None,
                mem_rss_bytes: rec.working_set_size as u64,
                disk_read_bps: rd,
                disk_write_bps: wr,
                threads: Some(rec.number_of_threads),
                cmdline: k.cmdline.clone(),
            });
        }
        self.known.retain(|_, k| k.epoch == epoch);
        Some(rows)
    }

    fn query(&mut self) -> Option<()> {
        if self.buf.is_empty() {
            self.buf = vec![0; 64 * 1024];
        }
        for _ in 0..4 {
            let mut len = 0u32;
            // SAFETY: buffer and its byte length; on success it holds a chain
            // of SYSTEM_PROCESS_INFORMATION records linked by NextEntryOffset.
            let st = unsafe {
                NtQuerySystemInformation(
                    SystemProcessInformation,
                    self.buf.as_mut_ptr().cast(),
                    (self.buf.len() * 8) as u32,
                    &mut len,
                )
            };
            if st.0 == STATUS_INFO_LENGTH_MISMATCH {
                // Headroom for processes started before the retry.
                let want = (len as usize).max(self.buf.len() * 8) / 8 + 8 * 1024;
                self.buf.resize(want, 0);
                continue;
            }
            return st.is_ok().then_some(());
        }
        None
    }
}

/// Walks the record chain in a filled buffer.
struct Records<'a> {
    buf: &'a [u64],
    off: Option<usize>,
}

impl<'a> Records<'a> {
    fn new(buf: &'a [u64]) -> Self {
        Self { buf, off: Some(0) }
    }
}

impl<'a> Iterator for Records<'a> {
    type Item = (&'a ProcessRecord, &'a [SYSTEM_THREAD_INFORMATION]);

    fn next(&mut self) -> Option<Self::Item> {
        let off = self.off?;
        let bytes = self.buf.len() * 8;
        if off + size_of::<ProcessRecord>() > bytes {
            self.off = None;
            return None;
        }
        let base = self.buf.as_ptr().cast::<u8>();
        // SAFETY: in bounds (checked above); the kernel writes 8-byte aligned
        // records at the offsets it links.
        let rec = unsafe { &*base.add(off).cast::<ProcessRecord>() };
        let threads_off = off + size_of::<ProcessRecord>();
        let n = rec.number_of_threads as usize;
        let threads = if threads_off + n * size_of::<SYSTEM_THREAD_INFORMATION>() <= bytes {
            // SAFETY: the thread array directly follows its process record
            // and lies inside the buffer (checked above).
            unsafe {
                std::slice::from_raw_parts(
                    base.add(threads_off).cast::<SYSTEM_THREAD_INFORMATION>(),
                    n,
                )
            }
        } else {
            &[]
        };
        self.off = match rec.next_entry_offset {
            0 => None,
            d => Some(off + d as usize),
        };
        Some((rec, threads))
    }
}

fn image_name(rec: &ProcessRecord, pid: u32) -> String {
    let s = &rec.image_name;
    if s.Buffer.is_null() || s.Length == 0 {
        // The kernel leaves the System process unnamed on some builds.
        return if pid == 4 {
            "System".into()
        } else {
            String::new()
        };
    }
    // SAFETY: the kernel points the name into the same output buffer, which
    // outlives this call; Length is in bytes.
    let w = unsafe { std::slice::from_raw_parts(s.Buffer.0, s.Length as usize / 2) };
    String::from_utf16_lossy(w)
}

/// From the scheduler states of a process's threads, captured with the
/// snapshot (no extra syscalls). Windows has no per-process run state, so
/// this mirrors Linux semantics: any runnable thread means running.
fn state_of(threads: &[SYSTEM_THREAD_INFORMATION]) -> ProcState {
    // KTHREAD_STATE values.
    const READY: u32 = 1;
    const RUNNING: u32 = 2;
    const STANDBY: u32 = 3;
    const WAITING: u32 = 5;
    const DEFERRED_READY: u32 = 7;
    // KWAIT_REASON Suspended / WrSuspended.
    const SUSPENDED: [u32; 2] = [5, 12];

    if threads.is_empty() {
        return ProcState::Other;
    }
    let mut all_suspended = true;
    for t in threads {
        match t.ThreadState {
            READY | RUNNING | STANDBY | DEFERRED_READY => return ProcState::Running,
            WAITING if SUSPENDED.contains(&t.WaitReason) => {}
            _ => all_suspended = false,
        }
    }
    if all_suspended {
        ProcState::Stopped
    } else {
        ProcState::Sleeping
    }
}

/// Same conversion as sysinfo (whole seconds, truncated), so start times
/// compare equal with `sysinfo::Process::start_time`.
fn filetime_to_unix(ft: i64) -> u64 {
    (ft.max(0) as u64 / FILETIME_PER_SEC).saturating_sub(FILETIME_UNIX_OFFSET_SECS)
}

fn filetime_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64
}

fn filetime_now() -> u64 {
    // SAFETY: no preconditions.
    filetime_u64(unsafe { GetSystemTimeAsFileTime() })
}

/// Closes the handle on drop.
struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: owned handle, closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn creation_time(h: HANDLE) -> Option<u64> {
    let (mut c, mut e, mut k, mut u) = Default::default();
    // SAFETY: valid handle and out-params.
    unsafe { GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) }.ok()?;
    Some(filetime_u64(c))
}

/// Command line and owner of a newly seen process. Both stay empty/`None`
/// when the process cannot be opened (protected processes, and services
/// owned by other accounts unless the agent is elevated).
fn open_details(pid: u32, create_time: i64, sids: &mut SidNames) -> (String, Option<String>) {
    // SAFETY: plain handle open, closed by the guard.
    let Ok(h) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return (String::new(), None);
    };
    let h = Handle(h);
    // The PID may have been reused between the snapshot and the open.
    if creation_time(h.0) != Some(create_time as u64) {
        return (String::new(), None);
    }
    let cmdline = command_line(h.0)
        .map(|s| truncate_utf8(s, MAX_CMDLINE))
        .unwrap_or_default();
    (cmdline, token_user(h.0, sids))
}

fn command_line(h: HANDLE) -> Option<String> {
    let mut buf: Vec<u64> = vec![0; 512];
    for _ in 0..3 {
        let mut len = 0u32;
        // SAFETY: buffer and its byte length; on success it starts with a
        // UNICODE_STRING whose Buffer points into the same allocation.
        let st: NTSTATUS = unsafe {
            NtQueryInformationProcess(
                h,
                ProcessCommandLineInformation,
                buf.as_mut_ptr().cast(),
                (buf.len() * 8) as u32,
                &mut len,
            )
        };
        if matches!(
            st.0,
            STATUS_INFO_LENGTH_MISMATCH | STATUS_BUFFER_TOO_SMALL | STATUS_BUFFER_OVERFLOW
        ) && len as usize > buf.len() * 8
        {
            buf.resize((len as usize).div_ceil(8), 0);
            continue;
        }
        if st.is_err() {
            return None;
        }
        // SAFETY: success leaves a UNICODE_STRING at the start of `buf`.
        let us = unsafe { &*buf.as_ptr().cast::<UNICODE_STRING>() };
        if us.Buffer.is_null() || us.Length == 0 {
            return Some(String::new());
        }
        // SAFETY: points into `buf`; Length is in bytes.
        let w = unsafe { std::slice::from_raw_parts(us.Buffer.0, us.Length as usize / 2) };
        return Some(
            String::from_utf16_lossy(w)
                .trim_end_matches('\0')
                .trim()
                .to_string(),
        );
    }
    None
}

fn token_user(h: HANDLE, sids: &mut SidNames) -> Option<String> {
    let mut token = HANDLE::default();
    // SAFETY: valid process handle; token closed by the guard.
    unsafe { OpenProcessToken(h, TOKEN_QUERY, &mut token) }.ok()?;
    let token = Handle(token);
    // TOKEN_USER plus a SID (at most 68 bytes).
    let mut buf = [0u64; 32];
    let mut len = 0u32;
    // SAFETY: buffer with its byte size.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            (buf.len() * 8) as u32,
            &mut len,
        )
    }
    .ok()?;
    // SAFETY: success leaves a TOKEN_USER whose SID points into `buf`.
    let tu = unsafe { &*buf.as_ptr().cast::<TOKEN_USER>() };
    sids.name_for_psid(tu.User.Sid)
}

/// Terminate `pid` if its start time (whole Unix seconds) still matches.
/// The identity check and `TerminateProcess` use the same handle, so a PID
/// recycled after the check cannot be hit.
pub fn terminate(pid: u32, start_time_unix: u64) -> Result<String, String> {
    let (h, name) = open_checked(
        pid,
        start_time_unix,
        PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
    )?;
    // SAFETY: valid handle opened with PROCESS_TERMINATE.
    match unsafe { TerminateProcess(h.0, 1) } {
        Ok(()) => Ok(format!("terminated {name} ({pid})")),
        Err(_) => Err(format!(
            "could not terminate {name} ({pid}): access denied or it already exited"
        )),
    }
}

/// Open `pid` with `access` after every identity and safety check that
/// guards termination, returning the handle and the process name.
fn open_checked(
    pid: u32,
    start_time_unix: u64,
    access: windows::Win32::System::Threading::PROCESS_ACCESS_RIGHTS,
) -> Result<(Handle, String), String> {
    // SAFETY: plain handle open, closed by the guard.
    let h = match unsafe { OpenProcess(access, false, pid) } {
        Ok(h) => Handle(h),
        Err(e) if e.code() == ERROR_INVALID_PARAMETER.to_hresult() => {
            return Err(format!("process {pid} no longer exists"));
        }
        Err(e) => {
            return Err(format!(
                "could not open process {pid} to terminate it: {}",
                e.message()
            ));
        }
    };
    let mut code = 0u32;
    // SAFETY: valid handle and out value.
    if unsafe { GetExitCodeProcess(h.0, &mut code) }.is_ok() && code != STILL_ACTIVE.0 as u32 {
        return Err(format!("process {pid} no longer exists"));
    }
    let start = creation_time(h.0).map(|ft| filetime_to_unix(ft as i64));
    if start != Some(start_time_unix) {
        return Err(format!(
            "PID {pid} now belongs to a different process (start time changed); nothing was terminated"
        ));
    }
    let path = exe_path(h.0);
    let name = path
        .as_deref()
        .and_then(|p| p.rsplit(['\\', '/']).next())
        .map(str::to_string)
        .unwrap_or_else(|| "process".into());
    if let Some(why) = path.as_deref().and_then(essential_system_image) {
        return Err(format!("{name} ({pid}) {why}; nothing was terminated"));
    }
    // Terminating a critical process (csrss, wininit, smss, services, lsass,
    // ...) bugchecks the machine. Refuse those, and refuse when it is unknown.
    match is_critical(h.0) {
        Some(false) => {}
        Some(true) => {
            return Err(format!(
                "{name} ({pid}) is a critical system process; terminating it would crash Windows"
            ));
        }
        None => {
            return Err(format!(
                "cannot tell whether {name} ({pid}) is a critical system process; nothing was terminated"
            ));
        }
    }
    Ok((h, name))
}

fn is_critical(h: HANDLE) -> Option<bool> {
    let mut critical = windows::core::BOOL(0);
    // SAFETY: valid handle with query rights and an out value.
    unsafe { IsProcessCritical(h, &mut critical) }.ok()?;
    Some(critical.as_bool())
}

/// Whether `pid` is a critical system process. `None` when it cannot be
/// opened (exited, or no rights).
#[cfg(test)]
fn pid_is_critical(pid: u32) -> Option<bool> {
    // SAFETY: plain handle open, closed by the guard.
    let h = Handle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?);
    is_critical(h.0)
}

fn exe_path(h: HANDLE) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: buffer with its length in characters.
    unsafe { QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len) }
        .ok()?;
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}

/// System processes whose termination restarts or destabilizes Windows
/// even though not all of them are flagged critical (lsass is not, yet
/// Windows restarts a minute after it exits; svchost hosts services such as
/// DcomLaunch whose failure action is a reboot). Matched by full path in
/// System32 so that user programs with the same names are unaffected.
fn essential_system_image(path: &str) -> Option<&'static str> {
    let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let (dir, file) = path.rsplit_once(['\\', '/'])?;
    let system32 = format!(r"{windir}\System32");
    if !dir.eq_ignore_ascii_case(&system32) {
        return None;
    }
    let file = file.to_ascii_lowercase();
    match file.as_str() {
        "svchost.exe" => Some(
            "hosts Windows services, some of which restart the computer when their host \
             is terminated; stop the service itself instead (services.msc or `sc stop`)",
        ),
        "lsass.exe" | "lsaiso.exe" | "winlogon.exe" | "wininit.exe" | "csrss.exe" | "smss.exe"
        | "services.exe" => Some(
            "is an essential Windows process; terminating it would restart or crash the computer",
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread(state: u32, wait_reason: u32) -> SYSTEM_THREAD_INFORMATION {
        SYSTEM_THREAD_INFORMATION {
            ThreadState: state,
            WaitReason: wait_reason,
            ..Default::default()
        }
    }

    #[test]
    fn essential_images_are_matched_by_path() {
        let windir = std::env::var("SystemRoot").unwrap();
        let sys = |f: &str| format!(r"{windir}\System32\{f}");
        assert!(essential_system_image(&sys("lsass.exe")).is_some());
        assert!(essential_system_image(&sys("LSASS.EXE")).is_some());
        assert!(essential_system_image(&sys("svchost.exe")).is_some());
        assert!(essential_system_image(&sys("notepad.exe")).is_none());
        assert!(essential_system_image(r"C:\Users\x\lsass.exe").is_none());
        assert!(essential_system_image(&format!(r"{windir}\SysWOW64\svchost.exe")).is_none());
    }

    /// The full termination checks against real system processes, through
    /// a query-only handle: even a failing check cannot terminate anything.
    /// Elevated, every one of them must be refused by a safety check (not
    /// merely fail to open); unelevated, opening fails first.
    #[test]
    fn system_processes_fail_the_termination_checks() {
        let mut sys = sysinfo::System::new();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        let names = [
            "lsass.exe",
            "csrss.exe",
            "wininit.exe",
            "services.exe",
            "smss.exe",
            "winlogon.exe",
            "svchost.exe",
        ];
        let mut checked = 0;
        for p in sys.processes().values() {
            let n = p.name().to_string_lossy().to_ascii_lowercase();
            if !names.contains(&n.as_str()) {
                continue;
            }
            let pid = p.pid().as_u32();
            let r = open_checked(pid, p.start_time(), PROCESS_QUERY_LIMITED_INFORMATION);
            let msg = r.as_ref().err().cloned().unwrap_or_default();
            if n != "svchost.exe" || checked < 2 {
                eprintln!("{n} ({pid}): {msg}");
            }
            assert!(r.is_err(), "{n} ({pid}) passed the termination checks");
            checked += 1;
        }
        assert!(checked > 0);
        // An ordinary process passes them.
        let mut child = std::process::Command::new("cmd")
            .args(["/c", "ping -n 30 127.0.0.1 >nul"])
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        let start = sys
            .process(sysinfo::Pid::from_u32(child.id()))
            .unwrap()
            .start_time();
        assert!(open_checked(child.id(), start, PROCESS_QUERY_LIMITED_INFORMATION).is_ok());
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn critical_process_predicate() {
        // Read-only: never terminates anything.
        assert_eq!(pid_is_critical(std::process::id()), Some(false));
        // wininit is always critical; it can be opened only when elevated.
        let mut sys = sysinfo::System::new();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        let wininit = sys
            .processes()
            .values()
            .find(|p| p.name().eq_ignore_ascii_case("wininit.exe"))
            .map(|p| p.pid().as_u32())
            .expect("wininit.exe is running");
        let r = pid_is_critical(wininit);
        eprintln!("wininit ({wininit}) critical: {r:?}");
        assert!(r != Some(false), "wininit reported as not critical");
        for name in [
            "lsass.exe",
            "csrss.exe",
            "services.exe",
            "smss.exe",
            "explorer.exe",
        ] {
            for p in sys
                .processes()
                .values()
                .filter(|p| p.name().eq_ignore_ascii_case(name))
            {
                let pid = p.pid().as_u32();
                eprintln!("{name} ({pid}) critical: {:?}", pid_is_critical(pid));
            }
        }
    }

    #[test]
    fn states_from_threads() {
        assert_eq!(state_of(&[]), ProcState::Other);
        assert_eq!(state_of(&[thread(5, 6), thread(2, 0)]), ProcState::Running);
        assert_eq!(
            state_of(&[thread(5, 6), thread(5, 13)]),
            ProcState::Sleeping
        );
        assert_eq!(state_of(&[thread(5, 5), thread(5, 5)]), ProcState::Stopped);
        assert_eq!(state_of(&[thread(5, 5), thread(5, 6)]), ProcState::Sleeping);
    }

    #[test]
    fn filetime_conversion_matches_unix() {
        // 2024-01-01T00:00:00Z
        let ft = (1_704_067_200 + FILETIME_UNIX_OFFSET_SECS as i64) * FILETIME_PER_SEC as i64;
        assert_eq!(filetime_to_unix(ft), 1_704_067_200);
        assert_eq!(filetime_to_unix(ft + 9_999_999), 1_704_067_200);
        assert_eq!(filetime_to_unix(0), 0);
    }

    #[test]
    fn live_table_matches_sysinfo() {
        use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

        let mut table = ProcTable::default();
        let mut sids = SidNames::default();
        let first = table.sample(&mut sids).expect("NtQuerySystemInformation");
        assert!(first.iter().all(|p| p.pid != 0));
        assert!(first.iter().all(|p| p.disk_read_bps.is_none()));
        std::thread::sleep(std::time::Duration::from_millis(300));
        // Burn some CPU so our own row reports a non-zero share.
        let t = Instant::now();
        while t.elapsed().as_millis() < 100 {
            std::hint::black_box(0u64);
        }
        let rows = table.sample(&mut sids).expect("second sample");

        let me = std::process::id();
        let row = rows.iter().find(|p| p.pid == me).expect("own process");
        assert!(row.cpu_pct > 1.0, "cpu {}", row.cpu_pct);
        assert!(row.mem_rss_bytes > 0);
        assert!(row.threads.unwrap_or(0) >= 1);
        assert!(row.user.is_some(), "own process has an owner");
        assert!(row.cmdline.contains("flanager_collect"), "{}", row.cmdline);
        assert!(row.disk_read_bps.is_some());
        assert_eq!(row.state, ProcState::Running);

        let mut sys = System::new();
        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing().with_user(UpdateKind::Always),
        );
        let sp = sys.process(Pid::from_u32(me)).expect("sysinfo sees us");
        assert_eq!(row.start_time_unix, sp.start_time());
        assert_eq!(row.name, sp.name().to_string_lossy());
        assert_eq!(row.ppid, sp.parent().map(|p| p.as_u32()));
        // Every process sysinfo could open has the same start time here.
        let by_pid: HashMap<u32, &ProcessRow> = rows.iter().map(|r| (r.pid, r)).collect();
        for (pid, p) in sys.processes() {
            if p.start_time() == 0 {
                continue;
            }
            if let Some(r) = by_pid.get(&pid.as_u32())
                && r.name == p.name().to_string_lossy()
            {
                assert!(
                    r.start_time_unix.abs_diff(p.start_time()) <= 1,
                    "{} {}: {} vs {}",
                    r.pid,
                    r.name,
                    r.start_time_unix,
                    p.start_time()
                );
            }
        }
        assert!(rows.len().abs_diff(sys.processes().len()) < 20);
    }

    #[test]
    fn terminate_checks_identity() {
        let mut child = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", "Start-Sleep -Seconds 30"])
            .spawn()
            .expect("spawn");
        let pid = child.id();
        let err = terminate(pid, 1).unwrap_err();
        assert!(err.contains("different process"), "{err}");
        let mut table = ProcTable::default();
        let rows = table.sample(&mut SidNames::default()).unwrap();
        let start = rows.iter().find(|r| r.pid == pid).unwrap().start_time_unix;
        let msg = terminate(pid, start).unwrap();
        assert!(msg.contains("powershell"), "{msg}");
        let _ = child.wait();
        let err = terminate(pid, start).unwrap_err();
        assert!(err.contains("no longer exists"), "{err}");
    }
}
