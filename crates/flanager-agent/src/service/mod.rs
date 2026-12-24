//! `flanager agent install` / `uninstall`: Windows Service or systemd unit.

use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
pub(crate) mod systemd;
#[cfg(windows)]
pub mod windows;
#[cfg(windows)]
pub mod winsec;

/// Where to look when a restart asked for by a viewer went wrong.
pub(crate) const RESTART_LOG: &str = if cfg!(windows) {
    "restart.log next to agent.toml"
} else {
    "journalctl -u flanager-restart"
};

/// Service name on both platforms (`flanager-agent.service` under systemd).
pub const SERVICE_NAME: &str = "flanager-agent";

#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    #[error("{0}")]
    NotPrivileged(String),
    #[error("{0}")]
    Config(String),
    #[error("{0}")]
    Failed(String),
    #[error("service installation is not supported on this platform")]
    Unsupported,
}

impl ServiceError {
    pub fn exit_code(&self) -> i32 {
        match self {
            ServiceError::Config(_) => 2,
            _ => 1,
        }
    }
}

#[derive(Debug, Clone)]
pub struct InstallOptions {
    /// Absolute path of the config file the service will use.
    pub config: PathBuf,
    /// Binary the service runs (normally the current executable).
    pub exe: PathBuf,
    /// Print the planned actions without changing anything.
    pub dry_run: bool,
}

/// Absolute, normalized form of `p` (without requiring it to exist).
pub fn absolute(p: &Path) -> PathBuf {
    std::fs::canonicalize(p)
        .map(strip_verbatim)
        .unwrap_or_else(|_| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf()))
}

fn strip_verbatim(p: PathBuf) -> PathBuf {
    // canonicalize() on Windows yields \\?\C:\..., which the SCM and users
    // do not expect in service command lines.
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\")
        && !rest.starts_with("UNC\\")
    {
        return PathBuf::from(rest);
    }
    p
}

pub fn install(opts: &InstallOptions) -> Result<(), ServiceError> {
    // Refuse to install a service that would fail on start.
    let cfg =
        crate::AgentConfig::load(&opts.config).map_err(|e| ServiceError::Config(e.to_string()))?;
    flanager_proto::tls::server_config(&cfg.tls)
        .map_err(|e| ServiceError::Config(format!("TLS files unusable: {e}")))?;
    flanager_proto::tls::check_own_cert(&cfg.tls, &cfg.host_id)
        .map_err(|e| ServiceError::Config(format!("agent certificate is unusable: {e}")))?;
    #[cfg(target_os = "linux")]
    {
        systemd::install(opts, &cfg)
    }
    #[cfg(windows)]
    {
        windows::install(opts, &cfg)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = cfg;
        Err(ServiceError::Unsupported)
    }
}

/// Restart the registered service so that every setting takes effect.
///
/// The service is set up again by the program it runs: that one knows which
/// privileges and firewall rules its settings need, and changes nothing if it
/// could not start with them.
pub fn restart() -> Result<(), ServiceError> {
    #[cfg(target_os = "linux")]
    let (program, config) = systemd::prepare_restart()?;
    #[cfg(windows)]
    let (program, config) = windows::prepare_restart()?;
    #[cfg(not(any(target_os = "linux", windows)))]
    let (program, config): (PathBuf, PathBuf) = return Err(ServiceError::Unsupported);
    let status = std::process::Command::new(&program)
        .args(["agent", "install", "--config"])
        .arg(&config)
        .status()
        .map_err(|e| ServiceError::Failed(format!("cannot run {}: {e}", program.display())))?;
    if status.success() {
        return Ok(());
    }
    #[cfg(windows)]
    windows::start_again()?;
    // It has printed why.
    let why = "the agent did not restart with its current settings".to_string();
    Err(match status.code() {
        Some(2) => ServiceError::Config(why),
        _ => ServiceError::Failed(why),
    })
}

/// Why the running service cannot have itself restarted.
pub(crate) fn restart_blocked() -> Option<String> {
    #[cfg(target_os = "linux")]
    if !systemd::restart_ready() {
        return Some(
            "the restart helper is missing; run `flanager-agent agent install` there once".into(),
        );
    }
    None
}

/// Have the running service restarted from outside; it cannot wait for that.
pub(crate) fn launch_restart(cfg: &crate::AgentConfig) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        systemd::launch_restart(cfg)
    }
    #[cfg(windows)]
    {
        windows::launch_restart(cfg)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = cfg;
        Err(ServiceError::Unsupported.to_string())
    }
}

pub fn uninstall(dry_run: bool) -> Result<(), ServiceError> {
    #[cfg(target_os = "linux")]
    {
        systemd::uninstall(dry_run)
    }
    #[cfg(windows)]
    {
        windows::uninstall(dry_run)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = dry_run;
        Err(ServiceError::Unsupported)
    }
}

/// Called by the package after it replaced the program. A registered service
/// must come back up, or the package installation fails and is rolled back.
/// On a machine that was never set up, a missing or unfinished configuration
/// is normal and only explained. An upgrade never registers a service that
/// was not there: someone removed it, or never wanted it.
pub fn install_packaged(opts: &InstallOptions, upgrade: bool) -> Result<(), ServiceError> {
    if registered()? {
        return install(opts);
    }
    if upgrade {
        println!("flanager agent updated. Its service is not registered and was left that way.");
        return Ok(());
    }
    if !opts.config.exists() {
        println!(
            "flanager agent installed. Create {} and its certificates, then run `flanager-agent agent install`.",
            opts.config.display()
        );
        return Ok(());
    }
    if let Err(e) = install(opts) {
        println!(
            "flanager agent installed, but its service was not started: {e}. Fix this, then run `flanager-agent agent install`."
        );
    }
    Ok(())
}

/// Called by the package before it is removed (not when it is upgraded).
pub fn uninstall_packaged() -> Result<(), ServiceError> {
    if registered()? {
        uninstall(false)?;
    }
    flanager_update::apply::cleanup(flanager_update::Component::Agent);
    Ok(())
}

/// The configuration file the registered service uses, so that an upgrade
/// does not switch it to another one.
pub fn registered_config() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        systemd::registered_config()
    }
    #[cfg(windows)]
    {
        windows::registered_config()
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        None
    }
}

fn registered() -> Result<bool, ServiceError> {
    #[cfg(target_os = "linux")]
    {
        Ok(systemd::registered())
    }
    #[cfg(windows)]
    {
        windows::registered()
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        Err(ServiceError::Unsupported)
    }
}

/// Run an external command, failing with its stderr on a non-zero exit.
#[allow(dead_code)]
pub(crate) fn run_cmd(program: &str, args: &[&str]) -> Result<String, ServiceError> {
    let out = std::process::Command::new(program)
        .args(args)
        .output()
        .map_err(|e| ServiceError::Failed(format!("cannot run {program}: {e}")))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(ServiceError::Failed(format!(
            "{program} {} failed: {}{}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim(),
            String::from_utf8_lossy(&out.stdout).trim()
        )))
    }
}
