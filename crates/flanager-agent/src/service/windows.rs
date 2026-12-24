//! Windows Service registration and the SCM entry point.

use std::ffi::OsString;
use std::sync::Arc;
use std::time::{Duration, Instant};

use std::path::{Path, PathBuf};

use windows_service::service::{
    Service, ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept,
    ServiceErrorControl, ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod,
    ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};

use super::winsec::{self, Use};
use super::{InstallOptions, SERVICE_NAME, ServiceError, run_cmd};
use crate::AgentConfig;

#[cfg(target_arch = "x86_64")]
pub mod sensors;

const DISPLAY_NAME: &str = "flanager agent";
const DESCRIPTION: &str = "Serves live system metrics to flanager desktop clients over mutual TLS (read-only unless allow_actions = true).";
const FIREWALL_RULE: &str = "flanager agent";

fn access_error(action: &str, e: windows_service::Error) -> ServiceError {
    let text = e.to_string();
    let denied = matches!(&e, windows_service::Error::Winapi(io) if io.raw_os_error() == Some(5));
    if denied {
        ServiceError::NotPrivileged(format!(
            "{action}: access denied; run this from an elevated (Administrator) terminal"
        ))
    } else {
        ServiceError::Failed(format!("{action}: {text}"))
    }
}

/// Where `install` puts the binary when it is not already somewhere only
/// administrators can write.
fn install_dir() -> PathBuf {
    let pf = std::env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into());
    Path::new(&pf).join("flanager")
}

/// Commit limit for the service process (see `winsec::limit_own_resources`).
const MEMORY_LIMIT: usize = 512 << 20;

/// Refuse config and TLS files that ordinary users could change: the
/// service would trust whatever they put there, with SYSTEM rights.
fn check_data_files(config: &Path, cfg: &AgentConfig) -> Result<(), ServiceError> {
    let files = [
        ("config", config),
        ("CA certificate", cfg.tls.ca_cert.as_path()),
        ("certificate", cfg.tls.cert.as_path()),
        ("private key", cfg.tls.key.as_path()),
    ];
    for (what, path) in files {
        let abs = super::absolute(path);
        match winsec::writable_by_users(&abs, Use::Data) {
            Ok(None) => {}
            Ok(Some(why)) => {
                return Err(ServiceError::Config(format!(
                    "the {what} {} is not protected ({why}). \
                     The service runs as SYSTEM, so keep its files where only administrators \
                     can write, such as C:\\ProgramData\\flanager (the default).",
                    abs.display()
                )));
            }
            Err(e) => return Err(ServiceError::Config(format!("refusing to install: {e}"))),
        }
    }
    Ok(())
}

/// The program in a service command line as the service manager stores it:
/// `"C:\path with spaces\x.exe" args` or `C:\path\x.exe args`.
fn program_of(command_line: &str) -> PathBuf {
    let s = command_line.trim_start();
    let program = match s.strip_prefix('"') {
        Some(rest) => rest.split('"').next().unwrap_or(rest),
        None => s.split(' ').next().unwrap_or(s),
    };
    PathBuf::from(program)
}

/// The program and configuration of the registered service.
pub(super) fn prepare_restart() -> Result<(PathBuf, PathBuf), ServiceError> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .map_err(|e| access_error("cannot open the service manager", e))?;
    // Fail here without the rights that are needed later.
    let access = ServiceAccess::QUERY_CONFIG
        | ServiceAccess::CHANGE_CONFIG
        | ServiceAccess::START
        | ServiceAccess::STOP;
    let service = match manager.open_service(SERVICE_NAME, access) {
        Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(1060) => {
            return Err(ServiceError::Failed(
                "no flanager agent service is installed here; `flanager-agent agent install` sets it up"
                    .into(),
            ));
        }
        r => r.map_err(|e| access_error("cannot restart the agent", e))?,
    };
    let command = service
        .query_config()
        .map_err(|e| access_error("cannot read the service configuration", e))?
        .executable_path;
    let command = command.to_string_lossy();
    let config = config_of(&command).unwrap_or_else(crate::config::default_path);
    Ok((program_of(&command), config))
}

