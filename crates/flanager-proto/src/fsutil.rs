//! Bounded reads of small configuration files.

use std::io::{self, Read};
use std::path::Path;

/// Largest config, certificate or key file read.
pub const MAX_SMALL_FILE: u64 = 1 << 20;

/// Read a regular file of at most `max` bytes. Devices, FIFOs and
/// directories are refused before opening (a FIFO would block forever, and
/// `/dev/zero` would never end).
pub fn read_bytes(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    let md = std::fs::metadata(path)?;
    if !md.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut buf = Vec::with_capacity(md.len().min(max) as usize);
    std::fs::File::open(path)?
        .take(max + 1)
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("larger than {max} bytes"),
        ));
    }
    Ok(buf)
}

/// [`read_bytes`] for UTF-8 text.
pub fn read_text(path: &Path, max: u64) -> io::Result<String> {
    String::from_utf8(read_bytes(path, max)?)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "not valid UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_directories_and_oversized_files() {
        let dir = std::env::temp_dir().join(format!("flanager-fsutil-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(read_bytes(&dir, 10).is_err());
        let f = dir.join("big");
        std::fs::write(&f, vec![b'a'; 100]).unwrap();
        assert!(read_bytes(&f, 99).is_err());
        assert_eq!(read_bytes(&f, 100).unwrap().len(), 100);
        let _ = std::fs::remove_dir_all(&dir);
        #[cfg(unix)]
        assert!(read_bytes(Path::new("/dev/zero"), 10).is_err());
    }
}
