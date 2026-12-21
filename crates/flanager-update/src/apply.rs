//! The privileged half: verify a staged release and install it.
//!
//! Runs as root or as an administrator and treats the staging directory as
//! hostile. Packages are read into memory once, verified there, and written
//! from that same memory into a directory only administrators can change, so
//! swapping a file after the check gains nothing.

use std::path::Path;

use flanager_proto::UpdateOutcome;

use crate::installed::{Component, Layout};
use crate::manifest::{self, Asset, SignedManifest};

const OUTCOME_NAME: &str = "result.json";

/// One verified package, still in memory.
struct Verified {
    component: Component,
    asset: Asset,
    bytes: Vec<u8>,
}

/// Everything in `spool` that is genuine, matches how this machine was
/// installed, and is newer than what it has. Never empty.
fn verify_spool(
    spool: &Path,
    layout: &Layout,
    keys: &[&str],
) -> Result<(SignedManifest, Vec<Verified>), String> {
    let release = manifest::read_signed(spool, keys)?;
    let mut found = Vec::new();
    let mut skipped = None;
    for component in Component::ALL {
        let Some(installed) = layout.installed(component) else {
            continue;
        };
        let Some(asset) = release.asset(component, &installed.target()) else {
            continue;
        };
        if std::fs::symlink_metadata(spool.join(&asset.name)).is_err() {
            continue; // not staged
        }
        if let Err(e) = release.require_newer(&installed.version) {
            skipped = Some(e);
            continue;
        }
        found.push(Verified {
            component,
            asset: asset.clone(),
            bytes: asset.read_verified(spool)?,
        });
    }
    if found.is_empty() {
        return Err(skipped.unwrap_or_else(|| {
            "nothing to install: flanager was not installed from a package here, or the release has no package for this system".into()
        }));
    }
    Ok((release, found))
}

/// The result of the last update on this machine.
pub fn read_outcome(layout: &Layout) -> Option<UpdateOutcome> {
    let bytes = manifest::read_file(&layout.work.join(OUTCOME_NAME), 64 * 1024).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_outcome(layout: &Layout, version: &str, result: &Result<String, String>) {
    let (ok, message) = match result {
        Ok(m) => (true, m.clone()),
        Err(m) => (false, m.clone()),
    };
    let outcome = UpdateOutcome {
        version: version.into(),
        ok,
        message,
        finished_unix: crate::now_unix(),
    };
    // Readers poll for this file, so it must appear complete.
    let tmp = layout.work.join("result.tmp");
    let written = serde_json::to_vec(&outcome)
        .map_err(std::io::Error::other)
        .and_then(|b| std::fs::write(&tmp, b))
        .and_then(|()| std::fs::rename(&tmp, layout.work.join(OUTCOME_NAME)));
    if let Err(e) = written {
        eprintln!("warning: cannot record the update result: {e}");
    }
}

/// Remove update leftovers when a package is uninstalled, unless the other
/// package still uses them.
pub fn cleanup(component: Component) {
    let layout = Layout::system();
    let others = Component::ALL
        .into_iter()
        .any(|c| c != component && layout.installed(c).is_some());
    if !others {
        let _ = std::fs::remove_dir_all(&layout.work);
    }
}

/// Only one update at a time. Released when the file is dropped.
fn lock(layout: &Layout) -> Result<std::fs::File, String> {
    let path = layout.work.join("lock");
    let file = std::fs::File::create(&path)
        .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    file.try_lock()
        .map_err(|_| "another update is already running".to_string())?;
    Ok(file)
}

/// Write a file that must not exist yet, after removing a leftover. The
/// directory is private to administrators.
fn write_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let fail = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(fail(e)),
    }
    let mut f = std::fs::File::create_new(path).map_err(fail)?;
    f.write_all(bytes).and_then(|()| f.sync_all()).map_err(fail)
}

