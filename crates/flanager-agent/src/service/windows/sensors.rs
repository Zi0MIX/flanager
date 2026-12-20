//! Optional local-only sensor service. No network listener, config or actions.
use super::*;
use std::sync::mpsc;

pub(super) const NAME: &str = "flanager-sensors";
const EXE: &str = "flanager-sensors.exe";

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

fn install_reader(manager: &ServiceManager) -> Result<(), String> {
    let dir = install_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    if winsec::users_can_add_to(&dir)? || winsec::writable_by_users(&dir, Use::Data)?.is_some() {
        return Err("unprotected sensor service folder".into());
    }
    let target = dir.join(EXE);
    let mut source = std::fs::File::open(std::env::current_exe().map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    let mut file = create_binary(&target).map_err(|e| format!("{}: {e}", target.display()))?;
    let install = || -> Result<_, String> {
        std::io::copy(&mut source, &mut file).map_err(|e| e.to_string())?;
        drop(file);
        if let Some(reason) = winsec::writable_by_users(&target, Use::Executable)? {
            return Err(reason);
        }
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
    let start = || -> Result<(), String> {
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
    };
    if let Err(e) = start() {
        if let Err(cleanup) = remove_service(manager, NAME, service) {
            return Err(format!("{e}. Cleanup incomplete: {cleanup}"));
        }
        let _ = std::fs::remove_file(target);
        return Err(e);
    }
    println!("Installed and started {NAME}");
    Ok(())
}

pub fn uninstall() -> Result<(), String> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .map_err(|e| e.to_string())?;
    let service = manager
        .open_service(
            NAME,
            ServiceAccess::QUERY_STATUS
                | ServiceAccess::STOP
                | ServiceAccess::DELETE
                | ServiceAccess::QUERY_CONFIG,
        )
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
    remove_service(&manager, NAME, service).map_err(|e| e.to_string())?;
    for _ in 0..30 {
        match std::fs::remove_file(&target) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    Err(format!(
        "service removed but {} is still in use",
        target.display()
    ))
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
