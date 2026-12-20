//! Filesystem usage, read on a thread of its own.
//!
//! statfs on a filesystem whose server or daemon stopped answering (a hard
//! NFS mount, a stopped FUSE daemon) blocks until it answers, possibly
//! forever. Doing that on the sampler thread would freeze the whole agent,
//! so the sampler only ever reads the last result and asks for a refresh.
//! On Linux, network and FUSE filesystems are not queried at all: polling
//! them costs a round trip each time and keeps automounts from expiring.

use std::sync::Arc;
use std::time::{Duration, Instant};

use flanager_proto::types::MountStats;
use parking_lot::{Condvar, Mutex};

/// Usage changes slowly; this is also the most the worker is asked to do.
const REFRESH_EVERY: Duration = Duration::from_secs(5);
/// A refresh taking longer than this is reported once in the log.
const STALL_AFTER: Duration = Duration::from_secs(30);

#[derive(Default)]
struct State {
    list: Vec<MountStats>,
    refreshed: Option<Instant>,
    busy_since: Option<Instant>,
    wanted: bool,
    stop: bool,
    stall_logged: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

pub struct MountWatcher {
    shared: Arc<Shared>,
}

impl MountWatcher {
    /// Start the worker and its first refresh. If the thread cannot be
    /// started, mounts are simply not reported.
    pub fn start() -> Self {
        let shared = Arc::new(Shared::default());
        shared.state.lock().wanted = true;
        let worker = shared.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("flanager-mounts".into())
            .spawn(move || run(&worker))
        {
            tracing::warn!("mount statistics disabled: cannot start thread: {e}");
        }
        Self { shared }
    }

    /// The most recent usage figures; asks for fresh ones when they are old.
    /// Never waits for the filesystem.
    pub fn latest(&self) -> Vec<MountStats> {
        let now = Instant::now();
        let mut st = self.shared.state.lock();
        match st.busy_since {
            Some(since) if now.duration_since(since) > STALL_AFTER && !st.stall_logged => {
                st.stall_logged = true;
                tracing::warn!(
                    "a filesystem is not responding to statfs; disk usage is not updated until it does"
                );
            }
            Some(_) => {}
            None => {
                if st
                    .refreshed
                    .is_none_or(|t| now.duration_since(t) >= REFRESH_EVERY)
                {
                    st.wanted = true;
                    self.shared.wake.notify_one();
                }
            }
        }
        st.list.clone()
    }
}

impl Drop for MountWatcher {
    fn drop(&mut self) {
        // Not joined: the worker may be stuck in statfs.
        self.shared.state.lock().stop = true;
        self.shared.wake.notify_one();
    }
}

fn run(shared: &Shared) {
    let mut source = Source::new();
    loop {
        {
            let mut st = shared.state.lock();
            while !st.wanted && !st.stop {
                shared.wake.wait(&mut st);
            }
            if st.stop {
                return;
            }
            st.wanted = false;
            st.busy_since = Some(Instant::now());
        }
        let mut list = source.read();
        list.sort_by(|a, b| a.mount_point.cmp(&b.mount_point));
        list.dedup_by(|a, b| a.mount_point == b.mount_point);
        let mut st = shared.state.lock();
        st.list = list;
        st.refreshed = Some(Instant::now());
        st.busy_since = None;
        if std::mem::take(&mut st.stall_logged) {
            tracing::info!("filesystems respond again; disk usage is updated");
        }
    }
}

#[cfg(target_os = "linux")]
struct Source;

#[cfg(target_os = "linux")]
impl Source {
    fn new() -> Self {
        Self
    }