#[cfg(target_os = "linux")]
pub use linux::apply;
#[cfg(windows)]
pub use msi::{apply, relaunch, run_staged};

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use crate::installed::REQUEST_NAME;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    use std::process::Command;
    use std::time::Duration;

    const UNIT: &str = "/etc/systemd/system/flanager-agent.service";

    /// Install the release staged in `spool`. Must run as root.
    pub fn apply(spool: &Path, keys: &[&str]) -> Result<(), String> {
        // First of all: a request that stayed would start this again.
        let _ = std::fs::remove_file(spool.join(REQUEST_NAME));
        let layout = Layout::system();
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            return Err("installing an update needs root".into());
        }
        protect(&layout.work)?;
        let _lock = lock(&layout)?;
        let _ = std::fs::remove_file(layout.work.join(OUTCOME_NAME));
        let mut version = String::new();
        let result = verify_spool(spool, &layout, keys).and_then(|(release, packages)| {
            version = release.version.to_string();
            for p in &packages {
                install(&layout, p, &release, &mut System)?;
            }
            Ok(format!("Updated to {version}"))
        });
        write_outcome(&layout, &version, &result);
        result.map(|_| ())
    }

    fn protect(dir: &Path) -> Result<(), String> {
        let fail = |e: std::io::Error| format!("cannot prepare {}: {e}", dir.display());
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(dir)
            .map_err(fail)?;
        let md = std::fs::symlink_metadata(dir).map_err(fail)?;
        if !md.is_dir() || md.uid() != 0 || md.mode() & 0o022 != 0 {
            return Err(format!("{} is not private to root", dir.display()));
        }
        Ok(())
    }

    /// The part of a failed command's output worth showing: our own setup
    /// step's error if there is one, otherwise the last lines.
    pub(super) fn reason(output: &str) -> String {
        let lines: Vec<&str> = output
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        let text = match lines.iter().find_map(|l| l.strip_prefix("error: ")) {
            Some(own) => own.to_string(),
            None => lines[lines.len().saturating_sub(3)..].join("; "),
        };
        text.trim_end_matches('.').chars().take(400).collect()
    }

    /// Commands the installer runs, replaceable in tests.
    pub(super) trait Runner {
        fn run(&mut self, program: &str, args: &[&str]) -> Result<(), String>;
        fn agent_registered(&self) -> bool;
        /// The agent service is active and runs exactly this program.
        fn agent_runs(&self, program: &Path) -> bool;
        fn settle(&self);
    }

    struct System;

    impl Runner for System {
        fn run(&mut self, program: &str, args: &[&str]) -> Result<(), String> {
            let out = Command::new(program)
                .args(args)
                // Nothing from a pkexec caller or the service environment.
                .env_clear()
                .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
                .env("LC_ALL", "C")
                .env("DEBIAN_FRONTEND", "noninteractive")
                .stdin(std::process::Stdio::null())
                .current_dir("/")
                .output()
                .map_err(|e| format!("cannot run {program}: {e}"))?;
            if out.status.success() {
                return Ok(());
            }
            let output = [out.stdout, out.stderr].concat();
            let output = String::from_utf8_lossy(&output);
            // All of it for the journal, the point of it for the viewer.
            eprintln!("{program} {} ({}):\n{output}", args.join(" "), out.status);
            let name = Path::new(program).file_name().unwrap_or_default();
            Err(format!(
                "{} failed: {}",
                name.to_string_lossy(),
                reason(&output)
            ))
        }

        fn agent_registered(&self) -> bool {
            Path::new(UNIT).exists()
        }

        fn agent_runs(&self, program: &Path) -> bool {
            let show = |property: &str| {
                Command::new("/usr/bin/systemctl")
                    .args(["show", "--value", "--property", property, "flanager-agent"])
                    .env_clear()
                    .output()
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                    .unwrap_or_default()
            };
            // A replaced program that still runs reads as "... (deleted)".
            show("ActiveState") == "active"
                && std::fs::read_link(format!("/proc/{}/exe", show("MainPID"))).ok()
                    == std::fs::canonicalize(program).ok()
        }

        fn settle(&self) {
            std::thread::sleep(Duration::from_secs(3));
        }
    }

    pub(super) fn install(
        layout: &Layout,
        p: &Verified,
        release: &SignedManifest,
        sys: &mut dyn Runner,
    ) -> Result<(), String> {
        let package = layout.work.join(&p.asset.name);
        let program = layout.program(p.component);
        let marker = layout.marker(p.component);
        let keep = |path: &Path| {
            std::fs::read(path).map_err(|e| format!("cannot back up {}: {e}", path.display()))
        };
        let (old_program, old_marker) = (keep(&program)?, keep(&marker)?);
        let set_up = |sys: &mut dyn Runner| {
            sys.run(
                &program.to_string_lossy(),
                &["agent", "install", "--packaged"],
            )
        };
        let agent = p.component == Component::Agent && sys.agent_registered();
        write_new(&package, &p.bytes)?;
        let file = package.to_string_lossy().into_owned();
        let installed = if p.asset.name.ends_with(".deb") {
            sys.run("/usr/bin/dpkg", &["--install", &file])
        } else {
            // The release signature was checked above. rpm's own signature
            // check would need a second key and refuses unsigned packages.
            // --replacepkgs allows retrying after a rollback.
            sys.run(
                "/usr/bin/rpm",
                &["--upgrade", "--nosignature", "--replacepkgs", &file],
            )
            // rpm reports success even when the package's setup step failed.
            .and_then(|()| if agent { set_up(sys) } else { Ok(()) })
        };
        let _ = std::fs::remove_file(&package);
        let result = installed
            .and_then(|()| match layout.installed(p.component) {
                Some(i) if i.version == release.version => Ok(()),
                _ => Err("the package manager did not install the new version".into()),
            })
            .and_then(|()| healthy(agent, &program, sys));
        let Err(why) = result else {
            return Ok(());
        };
        // Put the working program back rather than leaving the machine
        // without monitoring. The package database keeps the new version
        // until the next update installs over it.
        let restored = replace(&program, &old_program, 0o755)
            .and_then(|()| replace(&marker, &old_marker, 0o644))
            .and_then(|()| {
                if agent {
                    set_up(sys)?;
                }
                healthy(agent, &program, sys)
            });
        if p.asset.name.ends_with(".deb") {
            // A failed setup step leaves the package half-configured, and apt
            // complains until it is finished. Fails harmlessly otherwise.
            let _ = sys.run("/usr/bin/dpkg", &["--configure", p.component.package()]);
        }
        Err(match restored {
            Ok(()) => format!("{why}. The previous version was restored"),
            Err(e) => format!("{why}. Restoring the previous version also failed: {e}"),
        })
    }

    fn healthy(agent: bool, program: &Path, sys: &mut dyn Runner) -> Result<(), String> {
        if !agent {
            return Ok(());
        }
        sys.settle();
        if sys.agent_runs(program) {
            Ok(())
        } else {
            Err("the agent did not keep running".into())
        }
    }

    /// Replace a file by rename; the old program may be running.
    fn replace(path: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
        let tmp = path.with_extension("rollback");
        write_new(&tmp, bytes)?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))
            .and_then(|()| std::fs::rename(&tmp, path))
            .map_err(|e| format!("cannot restore {}: {e}", path.display()))
    }
}