/// After a failed restart: nobody may be there to start the service.
pub(super) fn start_again() -> Result<(), ServiceError> {
    let service = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .and_then(|m| {
            m.open_service(
                SERVICE_NAME,
                ServiceAccess::QUERY_STATUS | ServiceAccess::START,
            )
        })
        .map_err(|e| access_error("cannot open the service", e))?;
    wait_for(
        Duration::from_secs(30),
        "the agent service does not start",
        || {
            let state = service
                .query_status()
                .map_err(|e| access_error("cannot read the service state", e))?
                .current_state;
            if state == ServiceState::Stopped {
                let _ = service.start::<&str>(&[]);
            }
            Ok(state == ServiceState::Running)
        },
    )
}

/// Run `restart` outside this service's job object, which ends with it.
pub(super) fn launch_restart(cfg: &AgentConfig) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use windows::Win32::System::Threading::{CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW};
    check_data_files(&cfg.path, cfg).map_err(|e| e.to_string())?;
    let fail = |e: std::io::Error| format!("cannot start the restart: {e}");
    // The service's own directory: only administrators can write there.
    let dir = cfg.path.parent().unwrap_or(Path::new("."));
    let log = std::fs::File::create(dir.join("restart.log")).map_err(fail)?;
    Command::new(std::env::current_exe().map_err(fail)?)
        .arg("restart")
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(fail)?)
        .stderr(log)
        .creation_flags(CREATE_NO_WINDOW.0 | CREATE_BREAKAWAY_FROM_JOB.0)
        .spawn()
        .map(drop)
        .map_err(fail)
}

/// The configuration in a service command line, as [`install`] writes it.
fn config_of(command_line: &str) -> Option<PathBuf> {
    let (_, rest) = command_line.split_once(" --config ")?;
    let rest = rest.trim();
    let path = match rest.strip_prefix('"') {
        Some(quoted) => quoted.split('"').next()?,
        None => rest.split(' ').next()?,
    };
    (!path.is_empty()).then(|| path.into())
}

pub(super) fn registered_config() -> Option<PathBuf> {
    let service = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .ok()?
        .open_service(SERVICE_NAME, ServiceAccess::QUERY_CONFIG)
        .ok()?;
    let config = service.query_config().ok()?;
    config_of(&config.executable_path.to_string_lossy())
}

#[cfg(target_arch = "x86_64")]
fn require_absent(manager: &ServiceManager, name: &str) -> Result<(), ServiceError> {
    match manager.open_service(name, ServiceAccess::QUERY_STATUS) {
        Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(1060) => Ok(()),
        Err(e) => Err(access_error("cannot check existing service", e)),
        Ok(_) => {
            let remedy = if name == SERVICE_NAME {
                "The fleet agent already collects sensors. To replace it with a local-only reader, run flanager agent uninstall first."
            } else {
                "Before upgrading or switching to the fleet agent, run flanager sensors uninstall."
            };
            Err(ServiceError::Config(format!(
                "{name} is already installed. {remedy}"
            )))
        }
    }
}

pub(super) fn registered() -> Result<bool, ServiceError> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .map_err(|e| access_error("cannot open the service manager", e))?;
    match manager.open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS) {
        Ok(_) => Ok(true),
        Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(1060) => Ok(false),
        Err(e) => Err(access_error("cannot check the service", e)),
    }
}

// The resolved configuration directory must itself be the dedicated
// default, not a junction from that name to a shared directory.
fn check_log_dir(dir: &Path, users_can_add: bool, default_dir: &Path) -> Result<(), ServiceError> {
    if users_can_add
        && !dir
            .as_os_str()
            .eq_ignore_ascii_case(default_dir.as_os_str())
    {
        return Err(ServiceError::Config(format!(
            "refusing to change permissions on {}. Use {} or a dedicated configuration directory where only administrators can create files.",
            dir.display(),
            default_dir.display()
        )));
    }
    Ok(())
}

