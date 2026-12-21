//! Optional local-only sensor service. No network listener, config or actions.
use super::*;
use std::sync::mpsc;

pub(super) const NAME: &str = "flanager-sensors";
const EXE: &str = "flanager-sensors.exe";
const NEW_EXE: &str = "flanager-sensors.new.exe";
const OLD_EXE: &str = "flanager-sensors.old.exe";

// Only after checking the service is absent and its install directory protected.
// Unlink stale copies without following links or overwriting another inode.
fn create_binary(target: &Path) -> std::io::Result<std::fs::File> {
    match std::fs::remove_file(target) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e),
    }
    std::fs::File::create_new(target)
}

#[test]
fn reinstall_replaces_leftover_without_truncating_links() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().to_owned();
    let old = dir.join("old");
    let target = dir.join(EXE);
    std::fs::write(&old, "previous").unwrap();
    std::fs::hard_link(&old, &target).unwrap();
    drop(create_binary(&target).unwrap());
    assert_eq!(std::fs::read(&old).unwrap(), b"previous");
    assert_eq!(std::fs::metadata(target).unwrap().len(), 0);
}

pub fn install() -> Result<(), ServiceError> {
    if !flanager_collect::ryzen_installed() {
        return Err(ServiceError::Config(
            "Install a supported Ryzen sensor provider first".into(),
        ));
    }
    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .map_err(|e| access_error("cannot install sensors", e))?;
    for name in [NAME, SERVICE_NAME] {
        require_absent(&manager, name)?;
    }
    install_reader(&manager).map_err(ServiceError::Failed)
}

/// Called by the desktop package after it replaced the program: bring an
/// installed sensor service to the same version. Does nothing without one.
/// The registration stays, and so does the old program if the new one does
/// not start.
pub fn upgrade() -> Result<(), String> {
    if !present()? {
        return Ok(());
    }
    let (_manager, service) = open_own(
        ServiceAccess::QUERY_STATUS
            | ServiceAccess::QUERY_CONFIG
            | ServiceAccess::STOP
            | ServiceAccess::START,
    )?;
    let dir = protected_dir()?;
    let target = dir.join(EXE);
    let (new, old) = (dir.join(NEW_EXE), dir.join(OLD_EXE));
    copy_self(&new)?;
    let was_running = match stop_and_wait(&service) {
        Ok(running) => running,
        Err(e) => {
            let _ = std::fs::remove_file(&new);
            return Err(e.to_string());
        }
    };
    let result = swap(&target, &new, &old, || {
        if was_running {
            start_and_wait(&service)
        } else {
            Ok(())
        }
    });
    match result {
        Ok(()) => {
            println!("Updated {NAME}");
            Ok(())
        }
        Err(e) if was_running => {
            // Stopped by us, or failed with the new program.
            match stop_and_wait(&service)
                .map_err(|e| e.to_string())
                .and_then(|_| start_and_wait(&service))
            {
                Ok(()) => Err(format!("{e}. The previous sensor service keeps running")),
                Err(again) => Err(format!("{e}. Starting the previous one failed: {again}")),
            }
        }
        Err(e) => Err(e),
    }
}

/// Put `new` in place of `target`, and the old file back if `check` fails.
fn swap(
    target: &Path,
    new: &Path,
    old: &Path,
    check: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let fail = |e: std::io::Error| format!("cannot replace {}: {e}", target.display());
    // Renaming works even while the stopped process still lets go of its file.
    let swapped = std::fs::rename(target, old)
        .and_then(|()| {
            std::fs::rename(new, target).inspect_err(|_| {
                let _ = std::fs::rename(old, target);
            })
        })
        .map_err(fail);
    if let Err(e) = swapped {
        let _ = std::fs::remove_file(new);
        return Err(e);
    }
    let result = check();
    if result.is_err() {
        std::fs::rename(target, new)
            .and_then(|()| std::fs::rename(old, target))
            .map_err(fail)?;
    }
    let _ = remove_soon(if result.is_err() { new } else { old });
    result
}

