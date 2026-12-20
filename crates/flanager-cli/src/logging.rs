//! tracing setup. `RUST_LOG` overrides the default `info` level.

use std::io::IsTerminal;

use tracing_subscriber::EnvFilter;

fn filter() -> EnvFilter {
    EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new("info,wgpu=warn,wgpu_hal=warn,wgpu_core=warn,naga=warn,eframe=warn,egui_wgpu=warn,winit=warn")
    })
}

pub fn init_stderr() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter())
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .with_target(false)
        .try_init();
}

/// Log panics through tracing as well, so they reach the service log
/// (a Windows service has no stderr) before the default hook runs.
pub fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        tracing::error!(
            "panic in thread {}: {info}",
            thread.name().unwrap_or("<unnamed>")
        );
        default(info);
    }));
}

/// Largest size of `agent.log` before it is moved to `agent.log.1`.
#[cfg(windows)]
const LOG_LIMIT: u64 = 5 << 20;

/// An append-only log file that keeps at most two generations of
/// [`LOG_LIMIT`] bytes, so a chatty failure can never fill the disk.
#[cfg(any(windows, test))]
struct RotatingFile {
    path: std::path::PathBuf,
    file: Option<std::fs::File>,
    size: u64,
    limit: u64,
}

#[cfg(any(windows, test))]
impl RotatingFile {
    fn open(path: std::path::PathBuf, limit: u64) -> std::io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        let size = file.metadata().map(|m| m.len()).unwrap_or(0);
        let mut f = Self {
            path,
            file: Some(file),
            size,
            limit,
        };
        if f.size >= limit {
            f.rotate();
        }
        Ok(f)
    }

    fn rotate(&mut self) {
        self.file = None;
        let old = self.path.with_extension("log.1");
        let _ = std::fs::remove_file(&old);
        if std::fs::rename(&self.path, &old).is_err() {
            // Cannot move it aside (locked by a reader): start it over.
            let _ = std::fs::remove_file(&self.path);
        }
        self.file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.path)
            .ok();
        self.size = 0;
    }
}

#[cfg(any(windows, test))]
impl std::io::Write for RotatingFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.size >= self.limit {
            self.rotate();
        }
        match self.file.as_mut() {
            Some(f) => {
                let n = f.write(buf)?;
                self.size += n as u64;
                Ok(n)
            }
            // Logging must never fail the caller; drop the line.
            None => Ok(buf.len()),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self.file.as_mut() {
            Some(f) => f.flush(),
            None => Ok(()),
        }
    }
}

/// Windows services have no console: log to `agent.log` next to the config,
/// rotated to `agent.log.1` whenever it reaches 5 MiB.
#[cfg(windows)]
pub fn init_service_file(config: &std::path::Path) {
    let dir = config
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    match RotatingFile::open(dir.join("agent.log"), LOG_LIMIT) {
        Ok(f) => {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter())
                .with_writer(std::sync::Mutex::new(f))
                .with_ansi(false)
                .with_target(false)
                .try_init();
        }
        Err(_) => init_stderr(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn log_file_rotates_and_stays_bounded() {
        let dir = std::env::temp_dir().join(format!("flanager-logtest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.log");
        let mut f = RotatingFile::open(path.clone(), 1000).unwrap();
        let line = [b'x'; 99];
        for _ in 0..1000 {
            f.write_all(&line).unwrap();
            f.write_all(b"\n").unwrap();
        }
        f.flush().unwrap();
        let cur = std::fs::metadata(&path).unwrap().len();
        let old = std::fs::metadata(path.with_extension("log.1"))
            .unwrap()
            .len();
        assert!(cur <= 1000, "current log is {cur} bytes");
        assert!(old <= 1100, "rotated log is {old} bytes");
        // Reopening a full log rotates it immediately.
        std::fs::write(&path, vec![b'y'; 2000]).unwrap();
        let f = RotatingFile::open(path.clone(), 1000).unwrap();
        assert_eq!(f.size, 0);
        assert_eq!(
            std::fs::metadata(path.with_extension("log.1"))
                .unwrap()
                .len(),
            2000
        );
        drop(f);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
