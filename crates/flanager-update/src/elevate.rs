//! Ask the operating system to run the privileged step for the desktop app.
//! The user sees the system's own elevation prompt (UAC or polkit), for the
//! installed program, not for anything in a user-writable directory.

use std::path::Path;

use crate::installed::{Component, Layout};

/// Set for the program started by [`restart_after_update`], so it knows to
/// report the result.
pub const RESTARTED_ENV: &str = "FLANAGER_RESTARTED";

/// Prompt, then verify and start installing the release staged in `spool`.
/// On Windows the installer waits for this process to exit; call
/// [`restart_after_update`] and quit. On Linux the update is complete.
pub fn install(spool: &Path) -> Result<(), String> {
    let program = Layout::system().program(Component::Desktop);
    run_elevated(&program, spool)
}

#[cfg(target_os = "linux")]
fn run_elevated(program: &Path, spool: &Path) -> Result<(), String> {
    let manual = format!(
        "Run: sudo {} update apply --spool {}",
        program.display(),
        spool.display()
    );
    let out = std::process::Command::new("/usr/bin/pkexec")
        .arg(program)
        .args(["update", "apply", "--spool"])
        .arg(spool)
        .output()
        .map_err(|e| format!("cannot ask for administrator rights ({e}). {manual}"))?;
    match out.status.code() {
        Some(0) => Ok(()),
        Some(126) => Err("The update was cancelled".into()),
        Some(127) => Err(format!("Administrator rights were refused. {manual}")),
        _ => {
            let text = String::from_utf8_lossy(&out.stderr);
            Err(text.trim().trim_start_matches("error: ").to_string())
        }
    }
}

/// Replace this process with the updated program.
#[cfg(target_os = "linux")]
pub fn restart_after_update(args: &[String]) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    let program = Layout::system().program(Component::Desktop);
    let e = std::process::Command::new(program)
        .args(args)
        .env(RESTARTED_ENV, "1")
        .exec();
    Err(format!("cannot restart flanager: {e}"))
}

#[cfg(windows)]
fn run_elevated(program: &Path, spool: &Path) -> Result<(), String> {
    use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED};
    use windows::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
    use windows::Win32::UI::Shell::{
        SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
    use windows::core::{HSTRING, PCWSTR, w};
    // Windows paths cannot contain quotes, and `spool` has no trailing
    // backslash that would escape the closing one.
    let args = HSTRING::from(format!(
        "update apply --spool \"{}\" --wait-pid {}",
        spool.display(),
        std::process::id()
    ));
    let program = HSTRING::from(program);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(program.as_ptr()),
        lpParameters: PCWSTR(args.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    let mut code = 1u32;
    // SAFETY: the strings outlive the call; the process handle is closed.
    unsafe {
        if let Err(e) = ShellExecuteExW(&mut info) {
            return Err(if e.code() == ERROR_CANCELLED.to_hresult() {
                "The update was cancelled".into()
            } else {
                format!("cannot ask for administrator rights: {}", e.message())
            });
        }
        WaitForSingleObject(info.hProcess, INFINITE);
        let _ = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
    }
    if code == 0 {
        return Ok(());
    }
    Err(crate::apply::read_outcome(&Layout::system())
        .filter(|o| !o.ok)
        .map_or("The update could not be prepared".into(), |o| o.message))
}

/// Leave a small unelevated process behind that opens the app again once
/// the installer is done. The caller must exit now.
#[cfg(windows)]
pub fn restart_after_update(args: &[String]) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use windows::Win32::System::Threading::CREATE_NO_WINDOW;
    let work = Layout::system().work;
    std::process::Command::new(work.join("updater.exe"))
        .args(["update", "relaunch", "--"])
        .args(args)
        .env(RESTARTED_ENV, "1")
        .current_dir(&work)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("cannot schedule the restart: {e}"))
}
