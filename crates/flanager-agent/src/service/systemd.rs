//! systemd unit installation.

use std::path::{Path, PathBuf};

use super::{InstallOptions, SERVICE_NAME, ServiceError, run_cmd};
use crate::AgentConfig;

const UNIT_DIR: &str = "/etc/systemd/system";
const SERVICE_USER: &str = "flanager";
/// Where `install` copies the binary when its location is not root-only.
const INSTALL_DIR: &str = "/usr/local/lib/flanager";

/// Something the unprivileged agent may ask root for: a path unit waits for a
/// file from the agent and starts a service, which takes no other input.
struct Helper {
    path: &'static str,
    service: &'static str,
}
/// Installs updates the agent received.
const UPDATE: Helper = Helper {
    path: "flanager-update.path",
    service: "flanager-update.service",
};
/// Restarts the agent with its current settings.
const RESTART: Helper = Helper {
    path: "flanager-restart.path",
    service: "flanager-restart.service",
};
/// In the agent's `RuntimeDirectory`, which goes away whenever it stops.
const RESTART_REQUEST: &str = "/run/flanager/restart";

// systemd waits for this datagram before declaring a Type=notify unit
// started. A configuration, key or bind error exits before this point.
pub(crate) fn notify_ready(socket: &std::ffi::OsStr) -> std::io::Result<()> {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram};
    let address = match socket.as_bytes().strip_prefix(b"@") {
        Some(name) => SocketAddr::from_abstract_name(name)?,
        None => SocketAddr::from_pathname(socket)?,
    };
    let sender = UnixDatagram::unbound()?;
    sender.set_write_timeout(Some(std::time::Duration::from_secs(2)))?;
    sender.send_to_addr(b"READY=1", &address)?;
    Ok(())
}

fn unit_path() -> PathBuf {
    Path::new(UNIT_DIR).join(format!("{SERVICE_NAME}.service"))
}

/// Render the unit file.
///
/// The agent runs as the unprivileged `flanager` user with `CAP_SYS_PTRACE`
/// (executable paths of other users' processes). `/proc/<pid>/io` and
/// `/proc/<pid>/fd*` are mode 0400, so the DAC check rejects them before
/// ptrace rules apply; reading them also needs `CAP_DAC_READ_SEARCH`, which
/// is granted only with `full_process_visibility = true` because it allows
/// reading any file. `CAP_KILL` is granted only with `allow_actions = true`.
pub fn render_unit(
    exe: &Path,
    config: &Path,
    docker_group: bool,
    allow_actions: bool,
    full_visibility: bool,
    updates: bool,
) -> String {
    let mut caps = vec!["CAP_SYS_PTRACE"];
    if full_visibility {
        caps.push("CAP_DAC_READ_SEARCH");
    }
    if allow_actions {
        caps.push("CAP_KILL");
    }
    let caps = caps.join(" ");
    let groups = if docker_group {
        "SupplementaryGroups=docker\n"
    } else {
        ""
    };
    // The only place the agent can write: received packages wait there for
    // the root helper.
    let state = if updates {
        "StateDirectory=flanager\nStateDirectoryMode=0750\n"
    } else {
        ""
    };
    format!(
        "\
# Installed by `flanager agent install`. Remove with `flanager agent uninstall`.
[Unit]
Description=flanager monitoring agent
Documentation=https://github.com/Zi0MIX/flanager
After=network-online.target
Wants=network-online.target

[Service]
Type=notify
NotifyAccess=main
TimeoutStartSec=45
User={SERVICE_USER}
Group={SERVICE_USER}
{groups}ExecStart={exe} agent --config {config}
Restart=on-failure
RestartSec=5
# Exit codes 2 (bad configuration) and 3 (unusable certificates) need a
# person to fix something; restarting would only repeat the error.
RestartPreventExitStatus=2 3
AmbientCapabilities={caps}
CapabilityBoundingSet={caps}
NoNewPrivileges=yes
ProtectSystem=strict
# For asking {restart} to restart the agent.
RuntimeDirectory={SERVICE_USER}
RuntimeDirectoryMode=0750
{state}ProtectHome=read-only
PrivateTmp=yes
PrivateDevices=no
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectControlGroups=yes
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK
RestrictNamespaces=yes
LockPersonality=yes
MemoryDenyWriteExecute=yes
# Bound the agent so that a bug in it can never starve the host: a leak ends
# in a restart, a busy loop gets half a core, and under memory pressure the
# kernel picks the agent before real workloads.
MemoryMax=256M
TasksMax=64
CPUQuota=50%
Nice=10
IOSchedulingClass=idle
OOMScoreAdjust=500

[Install]
WantedBy=multi-user.target
",
        exe = quote(exe),
        config = quote(config),
        restart = RESTART.path,
    )
}

