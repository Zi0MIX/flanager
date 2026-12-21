//! Receives a signed release from a viewer and hands it to the privileged
//! installer.
//!
//! A viewer is only a courier. The agent accepts a package when a trusted
//! release key signed its manifest, it is newer than what is installed, and
//! this machine opted in with `allow_updates`. A stolen viewer certificate
//! can therefore at most install a genuine newer release.
//!
//! On Linux the agent itself cannot change the system: it leaves the files
//! in its state directory, and a root helper started by a systemd path unit
//! verifies them again and installs them. On Windows the service already
//! runs as SYSTEM and starts the updater itself.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use flanager_proto::AgentUpdate;
use flanager_update::installed::{Component, Installed, Layout};
use flanager_update::manifest::{Checker, MANIFEST_NAME, SIGNATURE_NAME};
use flanager_update::{Asset, SignedManifest, TRUSTED_KEYS, Version};

/// A transfer must finish within this time and keep moving, so that a viewer
/// cannot hold the only slot.
const TRANSFER_LIMIT: Duration = Duration::from_secs(1800);
const IDLE_LIMIT: Duration = Duration::from_secs(60);
/// How long the privileged installer may take to report a result.
const INSTALL_LIMIT: Duration = Duration::from_secs(900);

type Launch = Arc<dyn Fn(&Path) -> Result<(), String> + Send + Sync>;

pub struct Receiver {
    pub enabled: bool,
    pub installed: Option<Installed>,
    pub keys: Vec<String>,
    pub spool: PathBuf,
    /// Start the privileged installer on the finished spool.
    pub launch: Launch,
    pub layout: Layout,
    pub busy: Arc<AtomicBool>,
}

impl Receiver {
    /// The receiver for this machine's installation.
    pub fn system(enabled: bool) -> Self {
        let layout = Layout::system();
        #[cfg(windows)]
        let spool = layout.work.join("incoming");
        #[cfg(not(windows))]
        let spool = PathBuf::from(flanager_update::installed::LINUX_SPOOL);
        Self {
            enabled,
            installed: layout.running(Component::Agent),
            keys: TRUSTED_KEYS.iter().map(|k| k.to_string()).collect(),
            spool,
            launch: Arc::new(launch),
            layout,
            busy: Arc::default(),
        }
    }

    fn blocked(&self) -> Option<String> {
        if self.installed.is_none() {
            return Some("not installed from a package; update it by hand".into());
        }
        if !self.enabled {
            return Some("updates are off; set allow_updates = true in agent.toml".into());
        }
        #[cfg(target_os = "linux")]
        if self.layout == Layout::system() && !crate::service::systemd::updates_ready() {
            return Some("the update helper is missing; run flanager-agent agent install".into());
        }
        None
    }

    pub fn describe(&self) -> AgentUpdate {
        AgentUpdate {
            target: self.installed.as_ref().map(Installed::target),
            blocked: self.blocked(),
            last: flanager_update::apply::read_outcome(&self.layout),
        }
    }

    /// Check a release and prepare to receive the package for this machine.
    pub fn begin(&self, manifest: &[u8], signature: &str) -> Result<Incoming, String> {
        if let Some(why) = self.blocked() {
            return Err(why);
        }
        let installed = self
            .installed
            .as_ref()
            .ok_or("not installed from a package")?;
        let keys: Vec<&str> = self.keys.iter().map(String::as_str).collect();
        let release =
            SignedManifest::verify(manifest, signature, &keys).map_err(|e| e.to_string())?;
        release.require_newer(&installed.version)?;
        let target = installed.target();
        let asset = release
            .asset(Component::Agent, &target)
            .ok_or_else(|| format!("release {} has no {target} package", release.version))?
            .clone();
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err("another update is already in progress".into());
        }
        let slot = Slot {
            busy: self.busy.clone(),
        };
        let fail = |e: std::io::Error| format!("cannot store the update: {e}");
        clear(&self.spool).map_err(fail)?;
        std::fs::create_dir_all(&self.spool).map_err(fail)?;
        std::fs::write(self.spool.join(MANIFEST_NAME), release.raw()).map_err(fail)?;
        std::fs::write(self.spool.join(SIGNATURE_NAME), release.signature()).map_err(fail)?;
        let file = std::fs::File::create_new(self.spool.join(&asset.name)).map_err(fail)?;
        Ok(Incoming {
            check: Checker::new(&asset),
            started: Instant::now(),
            last_part: Instant::now(),
            version: release.version.clone(),
            asset,
            file,
            spool: self.spool.clone(),
            launch: self.launch.clone(),
            layout: self.layout.clone(),
            slot,
        })
    }
}