fn stage_binary(source: &Path, dir: &Path) -> Result<tempfile::TempPath, ServiceError> {
    let fail =
        |e| ServiceError::Failed(format!("cannot stage the agent in {}: {e}", dir.display()));
    std::fs::create_dir_all(dir).map_err(fail)?;
    if winsec::users_can_add_to(dir).map_err(ServiceError::Failed)?
        || winsec::writable_by_users(dir, Use::Data)
            .map_err(ServiceError::Failed)?
            .is_some()
    {
        return Err(ServiceError::Config(format!(
            "unprotected install directory: {}",
            dir.display()
        )));
    }
    let mut input = std::fs::File::open(source).map_err(fail)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(fail)?;
    std::io::copy(&mut input, &mut tmp).map_err(fail)?;
    tmp.as_file().sync_all().map_err(fail)?;
    let staged = tmp.into_temp_path();
    if let Some(reason) =
        winsec::writable_by_users(&staged, Use::Executable).map_err(ServiceError::Failed)?
    {
        return Err(ServiceError::Config(reason));
    }
    Ok(staged)
}

pub fn install(opts: &InstallOptions, cfg: &AgentConfig) -> Result<(), ServiceError> {
    check_data_files(&opts.config, cfg)?;
    #[cfg(target_arch = "x86_64")]
    {
        let scm = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .map_err(|e| access_error("cannot check local sensors", e))?;
        require_absent(&scm, sensors::NAME)?;
    }
    let key = super::absolute(&cfg.tls.key);
    let key_readable = winsec::readable_by_users(&key)
        .map_err(|e| ServiceError::Config(format!("refusing to install: {e}")))?;
    // The service writes and rotates agent.log next to the config, as SYSTEM.
    // In a folder where users may create files (C:\ProgramData allows that by
    // default) they could plant links or files for it to trip over.
    let log_dir = super::absolute(&opts.config)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let log_dir_open = winsec::users_can_add_to(&log_dir)
        .map_err(|e| ServiceError::Config(format!("refusing to install: {e}")))?;
    let default = crate::config::default_path();
    check_log_dir(
        &log_dir,
        log_dir_open,
        default.parent().expect("default config directory"),
    )?;
    let exe_safe = match winsec::writable_by_users(&opts.exe, Use::Executable) {
        Ok(None) => true,
        Ok(Some(why)) => {
            println!("note: {why}");
            false
        }
        Err(e) => return Err(ServiceError::Failed(e)),
    };
    let target = if exe_safe {
        opts.exe.clone()
    } else {
        install_dir().join(
            opts.exe
                .file_name()
                .unwrap_or_else(|| "flanager.exe".as_ref()),
        )
    };
    let exe = target.to_string_lossy().into_owned();
    let config = opts.config.to_string_lossy().into_owned();
    let port = cfg.listen.port();
    if opts.dry_run {
        println!("Would:");
        if !exe_safe {
            println!(
                "  - copy {} to {exe} (its current location is writable by ordinary users)",
                opts.exe.display()
            );
        }
        if log_dir_open {
            println!(
                "  - let only SYSTEM and Administrators create files in {} (users keep read access)",
                log_dir.display()
            );
        }
        if key_readable || log_dir_open {
            println!(
                "  - make {} readable only by SYSTEM and Administrators",
                key.display()
            );
        }
        println!(
            "  - register service '{SERVICE_NAME}' (LocalSystem, automatic start, restart on failure):\n      \"{exe}\" agent --service --config \"{config}\""
        );
        if cfg.local_only() {
            println!(
                "  - remove inbound firewall rule '{FIREWALL_RULE}', if any: only this computer can connect to {}",
                cfg.listen
            );
        } else {
            println!(
                "  - add inbound firewall rule '{FIREWALL_RULE}' for TCP {port}{} limited to that program",
                if cfg.discoverable {
                    format!(" and, from the local network, UDP {port}")
                } else {
                    String::new()
                }
            );
        }
        println!("  - start the service");
        return Ok(());
    }

    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .map_err(|e| access_error("cannot open the service manager", e))?;

    // Stage and validate before interrupting an existing service. Never
    // truncate a running binary or follow an existing destination link.
    let staged = if exe_safe {
        None
    } else {
        Some(stage_binary(&opts.exe, &install_dir())?)
    };
    // Protect the key before applying inheritable read access to the directory.
    if key_readable || log_dir_open {
        winsec::restrict_to_admins(&key).map_err(ServiceError::Failed)?;
        println!("restricted {} to SYSTEM and Administrators", key.display());
    }

    if log_dir_open {
        winsec::restrict_dir(&log_dir).map_err(ServiceError::Failed)?;
        println!(
            "restricted {} so that only SYSTEM and Administrators can create files in it",
            log_dir.display()
        );
    }
    let info = ServiceInfo {
        name: OsString::from(SERVICE_NAME),
        display_name: OsString::from(DISPLAY_NAME),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: target.clone(),
        launch_arguments: vec![
            OsString::from("agent"),
            OsString::from("--service"),
            OsString::from("--config"),
            opts.config.clone().into_os_string(),
        ],
        dependencies: vec![],
        account_name: None, // LocalSystem: needed to inspect every process
        account_password: None,
    };
    let access = ServiceAccess::CHANGE_CONFIG | ServiceAccess::START | ServiceAccess::QUERY_STATUS;
    let existing = match manager.open_service(SERVICE_NAME, access | ServiceAccess::STOP) {
        Ok(service) => Some(service),
        Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(1060) => None,
        Err(e) => return Err(access_error("cannot open the existing service", e)),
    };
    let was_running = match &existing {
        Some(service) => stop_and_wait(service)?,
        None => false,
    };
    let update = || -> Result<(), ServiceError> {
        if let Some(staged) = staged {
            staged
                .persist(&target)
                .map_err(|e| ServiceError::Failed(format!("cannot replace {exe}: {e}")))?;
            println!("copied the agent to {exe}");
        }
        if let Some(service) = &existing {
            service
                .change_config(&info)
                .map_err(|e| access_error("cannot update the existing service", e))?;
        }
        Ok(())
    };
    if let Err(e) = update() {
        if was_running
            && let Some(service) = &existing
            && let Err(restart) = service.start::<&str>(&[])
        {
            return Err(ServiceError::Failed(format!(
                "{e}. Restart also failed: {restart}"
            )));
        }
        return Err(e);
    }
    let service = match existing {
        Some(service) => service,
        None => manager
            .create_service(&info, access)
            .map_err(|e| access_error("cannot create the service", e))?,
    };
    let _ = service.set_description(DESCRIPTION);
    // Restart after crashes and after error exits (the agent exits when its
    // collectors keep failing, or its memory cap is hit).
    let restart = |secs| ServiceAction {
        action_type: ServiceActionType::Restart,
        delay: Duration::from_secs(secs),
    };
    let actions = ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(24 * 3600)),
        reboot_msg: None,
        command: None,
        actions: Some(vec![restart(5), restart(30), restart(120)]),
    };
    if let Err(e) = service
        .update_failure_actions(actions)
        .and_then(|()| service.set_failure_actions_on_non_crash_failures(true))
    {
        println!("warning: could not set the service to restart on failure: {e}");
    }
    println!(
        "registered service '{SERVICE_NAME}' -> \"{exe}\" agent --service --config \"{config}\""
    );

    // Viewers look for agents only on their own network.
    let rules = [("TCP", "any"), ("UDP", "localsubnet")];
    let needed = if cfg.local_only() {
        println!(
            "only this computer can connect to {}; no firewall rule needed",
            cfg.listen
        );
        0
    } else {
        1 + usize::from(cfg.discoverable)
    };
    let present = run_cmd("reg", &["query", FIREWALL_KEY]).ok();
    let (clear, missing) = firewall_changes(present.as_deref(), &rules[..needed], port, &exe);
    if clear {
        let _ = remove_firewall_rule(run_cmd);
    }
    for (protocol, from) in missing {
        match run_cmd(
            "netsh",
            &[
                "advfirewall",
                "firewall",
                "add",
                "rule",
                &format!("name={FIREWALL_RULE}"),
                "dir=in",
                "action=allow",
                &format!("protocol={protocol}"),
                &format!("localport={port}"),
                &format!("remoteip={from}"),
                &format!("program={exe}"),
                "enable=yes",
            ],
        ) {
            Ok(_) => println!("added firewall rule '{FIREWALL_RULE}' ({protocol} {port})"),
            Err(e) => println!("warning: could not add a firewall rule: {e}"),
        }
    }

    service
        .start::<&str>(&[])
        .map_err(|e| access_error("service registered but failed to start", e))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match service.query_status() {
            Ok(s) if s.current_state == ServiceState::Running => {
                println!("service is running");
                return Ok(());
            }
            Ok(s) if s.current_state == ServiceState::Stopped => {
                return Err(ServiceError::Failed(format!(
                    "service stopped right after starting (exit code {:?}); run `flanager agent --config \"{config}\"` in a terminal to see the error",
                    s.exit_code
                )));
            }
            _ if Instant::now() > deadline => {
                return Err(ServiceError::Failed(
                    "service did not report Running within 10 seconds. Check agent.log".into(),
                ));
            }
            _ => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

/// Where Windows keeps its firewall rules. Unlike the output of `netsh`, they
/// are not translated.
const FIREWALL_KEY: &str =
    r"HKLM\SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy\FirewallRules";

/// Which of the `needed` rules (protocol, remote addresses) to add, and
/// whether to remove all of ours first. Rules that still fit are left alone:
/// someone may have limited them to certain addresses.
fn firewall_changes<'a>(
    present: Option<&str>,
    needed: &[(&'a str, &'a str)],
    port: u16,
    exe: &str,
) -> (bool, Vec<(&'a str, &'a str)>) {
    let Some(present) = present else {
        return (true, needed.to_vec());
    };
    let name = format!("|Name={FIREWALL_RULE}|");
    let mut missing = needed.to_vec();
    for rule in present.lines().filter(|l| l.contains(&name)) {
        let field = |key: &str| {
            rule.split('|')
                .find_map(|f| f.strip_prefix(key)?.strip_prefix('='))
                .unwrap_or_default()
        };
        let protocol = match field("Protocol") {
            "6" => "TCP",
            "17" => "UDP",
            _ => "",
        };
        let fits = field("Action") == "Allow"
            && field("Dir") == "In"
            && field("LPort") == port.to_string()
            && field("App").eq_ignore_ascii_case(exe)
            && needed.iter().any(|(p, _)| *p == protocol);
        if !fits {
            return (true, needed.to_vec());
        }
        missing.retain(|(p, _)| *p != protocol);
    }
    (false, missing)
}