/// The unit for these settings. `exe` and `config` as the unit names them.
fn wanted_unit(exe: &Path, config: &Path, cfg: &AgentConfig) -> String {
    render_unit(
        exe,
        config,
        needs_docker_group(&cfg.docker) && group_exists("docker"),
        cfg.allow_actions,
        cfg.full_process_visibility,
        cfg.allow_updates && packaged(),
    )
}

/// The update helper runs the packaged program as root, so only offer it when
/// that is what is being installed.
fn packaged() -> bool {
    flanager_update::installed::Layout::system()
        .running(flanager_update::Component::Agent)
        .is_some()
}

/// Whether the configuration was changed after the unit was written, in a way
/// that needs another unit.
pub(crate) fn unit_outdated(cfg: &AgentConfig) -> bool {
    use std::os::unix::fs::MetadataExt;
    let changed = |p: &Path| std::fs::metadata(p).map(|m| (m.ctime(), m.ctime_nsec()));
    let (Ok(unit), Ok(written), Ok(edited)) = (
        std::fs::read_to_string(unit_path()),
        changed(&unit_path()),
        changed(&cfg.path),
    ) else {
        return false;
    };
    // A unit of another version alone is no reason: the package takes care of
    // that, and this must never go in circles.
    edited > written
        && unit_binary(&unit).is_some_and(|exe| wanted_unit(&exe, &cfg.path, cfg) != unit)
}

/// The path unit that notices a received update, and the root service it
/// starts. The service takes no input from the agent except files, whose
/// release signature it verifies itself.
fn render_update_units(exe: &Path) -> [String; 2] {
    let spool = flanager_update::installed::LINUX_SPOOL;
    let request = flanager_update::installed::REQUEST_NAME;
    [
        format!(
            "\
# Installed by `flanager agent install` because allow_updates = true.
[Unit]
Description=Watch for a flanager agent update

[Path]
PathExists={spool}/{request}
Unit={service}

[Install]
WantedBy=multi-user.target
",
            service = UPDATE.service,
        ),
        format!(
            "\
# Installed by `flanager agent install` because allow_updates = true.
[Unit]
Description=Verify and install a flanager agent update
Documentation=https://github.com/Zi0MIX/flanager

[Service]
Type=oneshot
ExecStart={exe} update apply --spool {spool}
TimeoutStartSec=600
",
            exe = quote(exe),
        ),
    ]
}

/// The same for a restart. All the agent decides is when: the settings come
/// from the configuration, which only root can write.
fn render_restart_units(exe: &Path) -> [String; 2] {
    [
        format!(
            "\
# Installed by `flanager agent install`.
[Unit]
Description=Watch for a request to restart the flanager agent

[Path]
PathExists={RESTART_REQUEST}
Unit={service}

[Install]
WantedBy=multi-user.target
",
            service = RESTART.service,
        ),
        format!(
            "\
# Installed by `flanager agent install`.
[Unit]
Description=Restart the flanager agent with its current settings
Documentation=https://github.com/Zi0MIX/flanager
# Reaching a limit would stop the path unit for good.
StartLimitIntervalSec=0

[Service]
Type=oneshot
ExecStart={exe} restart
TimeoutStartSec=120
",
            exe = quote(exe),
        ),
    ]
}

/// Whether the root helper is there to install what the agent receives.
pub(crate) fn updates_ready() -> bool {
    Path::new(UNIT_DIR).join(UPDATE.path).exists()
}

/// Whether the root helper is there to restart the agent.
pub(super) fn restart_ready() -> bool {
    Path::new(UNIT_DIR).join(RESTART.path).exists()
}

