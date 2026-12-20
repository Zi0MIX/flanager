//! Prefer directly readable package energy. An optional socket-activated
//! system service exposes only the resulting aggregate, at most once a second.
use super::{directories, read_trim};
use socket2::{Domain, SockAddr, Socket, Type};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SOCKET: &str = "/run/flanager-sensors.sock";
const TICK: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(super) struct Meter {
    packages: Vec<(PathBuf, u64)>,
    last: Option<(Instant, Vec<u64>)>,
    watts: Option<f32>,
}

fn counter(p: &Path) -> Option<u64> {
    read_trim(p)?.parse().ok()
}

impl Meter {
    pub fn discover(root: &Path) -> Self {
        let mut packages = Vec::new();
        for dir in directories(root) {
            // AMD also uses the intel-rapl powercap interface. Do not count
            // subdomains or a second MMIO view of the same counters.
            if !dir
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|s| s.starts_with("intel-rapl:") && s.matches(':').count() == 1)
                || !read_trim(dir.join("name")).is_some_and(|s| s.starts_with("package-"))
            {
                continue;
            }
            let path = dir.join("energy_uj");
            let Some(max) = counter(&dir.join("max_energy_range_uj")) else {
                return Self::default();
            };
            if max == 0 || counter(&path).is_none() {
                return Self::default();
            }
            packages.push((path, max));
        }
        Self {
            packages,
            ..Default::default()
        }
    }

    pub fn available(&self) -> bool {
        !self.packages.is_empty()
    }

    pub fn sample(&mut self, now: Instant) -> Option<f32> {
        if !self.available() {
            return None;
        }
        if self
            .last
            .as_ref()
            .is_some_and(|(at, _)| now.duration_since(*at) < TICK)
        {
            return self.watts;
        }
        self.watts = None;
        let old = self.last.take();
        let counts: Vec<u64> = self
            .packages
            .iter()
            .map(|(p, max)| counter(p).filter(|v| v <= max))
            .collect::<Option<_>>()?;
        self.last = Some((now, counts));
        let (then, prev) = old?;
        let seconds = now.duration_since(then).as_secs_f64();
        if seconds > 12. {
            return None;
        }
        let mut total = 0.;
        for ((new, old), (_, max)) in self.last.as_ref()?.1.iter().zip(prev).zip(&self.packages) {
            let delta = if *new >= old {
                *new - old
            } else {
                max - old + new
            };
            let watts = delta as f64 / 1e6 / seconds;
            if watts > 2000. || delta == 0 {
                return None;
            }
            total += watts;
        }
        self.watts = Some(total as f32);
        self.watts
    }
}

pub(super) fn local_service() -> Option<f32> {
    let meta = std::fs::symlink_metadata(SOCKET).ok()?;
    if meta.uid() != 0 || !meta.file_type().is_socket() {
        return None;
    }
    query(Path::new(SOCKET)).ok().flatten()
}

fn query(path: &Path) -> io::Result<Option<f32>> {
    let sock = Socket::new(Domain::UNIX, Type::STREAM, None)?;
    let timeout = Duration::from_millis(15);
    sock.connect_timeout(&SockAddr::unix(path)?, timeout)?;
    sock.set_read_timeout(Some(timeout))?;
    let mut buf = [0; 4];
    UnixStream::from(sock).read_exact(&mut buf)?;
    let watts = f32::from_le_bytes(buf);
    Ok((watts.is_finite() && watts > 0.).then_some(watts))
}

pub fn serve() -> io::Result<()> {
    if std::env::var("LISTEN_FDS").as_deref() != Ok("1")
        || std::env::var("LISTEN_PID")
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            != Some(std::process::id())
    {
        return Err(io::Error::other(
            "sensors serve requires systemd socket activation",
        ));
    }
    // SAFETY: duplicate the socket supplied by systemd. Only the duplicate
    // becomes owned by Rust. An absent descriptor returns EBADF.
    let fd = unsafe { libc::fcntl(3, libc::F_DUPFD_CLOEXEC, 4) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fcntl returned a new, owned descriptor.
    let listener = unsafe { UnixListener::from_raw_fd(fd) };
    listener.local_addr()?;
    let mut meter = Meter::discover(Path::new("/sys/class/powercap"));
    loop {
        let mut event = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one live listener and one writable pollfd.
        match unsafe { libc::poll(&mut event, 1, 15000) } {
            0 => return Ok(()),
            -1 => {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            _ => (),
        }
        let (mut client, _) = listener.accept()?;
        client.set_nonblocking(true)?;
        // Fixed-size output only. No request parser and no raw energy values.
        let watts = meter.sample(Instant::now()).unwrap_or_default();
        let _ = client.write_all(&watts.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rates_handle_wrap_repeated_frames_and_long_gaps() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_owned();
        let p = dir.join("intel-rapl:0");
        std::fs::create_dir(&p).unwrap();
        std::fs::write(p.join("name"), "package-0").unwrap();
        std::fs::write(p.join("max_energy_range_uj"), "1000000000").unwrap();
        let counter = p.join("energy_uj");
        std::fs::write(&counter, "980000000").unwrap();
        let mut meter = Meter::discover(&dir);
        let t = Instant::now();
        assert_eq!(meter.sample(t), None);
        std::fs::write(&counter, "30000000").unwrap();
        assert_eq!(meter.sample(t + TICK), Some(50.));
        assert_eq!(
            meter.sample(t + TICK + Duration::from_millis(200)),
            Some(50.)
        );
        assert_eq!(meter.sample(t + TICK * 30), None);
    }
    #[test]
    fn socket_only_transfers_a_power_reading() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("power.sock");
        let server = UnixListener::bind(&path).unwrap();
        let handle = std::thread::spawn(move || {
            let (mut peer, _) = server.accept().unwrap();
            peer.write_all(&43.25f32.to_le_bytes()).unwrap();
        });
        let result = query(&path);
        handle.join().unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(result.unwrap(), Some(43.25));
    }
}