    fn read(&mut self) -> Vec<MountStats> {
        let Ok(table) = std::fs::read_to_string("/proc/self/mounts") else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for line in table.lines() {
            let mut f = line.split(' ');
            let (Some(_), Some(file), Some(fs)) = (f.next(), f.next(), f.next()) else {
                continue;
            };
            let mount_point = unescape_mount_path(file);
            // Single files bind-mounted into containers (/etc/hosts and the
            // like) are not filesystems worth listing.
            if !worth_querying(fs, &mount_point) || !std::path::Path::new(&mount_point).is_dir() {
                continue;
            }
            if let Some((total, avail)) = statfs(&mount_point)
                && total > 0
            {
                out.push(MountStats {
                    mount_point,
                    fs_type: fs.to_string(),
                    used_bytes: total.saturating_sub(avail),
                    total_bytes: total,
                });
            }
        }
        out
    }
}

/// Local, real filesystems only: no pseudo filesystems, nothing whose
/// answer comes over the network or from a user-space daemon.
#[cfg(any(target_os = "linux", test))]
fn worth_querying(fs: &str, mount_point: &str) -> bool {
    let remote_or_daemon = matches!(
        fs,
        "nfs"
            | "nfs4"
            | "cifs"
            | "smb3"
            | "smbfs"
            | "ceph"
            | "glusterfs"
            | "lustre"
            | "afs"
            | "ncpfs"
            | "davfs"
            | "fuse"
            | "autofs"
            | "rootfs"
            | "iso9660"
    ) || fs.starts_with("fuse.");
    let system_path = |p: &str| mount_point == p || mount_point.starts_with(&format!("{p}/"));
    !remote_or_daemon
        && !crate::util::is_pseudo_fs(fs)
        && !system_path("/proc")
        && !system_path("/sys")
        && !(system_path("/run") && !system_path("/run/media"))
}

/// /proc/mounts escapes space, tab, newline and backslash as octal.
#[cfg(any(target_os = "linux", test))]
fn unescape_mount_path(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            out.push((b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0'));
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// (total, available to unprivileged users) in bytes.
#[cfg(target_os = "linux")]
// The statvfs field types are narrower than u64 on 32-bit targets.
#[allow(clippy::unnecessary_cast)]
fn statfs(path: &str) -> Option<(u64, u64)> {
    let c = std::ffi::CString::new(path).ok()?;
    let mut st = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    loop {
        // SAFETY: NUL-terminated path, out pointer to a statvfs.
        if unsafe { libc::statvfs(c.as_ptr(), st.as_mut_ptr()) } == 0 {
            break;
        }
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return None;
        }
    }
    // SAFETY: statvfs succeeded and filled the struct.
    let st = unsafe { st.assume_init() };
    let frsize = st.f_frsize as u64;
    Some((
        (st.f_blocks as u64).saturating_mul(frsize),
        (st.f_bavail as u64).saturating_mul(frsize),
    ))
}

#[cfg(not(target_os = "linux"))]
struct Source(Option<sysinfo::Disks>);

#[cfg(not(target_os = "linux"))]
impl Source {
    fn new() -> Self {
        Self(None)
    }

    fn read(&mut self) -> Vec<MountStats> {
        let disks = self.0.get_or_insert_with(sysinfo::Disks::new);
        disks.refresh(true);
        disks
            .list()
            .iter()
            .filter(|d| !crate::util::is_pseudo_fs(&d.file_system().to_string_lossy()))
            .filter(|d| d.total_space() > 0)
            .map(|d| MountStats {
                mount_point: d.mount_point().to_string_lossy().into_owned(),
                fs_type: d.file_system().to_string_lossy().into_owned(),
                used_bytes: d.total_space().saturating_sub(d.available_space()),
                total_bytes: d.total_space(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_remote_daemon_and_system_filesystems() {
        for (fs, at) in [
            ("nfs4", "/mnt/nas"),
            ("cifs", "/mnt/share"),
            ("fuse.sshfs", "/home/u/remote"),
            ("fuse", "/tmp/x"),
            ("autofs", "/efi"),
            ("tmpfs", "/tmp"),
            ("ext4", "/run/user/1000/x"),
            ("ext4", "/sys/fs/x"),
        ] {
            assert!(!worth_querying(fs, at), "{fs} at {at}");
        }
        for (fs, at) in [
            ("ext4", "/"),
            ("btrfs", "/home"),
            ("vfat", "/boot/efi"),
            ("fuseblk", "/mnt/usb"),
            ("xfs", "/run/media/u/disk"),
            ("ext4", "/system"),
        ] {
            assert!(worth_querying(fs, at), "{fs} at {at}");
        }
    }

    #[test]
    fn mount_paths_are_unescaped() {
        assert_eq!(unescape_mount_path(r"/mnt/my\040disk"), "/mnt/my disk");
        assert_eq!(unescape_mount_path(r"/a\134b"), r"/a\b");
        assert_eq!(unescape_mount_path(r"/odd\04"), r"/odd\04");
        assert_eq!(unescape_mount_path("/plain"), "/plain");
    }

    #[test]
    fn latest_never_waits_and_fills_in() {
        let w = MountWatcher::start();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut list = w.latest();
        while list.is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            list = w.latest();
        }
        assert!(!list.is_empty(), "no filesystems reported");
    }
}