/// Ask the root helper, after checking what it would refuse without anybody
/// noticing.
pub(super) fn launch_restart(cfg: &AgentConfig) -> Result<(), String> {
    if let Some(why) = super::restart_blocked() {
        return Err(why);
    }
    check_data_files(&cfg.path, cfg).map_err(|e| e.to_string())?;
    std::fs::write(RESTART_REQUEST, b"").map_err(|e| format!("cannot request a restart: {e}"))
}

/// The program and configuration of the registered service.
pub(super) fn prepare_restart() -> Result<(PathBuf, PathBuf), ServiceError> {
    if !is_root() {
        return Err(ServiceError::NotPrivileged(
            "restarting the agent needs root; re-run with sudo".into(),
        ));
    }
    // First of all: a request that stayed would start this again.
    let _ = std::fs::remove_file(RESTART_REQUEST);
    let unit = std::fs::read_to_string(unit_path()).unwrap_or_default();
    unit_binary(&unit).zip(unit_config(&unit)).ok_or_else(|| {
        ServiceError::Failed(
            "no flanager agent service is installed here; `flanager-agent agent install` sets it up"
                .into(),
        )
    })
}

pub(super) fn registered() -> bool {
    unit_path().exists()
}

pub(super) fn registered_config() -> Option<PathBuf> {
    unit_config(&std::fs::read_to_string(unit_path()).ok()?)
}

/// Install the units of a helper, or remove it.
fn set_helper(
    dir: &Path,
    helper: &Helper,
    units: Option<[String; 2]>,
    mut systemctl: impl FnMut(&[&str]) -> Result<String, ServiceError>,
) -> Result<(), ServiceError> {
    let names = [helper.path, helper.service];
    let Some(units) = units else {
        if dir.join(helper.path).exists() {
            systemctl(&["disable", "--now", helper.path])?;
        }
        for unit in names {
            match std::fs::remove_file(dir.join(unit)) {
                Ok(()) => println!("removed {unit}"),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(ServiceError::Failed(format!("cannot remove {unit}: {e}"))),
            }
        }
        return Ok(());
    };
    for (unit, text) in names.into_iter().zip(units) {
        std::fs::write(dir.join(unit), text)
            .map_err(|e| ServiceError::Failed(format!("cannot write {unit}: {e}")))?;
    }
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", "--now", helper.path])?;
    println!("enabled {}", helper.path);
    Ok(())
}

/// systemd ExecStart quoting: `%` and `$` are escaped (specifiers and
/// variable expansion), and the word is double-quoted when needed.
fn quote(p: &Path) -> String {
    let s = p.to_string_lossy().replace('%', "%%").replace('$', "$$");
    if s.chars()
        .any(|c| c.is_whitespace() || c == '"' || c == '\\' || c == '\'' || c == ';')
    {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        s
    }
}

/// Why users other than root could change `path` or swap it out through one
/// of its directories, or `None` when only root can.
pub fn writable_by_others(path: &Path) -> Option<String> {
    if private_tmp(path) {
        return Some(format!(
            "{} is in a temporary directory, which the service does not see (PrivateTmp)",
            path.display()
        ));
    }
    use std::os::unix::fs::MetadataExt;
    const STICKY: u32 = 0o1000;
    let mut current = Some(path);
    while let Some(p) = current {
        let md = match std::fs::metadata(p) {
            Ok(m) => m,
            Err(e) => return Some(format!("cannot inspect {}: {e}", p.display())),
        };
        let mode = md.mode();
        // A sticky world-writable directory (/tmp) lets others add entries
        // but not replace root's; the entry itself is checked next.
        let sticky_dir = md.is_dir() && mode & STICKY != 0;
        if md.uid() != 0 {
            return Some(format!(
                "{} is owned by uid {}, not root",
                p.display(),
                md.uid()
            ));
        }
        if mode & 0o002 != 0 && !sticky_dir {
            return Some(format!("{} is world-writable", p.display()));
        }
        if mode & 0o020 != 0 && md.gid() != 0 && !sticky_dir {
            return Some(format!("{} is writable by group {}", p.display(), md.gid()));
        }
        current = p.parent().filter(|q| !q.as_os_str().is_empty());
    }
    None
}

fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

