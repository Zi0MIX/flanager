//! `flanager agent install` / `uninstall`: Windows Service or systemd unit.

use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
pub(crate) mod systemd;
#[cfg(windows)]
pub mod windows;
#[cfg(windows)]
pub mod winsec;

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