fn wait_for(
    timeout: Duration,
    message: &str,
    mut confirmed: impl FnMut() -> Result<bool, ServiceError>,
) -> Result<(), ServiceError> {
    let deadline = Instant::now() + timeout;
    while !confirmed()? {
        if Instant::now() >= deadline {
            return Err(ServiceError::Failed(message.into()));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

// Return the original running state so an interrupted upgrade can restart it.
fn stop_and_wait(service: &Service) -> Result<bool, ServiceError> {
    confirm_stop(
        || {
            service
                .query_status()
                .map(|s| s.current_state)
                .map_err(|e| access_error("cannot confirm service state", e))
        },
        || {
            service
                .stop()
                .map(|_| ())
                .map_err(|e| access_error("cannot stop service", e))
        },
        Duration::from_secs(15),
    )
}

fn confirm_stop(
    mut query: impl FnMut() -> Result<ServiceState, ServiceError>,
    stop: impl FnOnce() -> Result<(), ServiceError>,
    timeout: Duration,
) -> Result<bool, ServiceError> {
    let initial = query()?;
    match initial {
        ServiceState::Stopped => return Ok(false),
        ServiceState::StopPending => (),
        _ => stop()?,
    }
    wait_for(
        timeout,
        "service did not stop in time. Registration and binary retained, retry after shutdown",
        || Ok(query()? == ServiceState::Stopped),
    )?;
    Ok(initial == ServiceState::Running)
}

// DeleteService only marks the registration. Do not remove the binary until
// the SCM confirms absence, including when another process holds a handle.
fn registration_gone<T>(opened: Result<T, windows_service::Error>) -> Result<bool, ServiceError> {
    match opened {
        Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(1060) => Ok(true),
        Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(1072) => Ok(false),
        Err(e) => Err(access_error("cannot verify service removal", e)),
        Ok(_) => Ok(false),
    }
}

fn remove_service(
    manager: &ServiceManager,
    name: &str,
    service: Service,
) -> Result<(), ServiceError> {
    stop_and_wait(&service)?;
    service
        .delete()
        .map_err(|e| access_error("cannot delete the service", e))?;
    drop(service);
    wait_for(
        Duration::from_secs(10),
        &format!(
            "'{name}' is stopped but deletion is pending. Close service management tools and verify remaining files and firewall rules"
        ),
        || registration_gone(manager.open_service(name, ServiceAccess::QUERY_STATUS)),
    )
}

fn remove_firewall_rule(
    run: impl FnOnce(&str, &[&str]) -> Result<String, ServiceError>,
) -> Result<(), ServiceError> {
    run("netsh", &[
        "advfirewall", "firewall", "delete", "rule", &format!("name={FIREWALL_RULE}"),
    ]).map_err(|e| ServiceError::Failed(format!(
        "service removed, but firewall cleanup failed. Check and remove any remaining '{FIREWALL_RULE}' rule: {e}"
    )))?;
    Ok(())
}

pub fn uninstall(dry_run: bool) -> Result<(), ServiceError> {
    if dry_run {
        println!(
            "Would: stop and delete service '{SERVICE_NAME}', remove firewall rule '{FIREWALL_RULE}'"
        );
        return Ok(());
    }
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .map_err(|e| access_error("cannot open the service manager", e))?;
    let service = manager
        .open_service(
            SERVICE_NAME,
            ServiceAccess::QUERY_STATUS
                | ServiceAccess::QUERY_CONFIG
                | ServiceAccess::STOP
                | ServiceAccess::DELETE,
        )
        .map_err(|e| match &e {
            windows_service::Error::Winapi(io) if io.raw_os_error() == Some(1060) => {
                ServiceError::Failed(format!("service '{SERVICE_NAME}' is not installed"))
            }
            _ => access_error("cannot open the service", e),
        })?;
    let config = service
        .query_config()
        .map_err(|e| access_error("cannot identify the installed executable", e))?;
    let bin = program_of(&config.executable_path.to_string_lossy());
    remove_service(&manager, SERVICE_NAME, service)?;
    // Remove the copy install made, unless that is what is running now or a
    // package put it there.
    let layout = flanager_update::Layout::system();
    let agent = flanager_update::Component::Agent;
    if layout.installed(agent).is_some()
        && bin
            .as_os_str()
            .eq_ignore_ascii_case(layout.program(agent).as_os_str())
    {
        println!(
            "kept {}, which belongs to the installed package",
            bin.display()
        );
    } else if bin.parent().is_some_and(|d| {
        d.as_os_str()
            .eq_ignore_ascii_case(install_dir().as_os_str())
    }) {
        let running = std::env::current_exe()
            .ok()
            .map(|p| super::absolute(&p))
            .is_some_and(|p| p.as_os_str().eq_ignore_ascii_case(bin.as_os_str()));
        if running {
            println!(
                "note: {} is the program running this command; delete it once it exits",
                bin.display()
            );
        } else {
            match std::fs::remove_file(&bin) {
                Ok(()) => {
                    println!("removed {}", bin.display());
                    let _ = std::fs::remove_dir(install_dir());
                }
                Err(e) => println!("note: could not remove {}: {e}", bin.display()),
            }
        }
    }
    remove_firewall_rule(run_cmd)?;
    println!(
        "stopped and removed service '{SERVICE_NAME}' and its firewall rule (config and certificates were left in place)"
    );
    Ok(())
}

// ---- SCM entry point -------------------------------------------------------

static SERVICE_CONFIG: std::sync::OnceLock<AgentConfig> = std::sync::OnceLock::new();

define_windows_service!(ffi_service_main, service_main);

/// Hand control to the service dispatcher. Blocks until the service stops.
/// Must only be called when launched by the SCM (`agent --service`).
pub fn run_as_service(cfg: AgentConfig) -> Result<(), ServiceError> {
    let _ = SERVICE_CONFIG.set(cfg);
    service_dispatcher::start(SERVICE_NAME, ffi_service_main).map_err(|e| {
        ServiceError::Failed(format!(
            "cannot connect to the service control manager ({e}); `--service` is only for use by Windows"
        ))
    })
}

fn service_main(_args: Vec<OsString>) {
    let Some(cfg) = SERVICE_CONFIG.get().cloned() else {
        return;
    };
    let stop = Arc::new(tokio::sync::Notify::new());
    let stop_handler = stop.clone();
    let handler = move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            stop_handler.notify_one();
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let Ok(status) = service_control_handler::register(SERVICE_NAME, handler) else {
        return;
    };
    let set = |state: ServiceState, code: u32| {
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
    for e in winsec::limit_own_resources(MEMORY_LIMIT) {
        tracing::warn!("could not limit the agent's resources: {e}");
    }
    let result = crate::run_with_ready(cfg, Some(stop), || {
        set(ServiceState::Running, 0);
        Ok(())
    });
    let code = match &result {
        Ok(()) => 0,
        Err(e) => {
            tracing::error!("agent stopped: {e}");
            e.exit_code() as u32
        }
    };
    set(ServiceState::Stopped, code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removal_requires_a_confirmed_stop() {
        use ServiceState::{Running, StopPending, Stopped};
        let failure = || ServiceError::Failed("SCM unavailable".into());
        let timeout = Duration::ZERO;
        assert!(confirm_stop(|| Err(failure()), || panic!(), timeout).is_err());
        assert!(confirm_stop(|| Ok(Running), || Err(failure()), timeout).is_err());
        let mut status = [Ok(Running), Err(failure())].into_iter();
        assert!(confirm_stop(|| status.next().unwrap(), || Ok(()), timeout).is_err());
        assert!(confirm_stop(|| Ok(StopPending), || panic!(), timeout).is_err());
        assert!(!confirm_stop(|| Ok(Stopped), || panic!(), timeout).unwrap());
        let mut state = [Running, Stopped].into_iter();
        let mut requested = false;
        assert!(
            confirm_stop(
                || Ok(state.next().unwrap()),
                || {
                    requested = true;
                    Ok(())
                },
                timeout
            )
            .unwrap()
        );
        assert!(requested);
    }

    #[test]
    fn pending_deletion_and_access_errors_are_not_absence() {
        let open = |code| {
            Err::<(), _>(windows_service::Error::Winapi(
                std::io::Error::from_raw_os_error(code),
            ))
        };
        assert!(!registration_gone(Ok(())).unwrap());
        assert!(!registration_gone(open(1072)).unwrap());
        assert!(registration_gone(open(5)).is_err());
        assert!(registration_gone(open(1060)).unwrap());
    }

    #[test]
    fn firewall_rules_change_only_when_they_no_longer_fit() {
        const EXE: &str = r"C:\Program Files\flanager\flanager-agent.exe";
        let (tcp, udp) = (("TCP", "any"), ("UDP", "localsubnet"));
        let rule = |protocol, port, extra| {
            format!(
                "    {{6A1395C7}}    REG_SZ    v2.33|Action=Allow|Active=TRUE|Dir=In|Protocol={protocol}|LPort={port}|{extra}App={EXE}|Name={FIREWALL_RULE}|\r\n"
            )
        };
        let other =
            "    X    REG_SZ    v2.33|Action=Allow|Dir=In|Protocol=6|LPort=1|Name=other|\r\n";
        let changes = |present: &str, needed: &[(&'static str, &'static str)]| {
            firewall_changes(Some(present), needed, 9420, EXE)
        };
        assert_eq!(changes(other, &[tcp, udp]), (false, vec![tcp, udp]));
        // Limited to a subnet by hand, and from before there was a UDP rule.
        let limited = rule(6, 9420, "RA4=192.0.2.0/255.255.255.0|");
        assert_eq!(changes(&limited, &[tcp, udp]), (false, vec![udp]));
        let both = limited.clone() + other + &rule(17, 9420, "");
        assert_eq!(changes(&both, &[tcp, udp]), (false, vec![]));
        assert_eq!(changes(&both, &[tcp]), (true, vec![tcp]));
        assert_eq!(changes(&both, &[]), (true, vec![]));
        assert_eq!(changes(&rule(6, 9421, ""), &[tcp]), (true, vec![tcp]));
        assert_eq!(firewall_changes(None, &[tcp], 9420, EXE), (true, vec![tcp]));
    }

    #[test]
    fn firewall_failure_reports_partial_uninstall() {
        let error = remove_firewall_rule(|program, args| {
            assert_eq!(program, "netsh");
            assert_eq!(
                args,
                [
                    "advfirewall",
                    "firewall",
                    "delete",
                    "rule",
                    "name=flanager agent"
                ]
            );
            Err(ServiceError::Failed("denied".into()))
        })
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("service removed")
                && error.contains("denied")
                && error.contains(FIREWALL_RULE)
        );
    }

    #[test]
    fn only_dedicated_default_can_receive_a_new_directory_acl() {
        let default = Path::new(r"C:\ProgramData\flanager");
        let shared = Path::new(r"C:\ProgramData");
        let custom = Path::new(r"D:\services\monitor");
        assert!(check_log_dir(Path::new(r"c:\programdata\Flanager"), true, default).is_ok());
        assert!(check_log_dir(shared, true, default).is_err());
        assert!(check_log_dir(custom, true, default).is_err());
        assert!(check_log_dir(custom, false, default).is_ok());
    }

    #[test]
    fn upgrades_keep_the_registered_configuration() {
        for (line, config) in [
            (
                r#""C:\Program Files\flanager\flanager-agent.exe" agent --service --config "D:\my conf\a.toml""#,
                Some(r"D:\my conf\a.toml"),
            ),
            (
                r"C:\t\f.exe agent --service --config D:\a.toml",
                Some(r"D:\a.toml"),
            ),
            (r"C:\t\f.exe agent --service", None),
        ] {
            assert_eq!(config_of(line), config.map(PathBuf::from), "{line}");
        }
    }

    #[test]
    fn program_is_taken_from_the_stored_command_line() {
        assert_eq!(
            program_of(
                r#""C:\Program Files\flanager\flanager-agent.exe" agent --service --config "C:\ProgramData\flanager\agent.toml""#
            ),
            PathBuf::from(r"C:\Program Files\flanager\flanager-agent.exe")
        );
        assert_eq!(
            program_of(r"C:\tools\flanager.exe agent --service"),
            PathBuf::from(r"C:\tools\flanager.exe")
        );
        assert_eq!(
            program_of(r"C:\tools\flanager.exe"),
            PathBuf::from(r"C:\tools\flanager.exe")
        );
    }
}