// Only an explicitly configured daemon socket warrants root-equivalent access.
fn needs_docker_group(endpoint: &flanager_collect::DockerEndpoint) -> bool {
    matches!(endpoint, flanager_collect::DockerEndpoint::Custom(s)
        if matches!(s.trim().strip_prefix("unix://").unwrap_or(s.trim()), "/var/run/docker.sock" | "/run/docker.sock"))
}

fn group_exists(name: &str) -> bool {
    std::fs::read_to_string("/etc/group")
        .map(|g| g.lines().any(|l| l.split(':').next() == Some(name)))
        .unwrap_or(false)
}

fn user_exists(name: &str) -> bool {
    user_uid(name).is_some()
}

fn user_uid(name: &str) -> Option<u32> {
    std::fs::read_to_string("/etc/passwd")
        .ok()?
        .lines()
        .find_map(|l| {
            let mut f = l.split(':');
            (f.next() == Some(name)).then(|| f.nth(1)?.parse().ok())?
        })
}

/// Highest uid of system accounts (`SYS_UID_MAX` in /etc/login.defs).
fn sys_uid_max() -> u32 {
    std::fs::read_to_string("/etc/login.defs")
        .ok()
        .and_then(|d| {
            d.lines().find_map(|l| {
                let mut w = l.split_whitespace();
                (w.next() == Some("SYS_UID_MAX")).then(|| w.next()?.parse().ok())?
            })
        })
        .unwrap_or(999)
}

fn nologin_shell() -> &'static str {
    ["/usr/sbin/nologin", "/sbin/nologin", "/bin/false"]
        .into_iter()
        .find(|p| Path::new(p).exists())
        .unwrap_or("/bin/false")
}

fn private_tmp(path: &Path) -> bool {
    ["/tmp", "/var/tmp", "/dev/shm"]
        .iter()
        .any(|t| path.starts_with(t))
}

/// Refuse config and TLS files that users other than root could change: the
/// service would trust whatever they put there, with its capabilities.
fn check_data_files(config: &Path, cfg: &AgentConfig) -> Result<(), ServiceError> {
    let files = [
        ("config", config),
        ("CA certificate", cfg.tls.ca_cert.as_path()),
        ("certificate", cfg.tls.cert.as_path()),
        ("private key", cfg.tls.key.as_path()),
    ];
    for (what, path) in files {
        let abs = super::absolute(path);
        if let Some(why) = writable_by_others(&abs) {
            return Err(ServiceError::Config(format!(
                "the {what} {} is not protected ({why}). The service \
                 runs with elevated capabilities, so keep its files where only root can \
                 write, such as /etc/flanager (the default).",
                abs.display()
            )));
        }
    }
    Ok(())
}