#[test]
fn a_failed_swap_keeps_the_previous_program() {
    let temp = tempfile::tempdir().unwrap();
    let path = |n: &str| temp.path().join(n);
    let (target, new, old) = (path("t"), path("n"), path("o"));
    for (works, left) in [(false, "1"), (true, "2")] {
        std::fs::write(&target, "1").unwrap();
        std::fs::write(&new, "2").unwrap();
        let r = swap(&target, &new, &old, || {
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "2");
            if works { Ok(()) } else { Err("no".into()) }
        });
        assert_eq!(r.is_ok(), works);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), left);
        assert!(!new.exists() && !old.exists());
    }
}

/// Delete a program whose process has just ended.
fn remove_soon(path: &Path) -> std::io::Result<()> {
    let mut result = Ok(());
    for _ in 0..30 {
        result = std::fs::remove_file(path);
        match &result {
            Ok(()) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    result
}

/// Called by the desktop package before it is removed.
pub fn uninstall_if_present() -> Result<(), String> {
    flanager_update::apply::cleanup(flanager_update::Component::Desktop);
    if present()? { uninstall() } else { Ok(()) }
}

fn present() -> Result<bool, String> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .map_err(|e| access_error("cannot check local sensors", e).to_string())?;
    match manager.open_service(NAME, ServiceAccess::QUERY_STATUS) {
        Ok(_) => Ok(true),
        Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(1060) => Ok(false),
        Err(e) => Err(access_error("cannot check local sensors", e).to_string()),
    }
}

/// The service directory, once it is known that only administrators can
/// change it.
fn protected_dir() -> Result<PathBuf, String> {
    let dir = install_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    if winsec::users_can_add_to(&dir)? || winsec::writable_by_users(&dir, Use::Data)?.is_some() {
        return Err("unprotected sensor service folder".into());
    }
    Ok(dir)
}

/// Copy the running program to `target`, leaving nothing behind on failure.
fn copy_self(target: &Path) -> Result<(), String> {
    let mut source = std::fs::File::open(std::env::current_exe().map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    let mut file = create_binary(target).map_err(|e| format!("{}: {e}", target.display()))?;
    let copied = std::io::copy(&mut source, &mut file).map_err(|e| e.to_string());
    drop(file);
    copied
        .and_then(
            |_| match winsec::writable_by_users(target, Use::Executable)? {
                Some(reason) => Err(reason),
                None => Ok(()),
            },
        )
        .inspect_err(|_| {
            let _ = std::fs::remove_file(target);
        })
}

fn start_and_wait(service: &Service) -> Result<(), String> {
    service.start::<&str>(&[]).map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline {
        let status = service.query_status().map_err(|e| e.to_string())?;
        match status.current_state {
            ServiceState::Running => return Ok(()),
            ServiceState::Stopped => break,
            _ => std::thread::sleep(Duration::from_millis(150)),
        }
    }
    Err("local sensor service failed to start. Check the Application event log for flanager-sensors".into())
}

fn install_reader(manager: &ServiceManager) -> Result<(), String> {
    let target = protected_dir()?.join(EXE);
    copy_self(&target)?;
    let install = || -> Result<_, String> {
        let info = ServiceInfo {
            name: NAME.into(),
            display_name: "Flanager local sensors".into(),
            service_type: ServiceType::OWN_PROCESS,
            start_type: ServiceStartType::AutoStart,
            error_control: ServiceErrorControl::Normal,
            executable_path: target.clone(),
            launch_arguments: vec!["sensors".into(), "serve".into()],
            dependencies: vec![],
            account_name: None,
            account_password: None,
        };
        manager
            .create_service(
                &info,
                ServiceAccess::START
                    | ServiceAccess::STOP
                    | ServiceAccess::DELETE
                    | ServiceAccess::QUERY_STATUS
                    | ServiceAccess::CHANGE_CONFIG,
            )
            .map_err(|e| access_error("cannot register sensors", e).to_string())
    };
    let service = install().inspect_err(|_| {
        let _ = std::fs::remove_file(&target);
    })?;
    let _ = service.set_description(
        "Provides local CPU sensor readings to Flanager on demand. No network listener.",
    );
    if let Err(e) = start_and_wait(&service) {
        if let Err(cleanup) = remove_service(manager, NAME, service) {
            return Err(format!("{e}. Cleanup incomplete: {cleanup}"));
        }
        let _ = std::fs::remove_file(target);
        return Err(e);
    }
    println!("Installed and started {NAME}");
    Ok(())
}

/// Open the installed sensor service, refusing one that runs something else.
/// `access` must include `QUERY_CONFIG`.
fn open_own(access: ServiceAccess) -> Result<(ServiceManager, Service), String> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .map_err(|e| e.to_string())?;
    let service = manager
        .open_service(NAME, access)
        .map_err(|e| access_error("cannot open local sensors", e).to_string())?;
    let path = service
        .query_config()
        .map_err(|e| e.to_string())?
        .executable_path;
    let target = install_dir().join(EXE);
    if !program_of(&path.to_string_lossy())
        .as_os_str()
        .eq_ignore_ascii_case(target.as_os_str())
    {
        return Err("unexpected sensor service executable".into());
    }
    Ok((manager, service))
}

pub fn uninstall() -> Result<(), String> {
    let (manager, service) = open_own(
        ServiceAccess::QUERY_STATUS
            | ServiceAccess::STOP
            | ServiceAccess::DELETE
            | ServiceAccess::QUERY_CONFIG,
    )?;
    remove_service(&manager, NAME, service).map_err(|e| e.to_string())?;
    let target = install_dir().join(EXE);
    remove_soon(&target)
        .map_err(|_| format!("service removed but {} is still in use", target.display()))
}

define_windows_service!(ffi_sensors, main);
pub fn dispatch() -> Result<(), String> {
    service_dispatcher::start(NAME, ffi_sensors).map_err(|e| e.to_string())
}

fn main(_args: Vec<OsString>) {
    let (tx, rx) = mpsc::channel();
    let Ok(status) = service_control_handler::register(NAME, move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            let _ = tx.send(());
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    }) else {
        return;
    };
    let set = |state, code| {
        let _ = status.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: if state == ServiceState::Running {
                ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
            } else {
                ServiceControlAccept::empty()
            },
            exit_code: ServiceExitCode::Win32(code),
            checkpoint: 0,
            wait_hint: Duration::from_secs(5),
            process_id: None,
        });
    };
    let run = || -> Result<(), String> {
        let _ = winsec::limit_own_resources(MEMORY_LIMIT);
        let mut service = flanager_collect::SensorService::open()?;
        set(ServiceState::Running, 0);
        while let Err(mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(service.tick()?) {}
        Ok(())
    };
    let result = run();
    if let Err(message) = &result {
        log_failure(message);
    }
    set(ServiceState::Stopped, u32::from(result.is_err()));
}

// No console under SCM. Use the Application log without creating files as SYSTEM.
fn log_failure(message: &str) {
    use windows::Win32::System::EventLog::{
        DeregisterEventSource, EVENTLOG_ERROR_TYPE, RegisterEventSourceW, ReportEventW,
    };
    use windows::core::{HSTRING, PCWSTR};
    let text = HSTRING::from(message);
    // SAFETY: strings live through the synchronous calls. Deregister the
    // source handle even if the log is unavailable or full.
    unsafe {
        if let Ok(source) = RegisterEventSourceW(None, &HSTRING::from(NAME)) {
            let _ = ReportEventW(
                source,
                EVENTLOG_ERROR_TYPE,
                0,
                1,
                None,
                0,
                Some(&[PCWSTR(text.as_ptr())]),
                None,
            );
            let _ = DeregisterEventSource(source);
        }
    }
}