#[cfg(windows)]
mod msi {
    use super::*;
    use crate::manifest::{MANIFEST_NAME, SIGNATURE_NAME};
    use flanager_collect::winsec::{self, Use};
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use std::process::Command;
    use std::time::{Duration, Instant};
    use windows::Win32::System::Threading::{CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW};
    use windows_service::service::{Service, ServiceAccess, ServiceState};
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

    /// A copy of the running program that outlives it: Windows Installer
    /// cannot replace a program while it runs.
    pub const UPDATER: &str = "updater.exe";

    fn protect(dir: &Path) -> Result<(), String> {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("cannot prepare {}: {e}", dir.display()))?;
        if winsec::users_can_add_to(dir)? || winsec::writable_by_users(dir, Use::Data)?.is_some() {
            return Err(format!(
                "{} is not private to administrators",
                dir.display()
            ));
        }
        Ok(())
    }

    /// Verify the release staged in `spool`, then hand over to a detached
    /// updater that waits for `wait_pid` and runs Windows Installer. Must run
    /// elevated. Returns once the updater has started.
    pub fn apply(spool: &Path, keys: &[&str], wait_pid: Option<u32>) -> Result<(), String> {
        let layout = Layout::system();
        protect(&layout.work)?;
        let _lock = lock(&layout)?;
        let _ = std::fs::remove_file(layout.work.join(OUTCOME_NAME));
        clear_staged(&layout.work);
        let mut version = String::new();
        let result = (|| {
            let (release, packages) = verify_spool(spool, &layout, keys)?;
            version = release.version.to_string();
            let work = &layout.work;
            write_new(&work.join(MANIFEST_NAME), release.raw())?;
            write_new(&work.join(SIGNATURE_NAME), release.signature().as_bytes())?;
            for p in &packages {
                write_new(&work.join(&p.asset.name), &p.bytes)?;
            }
            let me = std::env::current_exe()
                .and_then(std::fs::read)
                .map_err(|e| format!("cannot copy the updater: {e}"))?;
            let updater = work.join(UPDATER);
            write_new(&updater, &me)?;
            Ok::<_, String>(updater)
        })();
        let updater = match result {
            Ok(u) => u,
            Err(e) => {
                clear_staged(&layout.work);
                write_outcome(&layout, &version, &Err(e.clone()));
                return Err(e);
            }
        };
        drop(_lock);
        let mut args = vec!["update".to_string(), "run".into()];
        if let Some(pid) = wait_pid {
            args.extend(["--wait-pid".into(), pid.to_string()]);
        }
        spawn_detached(&updater, &args, &layout.work)
    }

    /// Start without a console, outside the agent service's job object
    /// (which ends with the service).
    fn spawn_detached(program: &Path, args: &[String], dir: &Path) -> Result<(), String> {
        let start = |flags| {
            Command::new(program)
                .args(args)
                .current_dir(dir)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .creation_flags(flags)
                .spawn()
        };
        start(CREATE_NO_WINDOW.0 | CREATE_BREAKAWAY_FROM_JOB.0)
            // A job that forbids leaving: stay in it.
            .or_else(|_| start(CREATE_NO_WINDOW.0))
            .map(|_| ())
            .map_err(|e| format!("cannot start {}: {e}", program.display()))
    }

    /// The detached updater: install what [`apply`] staged next to it.
    pub fn run_staged(keys: &[&str], wait_pid: Option<u32>) -> Result<(), String> {
        let layout = Layout::system();
        protect(&layout.work)?;
        // `apply` releases the lock right after starting this process.
        let deadline = Instant::now() + Duration::from_secs(10);
        let _lock = loop {
            match lock(&layout) {
                Ok(l) => break l,
                Err(e) if Instant::now() > deadline => return Err(e),
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        };
        let mut version = String::new();
        let result = (|| {
            // Verified again: this step trusts nothing it was not told by
            // the signature.
            let (release, packages) = verify_spool(&layout.work, &layout, keys)?;
            version = release.version.to_string();
            if let Some(pid) = wait_pid
                && !wait_for_exit(pid, Duration::from_secs(60))
            {
                return Err("flanager did not close in time. Close it and try again".into());
            }
            let agent = running_agent();
            let mut restart = false;
            let mut install = || {
                for p in &packages {
                    restart |= msiexec(&layout, &p.asset.name)?;
                    match layout.installed(p.component) {
                        Some(i) if i.version == release.version => {}
                        _ => return Err("Windows Installer did not install the new version".into()),
                    }
                }
                Ok(())
            };
            if let Err(why) = install() {
                // Rolling back does not always start the service again.
                return Err(match agent.map(|s| ensure_running(&s)) {
                    Some(Err(e)) => format!("{why}. The agent service is not running: {e}"),
                    _ => why,
                });
            }
            Ok(if restart {
                format!("Updated to {version}. Restart Windows to finish")
            } else {
                format!("Updated to {version}")
            })
        })();
        clear_staged(&layout.work);
        write_outcome(&layout, &version, &result);
        result.map(|_| ())
    }

    /// Remove staged packages, so that none stays behind for a later run.
    fn clear_staged(work: &Path) {
        for entry in std::fs::read_dir(work).into_iter().flatten().flatten() {
            let path = entry.path();
            let name = entry.file_name();
            if name == MANIFEST_NAME
                || name == SIGNATURE_NAME
                || path.extension().is_some_and(|e| e == "msi")
            {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// The agent service, if it runs now.
    fn running_agent() -> Option<Service> {
        let service = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .ok()?
            .open_service(
                Component::Agent.package(),
                ServiceAccess::QUERY_STATUS | ServiceAccess::START,
            )
            .ok()?;
        let state = service.query_status().ok()?.current_state;
        (state == ServiceState::Running).then_some(service)
    }

    fn ensure_running(service: &Service) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut started = Ok(());
        while Instant::now() < deadline {
            match service
                .query_status()
                .map_err(|e| e.to_string())?
                .current_state
            {
                ServiceState::Running => return Ok(()),
                ServiceState::Stopped => started = service.start::<&str>(&[]),
                _ => {}
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        started.map_err(|e| e.to_string())?;
        Err("it did not start in time".into())
    }

    /// Asked from Windows, not from the environment: an elevated program
    /// inherits variables that the unelevated user can set.
    fn system_dir() -> Result<PathBuf, String> {
        use std::os::windows::ffi::OsStringExt;
        use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
        let mut buf = [0u16; 512];
        // SAFETY: writes at most the length of the slice.
        let len = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
        if len == 0 || len > buf.len() {
            return Err("cannot locate the Windows system directory".into());
        }
        Ok(std::ffi::OsString::from_wide(&buf[..len]).into())
    }

    /// Install one package silently. Returns whether Windows wants a restart.
    fn msiexec(layout: &Layout, name: &str) -> Result<bool, String> {
        const BUSY: i32 = 1618;
        let log = layout.work.join("install.log");
        let system = system_dir()?;
        let windows = system.parent().unwrap_or(&system);
        let mut tries = 0;
        loop {
            let status = Command::new(system.join("msiexec.exe"))
                .env("SystemRoot", windows)
                .env("windir", windows)
                .arg("/i")
                .arg(layout.work.join(name))
                .args(["/qn", "/norestart", "/l*v"])
                .arg(&log)
                .creation_flags(CREATE_NO_WINDOW.0)
                .status()
                .map_err(|e| format!("cannot run Windows Installer: {e}"))?;
            match status.code() {
                Some(0) => return Ok(false),
                Some(3010 | 1641) => return Ok(true),
                Some(BUSY) if tries < 12 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_secs(10));
                }
                Some(BUSY) => {
                    return Err("Windows is busy with another installation. Try again later".into());
                }
                Some(code) => {
                    return Err(format!(
                        "Windows Installer failed with code {code} and kept the previous version. See {}",
                        log.display()
                    ));
                }
                None => return Err("Windows Installer was interrupted".into()),
            }
        }
    }

    fn wait_for_exit(pid: u32, limit: Duration) -> bool {
        use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        use windows::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };
        // SAFETY: plain handle use; closed on every path.
        unsafe {
            let Ok(process) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) else {
                return true; // already gone
            };
            let r = WaitForSingleObject(process, limit.as_millis() as u32);
            let _ = CloseHandle(process);
            r == WAIT_OBJECT_0
        }
    }

    /// Unelevated companion of the updater: start the desktop app again once
    /// the outcome is known, whatever it is.
    pub fn relaunch(args: &[String]) -> Result<(), String> {
        let layout = Layout::system();
        let deadline = Instant::now() + Duration::from_secs(900);
        while read_outcome(&layout).is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(300));
        }
        Command::new(layout.program(Component::Desktop))
            .args(args)
            .current_dir(&layout.bin)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("cannot start flanager: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::tests::{asset, keypair, sign};
    use crate::{Manifest, installed};

    fn layout(dir: &Path) -> Layout {
        let l = Layout {
            bin: dir.join("bin"),
            markers: dir.join("lib"),
            work: dir.join("work"),
        };
        for d in [&l.bin, &l.markers, &l.work] {
            std::fs::create_dir_all(d).unwrap();
        }
        l
    }

    fn format() -> &'static str {
        if cfg!(windows) { "msi" } else { "deb" }
    }

    fn stage(spool: &Path, version: &str, names: &[(&str, Component)]) -> String {
        let (key, public) = keypair();
        let rpm = names.iter().any(|(n, _)| n.ends_with(".rpm"));
        let target = installed::target(if rpm { "rpm" } else { format() });
        let assets = names
            .iter()
            .map(|(n, c)| asset(n, *c, &target, n.as_bytes()))
            .collect();
        let m = Manifest::new(version.parse().unwrap(), 1, assets);
        let (raw, sig) = sign(&key, &m);
        std::fs::create_dir_all(spool).unwrap();
        std::fs::write(spool.join(manifest::MANIFEST_NAME), raw).unwrap();
        std::fs::write(spool.join(manifest::SIGNATURE_NAME), sig).unwrap();
        for (n, _) in names {
            std::fs::write(spool.join(n), n).unwrap();
        }
        public
    }

    #[test]
    fn only_newer_packages_for_installed_components_are_picked() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(dir.path());
        let spool = dir.path().join("spool");
        let both = [("a.pkg", Component::Agent), ("d.pkg", Component::Desktop)];
        let key = stage(&spool, "0.3.0", &both);
        let keys = [key.as_str()];
        let picked = |l: &Layout| {
            verify_spool(&spool, l, &keys)
                .map(|(_, v)| v.iter().map(|p| p.component).collect::<Vec<_>>())
        };
        assert!(picked(&layout).unwrap_err().contains("nothing to install"));
        let mark = |c: Component, v: &str| {
            std::fs::write(layout.marker(c), format!("{} {v}", format())).unwrap()
        };
        mark(Component::Agent, "0.2.0");
        assert_eq!(picked(&layout).unwrap(), [Component::Agent]);
        mark(Component::Desktop, "0.3.0");
        assert_eq!(picked(&layout).unwrap(), [Component::Agent]);
        mark(Component::Agent, "0.4.0");
        assert!(picked(&layout).unwrap_err().contains("not newer"));
        mark(Component::Agent, "0.2.0");
        mark(Component::Desktop, "0.2.0");
        assert_eq!(picked(&layout).unwrap(), Component::ALL);
        // One bad package stops the whole update.
        std::fs::write(spool.join("d.pkg"), "D.pkg").unwrap();
        assert!(picked(&layout).unwrap_err().contains("does not match"));
        let (_, stranger) = keypair();
        assert!(verify_spool(&spool, &layout, &[&stranger]).is_err());
    }

    #[test]
    fn outcome_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(dir.path());
        assert_eq!(read_outcome(&layout), None);
        write_outcome(&layout, "1.0.0", &Err("no".into()));
        let o = read_outcome(&layout).unwrap();
        assert_eq!(
            (o.ok, o.version.as_str(), o.message.as_str()),
            (false, "1.0.0", "no")
        );
        let held = lock(&layout).unwrap();
        assert!(lock(&layout).is_err(), "one update at a time");
        drop(held);
        lock(&layout).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn failures_are_reported_briefly() {
        let dpkg = "Setting up flanager-agent ...\nwrote unit\nerror: systemctl restart failed.\n\
                    dpkg: error processing package\nErrors were encountered";
        assert_eq!(linux::reason(dpkg), "systemctl restart failed");
        assert_eq!(linux::reason("a\nb\n\nc\nd\n"), "b; c; d");
        assert_eq!(linux::reason(""), "");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_broken_update_restores_the_previous_program() {
        struct Fake {
            layout: Layout,
            broken: bool,
            log: Vec<String>,
        }
        impl linux::Runner for Fake {
            fn run(&mut self, program: &str, args: &[&str]) -> Result<(), String> {
                self.log.push(format!(
                    "{} {}",
                    program.rsplit('/').next().unwrap(),
                    args[0]
                ));
                let bin = self.layout.program(Component::Agent);
                if program.ends_with("dpkg") && args[0] == "--install" {
                    std::fs::write(&bin, "new").unwrap();
                    std::fs::write(self.layout.marker(Component::Agent), "deb 0.3.0").unwrap();
                }
                if program.ends_with("rpm") {
                    std::fs::write(&bin, "new").unwrap();
                    std::fs::write(self.layout.marker(Component::Agent), "rpm 0.3.0").unwrap();
                }
                Ok(())
            }
            fn agent_runs(&self, program: &Path) -> bool {
                !(self.broken && std::fs::read(program).unwrap() == b"new")
            }
            fn agent_registered(&self) -> bool {
                true
            }
            fn settle(&self) {}
        }
        for (format, broken) in [("deb", false), ("deb", true), ("rpm", false), ("rpm", true)] {
            let dir = tempfile::tempdir().unwrap();
            let layout = layout(dir.path());
            let bin = layout.program(Component::Agent);
            std::fs::write(&bin, "old").unwrap();
            std::fs::write(layout.marker(Component::Agent), format!("{format} 0.2.0")).unwrap();
            let spool = dir.path().join("spool");
            let package = format!("a.{format}");
            let key = stage(&spool, "0.3.0", &[(&package, Component::Agent)]);
            let (release, packages) = verify_spool(&spool, &layout, &[&key]).unwrap();
            let mut sys = Fake {
                layout: layout.clone(),
                broken,
                log: vec![],
            };
            let r = linux::install(&layout, &packages[0], &release, &mut sys);
            assert!(!layout.work.join(&package).exists());
            let version = layout.installed(Component::Agent).unwrap().version;
            if broken {
                assert!(r.unwrap_err().contains("previous version was restored"));
                assert_eq!(std::fs::read(&bin).unwrap(), b"old");
                assert_eq!(version.to_string(), "0.2.0");
                let expected: &[&str] = if format == "deb" {
                    &["dpkg --install", "flanager-agent agent", "dpkg --configure"]
                } else {
                    // Set up once by the updater itself, once to go back.
                    &[
                        "rpm --upgrade",
                        "flanager-agent agent",
                        "flanager-agent agent",
                    ]
                };
                assert_eq!(sys.log, expected);
            } else {
                r.unwrap();
                assert_eq!(std::fs::read(&bin).unwrap(), b"new");
                assert_eq!(version.to_string(), "0.3.0");
            }
        }
    }
}