/// Remove files left by an earlier transfer. Only plain files at the top
/// level are ever created there.
fn clear(spool: &Path) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(spool) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Hand the finished spool to the root helper: `flanager-update.path` waits
/// for this file.
#[cfg(not(windows))]
fn launch(spool: &Path) -> Result<(), String> {
    std::fs::write(spool.join(flanager_update::installed::REQUEST_NAME), b"")
        .map_err(|e| format!("cannot request the installation: {e}"))
}

#[cfg(windows)]
fn launch(spool: &Path) -> Result<(), String> {
    flanager_update::apply::apply(spool, TRUSTED_KEYS, None)
}

/// Frees the transfer slot when dropped.
struct Slot {
    busy: Arc<AtomicBool>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.busy.store(false, Ordering::SeqCst);
    }
}

/// One package on its way in.
pub struct Incoming {
    version: Version,
    asset: Asset,
    check: Checker,
    file: std::fs::File,
    started: Instant,
    last_part: Instant,
    spool: PathBuf,
    launch: Launch,
    layout: Layout,
    slot: Slot,
}

impl Incoming {
    pub fn version(&self) -> &Version {
        &self.version
    }

    pub fn asset(&self) -> &Asset {
        &self.asset
    }

    /// Why this transfer should be given up, if it should. Asked regularly:
    /// a viewer that only keeps its connection alive sends no parts.
    pub fn overdue(&self) -> Option<String> {
        (self.started.elapsed() > TRANSFER_LIMIT || self.last_part.elapsed() > IDLE_LIMIT)
            .then(|| "the transfer took too long".into())
    }

    pub fn write(&mut self, part: &[u8]) -> Result<(), String> {
        if let Some(why) = self.overdue() {
            return Err(why);
        }
        self.last_part = Instant::now();
        // Checked first: never store more than the release promised.
        self.check.update(part)?;
        self.file
            .write_all(part)
            .map_err(|e| format!("cannot store the update: {e}"))
    }

    /// Verify the complete package and start the installer.
    pub fn finish(self) -> Result<(), String> {
        self.check.finish()?;
        self.file
            .sync_all()
            .map_err(|e| format!("cannot store the update: {e}"))?;
        drop(self.file);
        let before = flanager_update::apply::read_outcome(&self.layout);
        (self.launch)(&self.spool)?;
        // Another transfer would replace the files being installed. A
        // successful update normally ends this process first.
        let (layout, slot) = (self.layout, self.slot);
        std::thread::spawn(move || {
            let _slot = slot;
            let started = Instant::now();
            while started.elapsed() < INSTALL_LIMIT {
                let now = flanager_update::apply::read_outcome(&layout);
                if now.is_some() && now != before {
                    break;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_transfer_that_stops_moving_is_given_up() {
        let dir = tempfile::tempdir().unwrap();
        let asset = Asset {
            name: "a".into(),
            component: Component::Agent,
            target: "t".into(),
            size: 2,
            sha256: String::new(),
        };
        let mut i = Incoming {
            version: Version::new(1, 0, 0),
            check: Checker::new(&asset),
            asset,
            file: std::fs::File::create(dir.path().join("a")).unwrap(),
            started: Instant::now(),
            last_part: Instant::now(),
            spool: dir.path().into(),
            launch: Arc::new(|_| Ok(())),
            layout: Layout {
                bin: dir.path().into(),
                markers: dir.path().into(),
                work: dir.path().into(),
            },
            slot: Slot {
                busy: Arc::default(),
            },
        };
        i.write(b"x").unwrap();
        assert_eq!(i.overdue(), None);
        i.last_part -= IDLE_LIMIT + Duration::from_secs(1);
        assert!(i.overdue().is_some());
        assert!(i.write(b"y").is_err());
    }
}