pub fn install(opts: &InstallOptions, cfg: &AgentConfig) -> Result<(), ServiceError> {
    if let Some(uid) = user_uid(SERVICE_USER)
        && uid > sys_uid_max()
    {
        return Err(ServiceError::Config(format!(
            "refusing to install: a regular account named '{SERVICE_USER}' (uid {uid}) exists; \
             the service needs its own system account"
        )));
    }
    check_data_files(&opts.config, cfg)?;
    let exe_problem = writable_by_others(&opts.exe);
    let target = match &exe_problem {
        None => opts.exe.clone(),
        Some(_) => Path::new(INSTALL_DIR).join(
            opts.exe
                .file_name()
                .unwrap_or_else(|| "flanager-agent".as_ref()),
        ),
    };
    let docker_group = needs_docker_group(&cfg.docker) && group_exists("docker");
    let packaged = packaged();
    let updates = cfg.allow_updates && packaged;
    let unit = wanted_unit(&target, &opts.config, cfg);
    let key = super::absolute(&cfg.tls.key);
    let mut plan = Vec::new();
    if let Some(why) = &exe_problem {
        plan.push(format!(
            "copy {} to {} ({why})",
            opts.exe.display(),
            target.display()
        ));
    }
    if !user_exists(SERVICE_USER) {
        plan.push(format!("create system user '{SERVICE_USER}'"));
    }
    plan.push(format!(
        "make {} readable by group '{SERVICE_USER}' only (chgrp + chmod 640)",
        key.display()
    ));
    if docker_group {
        plan.push("grant root-equivalent Docker socket access via the docker group".into());
    }
    plan.push(format!("write {}", unit_path().display()));
    plan.push(format!(
        "enable {}, which restarts the agent with its current settings when a viewer asks for it",
        RESTART.path
    ));
    if updates {
        plan.push(format!(
            "enable {}, which installs signed updates as root when the agent receives one",
            UPDATE.path
        ));
    }
    plan.push(format!(
        "systemctl daemon-reload && systemctl enable --now {SERVICE_NAME}"
    ));

    if opts.dry_run {
        println!("Would:");
        for p in &plan {
            println!("  - {p}");
        }
        println!("\n{}:\n{unit}", unit_path().display());
        return Ok(());
    }
    if !is_root() {
        return Err(ServiceError::NotPrivileged(
            "installing a systemd unit needs root; re-run with sudo".into(),
        ));
    }

    if exe_problem.is_some() {
        copy_binary(&opts.exe, &target)?;
        if let Some(why) = writable_by_others(&target) {
            return Err(ServiceError::Failed(format!(
                "refusing to install: {why}; fix the permissions of {INSTALL_DIR}"
            )));
        }
        println!("copied the agent to {}", target.display());
    }
    if !user_exists(SERVICE_USER) {
        run_cmd(
            "useradd",
            &[
                "--system",
                "--no-create-home",
                "--home-dir",
                "/nonexistent",
                "--shell",
                nologin_shell(),
                SERVICE_USER,
            ],
        )?;
        println!("created system user '{SERVICE_USER}'");
    }
    // The key is root-owned (checked above); give the service group read access.
    let key_s = key.to_string_lossy().into_owned();
    run_cmd("chgrp", &[SERVICE_USER, &key_s])?;
    run_cmd("chmod", &["640", &key_s])?;

    std::fs::write(unit_path(), unit).map_err(|e| {
        ServiceError::Failed(format!("cannot write {}: {e}", unit_path().display()))
    })?;
    println!("wrote {}", unit_path().display());
    run_cmd("systemctl", &["daemon-reload"])?;
    set_helper(
        Path::new(UNIT_DIR),
        &RESTART,
        Some(render_restart_units(&target)),
        |args| run_cmd("systemctl", args),
    )?;
    run_cmd("systemctl", &["enable", SERVICE_NAME])?;
    // systemd refuses the sixth start within ten seconds, which would leave the
    // agent stopped. This one is wanted, so do not count the earlier ones.
    let _ = run_cmd("systemctl", &["reset-failed", SERVICE_NAME]);
    run_cmd("systemctl", &["restart", SERVICE_NAME])
        .and_then(|_| run_cmd("systemctl", &["is-active", "--quiet", SERVICE_NAME]))
        .map_err(|e| ServiceError::Failed(format!(
            "{e}. Check permissions for {SERVICE_USER}, the listening port and journalctl -u {SERVICE_NAME}"
        )))?;
    println!("enabled and started {SERVICE_NAME}.service");
    set_helper(
        Path::new(UNIT_DIR),
        &UPDATE,
        updates.then(|| render_update_units(&target)),
        |args| run_cmd("systemctl", args),
    )?;
    if cfg.allow_updates && !packaged {
        println!(
            "note: allow_updates needs the flanager-agent package; this copy was installed by hand and stays that way"
        );
    }
    if needs_docker_group(&cfg.docker) && !docker_group {
        println!(
            "note: no 'docker' group found; container metrics stay off until Docker is installed and the unit is reinstalled"
        );
    }
    if cfg.local_only() {
        println!(
            "only this computer can connect to {}; no firewall change needed",
            cfg.listen
        );
    } else {
        firewall_hint(cfg.listen.port(), cfg.discoverable);
    }
    Ok(())
}

/// Copy the binary into place atomically: write a temporary file next to the
/// target and rename it over (the old binary may be running).
fn copy_binary(from: &Path, to: &Path) -> Result<(), ServiceError> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let fail = |what: &str, e: std::io::Error| ServiceError::Failed(format!("{what}: {e}"));
    let dir = to.parent().unwrap_or(Path::new("/"));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(dir)
        .map_err(|e| fail(&format!("cannot create {}", dir.display()), e))?;
    if let Some(why) = writable_by_others(dir) {
        return Err(ServiceError::Failed(format!(
            "unsafe install directory: {why}"
        )));
    }
    let mut tmp =
        tempfile::NamedTempFile::new_in(dir).map_err(|e| fail("cannot stage agent", e))?;
    let mut source = std::fs::File::open(from).map_err(|e| fail("cannot read agent", e))?;
    std::io::copy(&mut source, &mut tmp)
        .and_then(|_| {
            tmp.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o755))
        })
        .and_then(|_| tmp.persist(to).map_err(|e| e.error))
        .map_err(|e| fail(&format!("cannot copy the binary to {}", to.display()), e))?;
    Ok(())
}

/// The words of a unit file's `ExecStart=`, as [`quote`] writes them.
fn unit_command(unit: &str) -> Vec<String> {
    let line = unit.lines().find_map(|l| l.strip_prefix("ExecStart="));
    let mut words = Vec::new();
    let mut chars = line.unwrap_or_default().chars().peekable();
    while let Some(first) = chars.next() {
        if first.is_whitespace() {
            continue;
        }
        let mut word = String::new();
        if first == '"' {
            while let Some(c) = chars.next() {
                match c {
                    '\\' => word.extend(chars.next()),
                    '"' => break,
                    c => word.push(c),
                }
            }
        } else {
            word.push(first);
            while let Some(c) = chars.next_if(|c| !c.is_whitespace()) {
                word.push(c);
            }
        }
        words.push(word.replace("%%", "%").replace("$$", "$"));
    }
    words
}

/// The binary a unit file runs.
fn unit_binary(unit: &str) -> Option<PathBuf> {
    unit_command(unit).into_iter().next().map(PathBuf::from)
}

/// The configuration a unit file passes to the agent.
fn unit_config(unit: &str) -> Option<PathBuf> {
    let mut words = unit_command(unit).into_iter();
    words.find(|w| w == "--config")?;
    words.next().map(PathBuf::from)
}

/// UDP lets viewers on the local network find this host by its ID.
fn firewall_hint(port: u16, discoverable: bool) {
    let udp = |rule: String| if discoverable { rule } else { String::new() };
    let udp_note = || {
        if discoverable {
            println!(
                "UDP is only used to find this host on the local network; limit both rules to the subnets or the zone you trust."
            );
        }
    };
    if run_cmd("systemctl", &["is-active", "--quiet", "firewalld"]).is_ok() {
        println!(
            "firewalld is active; to accept clients run:\n  firewall-cmd --permanent --add-port={port}/tcp{} && firewall-cmd --reload",
            udp(format!(" --add-port={port}/udp"))
        );
        udp_note();
    } else if Path::new("/usr/sbin/ufw").exists() {
        println!(
            "if ufw is enabled, allow clients with:\n  ufw allow {port}/tcp{}",
            udp(format!(" && ufw allow {port}/udp"))
        );
        udp_note();
    }
}

pub fn uninstall(dry_run: bool) -> Result<(), ServiceError> {
    let path = unit_path();
    if dry_run {
        println!(
            "Would: systemctl disable --now {SERVICE_NAME}; remove {}; systemctl daemon-reload",
            path.display()
        );
        return Ok(());
    }
    if !is_root() {
        return Err(ServiceError::NotPrivileged(
            "removing a systemd unit needs root; re-run with sudo".into(),
        ));
    }
    remove_unit(&path, |args| run_cmd("systemctl", args))?;
    for helper in [&RESTART, &UPDATE] {
        set_helper(Path::new(UNIT_DIR), helper, None, |args| {
            run_cmd("systemctl", args)
        })?;
    }
    run_cmd("systemctl", &["daemon-reload"]).map(|_| ())
}

fn remove_unit(
    path: &Path,
    mut systemctl: impl FnMut(&[&str]) -> Result<String, ServiceError>,
) -> Result<(), ServiceError> {
    if !path.exists() {
        return Err(ServiceError::Failed(format!(
            "{} not found; nothing to uninstall",
            path.display()
        )));
    }
    let binary = std::fs::read_to_string(path)
        .ok()
        .and_then(|u| unit_binary(&u));
    let incomplete = |reason: ServiceError| {
        ServiceError::Failed(format!(
            "{reason}. Kept the unit and executable. Check systemctl status {SERVICE_NAME} and retry uninstall."
        ))
    };
    systemctl(&["disable", "--now", SERVICE_NAME]).map_err(incomplete)?;
    let state = systemctl(&["show", "--property=ActiveState", "--value", SERVICE_NAME])
        .map_err(incomplete)?;
    if state.trim() != "inactive" {
        return Err(incomplete(ServiceError::Failed(format!(
            "cannot confirm {SERVICE_NAME} stopped (ActiveState={:?})",
            state.trim()
        ))));
    }
    std::fs::remove_file(path)
        .map_err(|e| ServiceError::Failed(format!("cannot remove {}: {e}", path.display())))?;
    systemctl(&["daemon-reload"])?;
    // Remove the copy `install` made (only ever inside its own directory).
    if let Some(bin) = binary
        && bin.parent() == Some(Path::new(INSTALL_DIR))
    {
        match std::fs::remove_file(&bin) {
            Ok(()) => {
                println!("removed {}", bin.display());
                let _ = std::fs::remove_dir(INSTALL_DIR);
            }
            Err(e) => println!("note: could not remove {}: {e}", bin.display()),
        }
    }
    println!(
        "stopped and removed {SERVICE_NAME}.service (config, certificates and the '{SERVICE_USER}' user were left in place)"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uninstall_keeps_unit_until_shutdown_is_confirmed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("test.service");
        std::fs::write(&path, "[Service]\nExecStart=/bin/true\n").unwrap();
        for (fail, state) in [
            ("disable", ""),
            ("show", ""),
            ("", "active"),
            ("", "deactivating"),
            ("", ""),
        ] {
            let result = remove_unit(&path, |args| {
                assert!(matches!(args[0], "disable" | "show"));
                if args[0] == fail {
                    return Err(ServiceError::Failed("systemctl failed".into()));
                }
                Ok(state.into())
            });
            assert!(result.unwrap_err().to_string().contains("retry uninstall"));
            assert!(path.exists());
        }
        let mut calls = Vec::new();
        remove_unit(&path, |args| {
            calls.push(args.join(" "));
            assert_eq!(path.exists(), args[0] != "daemon-reload");
            Ok("inactive\n".into())
        })
        .unwrap();
        assert_eq!(
            calls,
            [
                "disable --now flanager-agent",
                "show --property=ActiveState --value flanager-agent",
                "daemon-reload",
            ]
        );
    }

    #[test]
    fn docker_group_requires_explicit_daemon_socket() {
        use flanager_collect::DockerEndpoint;
        for value in [
            None,
            Some(""),
            Some("/run/user/1000/docker.sock"),
            Some("/var/run/docker.sock"),
        ] {
            let group = needs_docker_group(&DockerEndpoint::from_config(value));
            let unit = render_unit(
                Path::new("/bin/agent"),
                Path::new("/etc/agent.toml"),
                group,
                false,
                false,
                false,
            );
            assert_eq!(
                unit.contains("SupplementaryGroups=docker"),
                value == Some("/var/run/docker.sock")
            );
        }
    }

    #[test]
    fn helpers_come_and_go_with_their_units() {
        let dir = tempfile::tempdir().unwrap();
        let exe = Path::new("/usr/bin/flanager-agent");
        let mut calls = Vec::new();
        let mut run = |on: bool| {
            set_helper(
                dir.path(),
                &UPDATE,
                on.then(|| render_update_units(exe)),
                |a| {
                    calls.push(a.join(" "));
                    Ok(String::new())
                },
            )
            .unwrap();
        };
        run(false);
        run(true);
        let service = std::fs::read_to_string(dir.path().join(UPDATE.service)).unwrap();
        assert!(service.contains(
            "ExecStart=/usr/bin/flanager-agent update apply --spool /var/lib/flanager\n"
        ));
        let path = std::fs::read_to_string(dir.path().join(UPDATE.path)).unwrap();
        assert!(path.contains("PathExists=/var/lib/flanager/request\n"));
        run(false);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        assert_eq!(
            calls,
            [
                "daemon-reload",
                "enable --now flanager-update.path",
                "disable --now flanager-update.path"
            ]
        );
        let unit =
            |updates| render_unit(exe, Path::new("/etc/a.toml"), false, false, false, updates);
        assert!(unit(true).contains("StateDirectory=flanager\n"));
        assert!(!unit(false).contains("StateDirectory"));
        assert!(unit(false).contains("RuntimeDirectory=flanager\n"));
        let [path, service] = render_restart_units(exe);
        assert!(path.contains("PathExists=/run/flanager/restart\n"));
        assert!(path.contains("Unit=flanager-restart.service\n"));
        assert!(service.contains("ExecStart=/usr/bin/flanager-agent restart\n"));
    }

    #[test]
    fn notifies_systemd_over_the_supplied_socket() {
        use std::os::unix::net::UnixDatagram;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify");
        let socket = UnixDatagram::bind(&path).unwrap();
        socket
            .set_read_timeout(Some(std::time::Duration::from_secs(1)))
            .unwrap();
        notify_ready(path.as_os_str()).unwrap();
        let mut buf = [0; 32];
        let n = socket.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"READY=1");
        drop(socket);
        assert!(notify_ready(path.as_os_str()).is_err());
    }

    #[test]
    fn unit_contents() {
        let u = render_unit(
            Path::new("/usr/local/bin/flanager-agent"),
            Path::new("/etc/flanager/agent.toml"),
            true,
            false,
            false,
            false,
        );
        assert!(u.contains(
            "ExecStart=/usr/local/bin/flanager-agent agent --config /etc/flanager/agent.toml\n"
        ));
        assert!(u.contains("Type=notify\n"));
        assert!(u.contains("User=flanager\n"));
        assert!(u.contains("SupplementaryGroups=docker\n"));
        assert!(u.contains("AmbientCapabilities=CAP_SYS_PTRACE\n"));
        assert!(!u.contains("CAP_KILL"));
        assert!(u.contains("WantedBy=multi-user.target"));
    }

    #[test]
    fn unit_with_actions_and_spaces() {
        let u = render_unit(
            Path::new("/opt/my tools/flanager"),
            Path::new("/srv/50% \"new\"/agent.toml"),
            false,
            true,
            true,
            false,
        );
        assert!(u.contains("ExecStart=\"/opt/my tools/flanager\" agent"));
        assert_eq!(
            unit_binary(&u).unwrap(),
            Path::new("/opt/my tools/flanager")
        );
        // An upgrade keeps the configuration the service was registered with.
        assert_eq!(
            unit_config(&u).unwrap(),
            Path::new("/srv/50% \"new\"/agent.toml")
        );
        assert_eq!(unit_config("[Service]\nExecStart=/bin/true\n"), None);
        assert!(u.contains("CAP_SYS_PTRACE CAP_DAC_READ_SEARCH CAP_KILL"));
        assert!(!u.contains("SupplementaryGroups"));
    }

    #[test]
    fn unit_escapes_specifiers_and_bounds_resources() {
        let u = render_unit(
            Path::new("/opt/100%/$HOME/flanager"),
            Path::new("/etc/flanager/agent.toml"),
            false,
            false,
            false,
            false,
        );
        assert!(
            u.contains("ExecStart=/opt/100%%/$$HOME/flanager agent"),
            "{u}"
        );
        assert_eq!(
            unit_binary(&u).unwrap(),
            Path::new("/opt/100%/$HOME/flanager")
        );
        assert_eq!(
            unit_config(&u).unwrap(),
            Path::new("/etc/flanager/agent.toml")
        );
        for line in [
            "MemoryMax=",
            "TasksMax=",
            "CPUQuota=",
            "OOMScoreAdjust=",
            "RestartPreventExitStatus=2 3",
        ] {
            assert!(u.contains(line), "missing {line}");
        }
    }

    #[test]
    fn root_only_paths() {
        assert_eq!(writable_by_others(Path::new("/etc/passwd")), None);
        assert!(writable_by_others(Path::new("/usr/bin")).is_none());
        assert!(writable_by_others(Path::new("/tmp/flanager")).is_some());
        // The source tree belongs to the user running the tests.
        let own = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            assert!(writable_by_others(&own).is_some());
        }
    }
}
