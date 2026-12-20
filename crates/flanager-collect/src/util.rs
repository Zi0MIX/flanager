//! Small helpers shared by the collectors.

use std::time::Instant;

/// Maximum command-line length sent over the wire.
pub const MAX_CMDLINE: usize = 1024;

/// Truncate `s` to at most `max` bytes on a char boundary.
pub fn truncate_utf8(mut s: String, max: usize) -> String {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
    s
}

/// Convert a byte delta over `secs` into bytes per second.
pub fn rate(delta: u64, secs: f64) -> u64 {
    if secs <= 0.0 {
        0
    } else {
        (delta as f64 / secs).round() as u64
    }
}

/// Tracks the time between successive samples.
#[derive(Debug)]
pub struct Clock {
    last: Option<Instant>,
}

impl Default for Clock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock {
    pub fn new() -> Self {
        Self { last: None }
    }

    /// Seconds since the previous tick (`None` on the first tick).
    pub fn tick(&mut self) -> Option<f64> {
        let now = Instant::now();
        let prev = self.last.replace(now);
        prev.map(|p| now.duration_since(p).as_secs_f64())
    }

    pub fn since_last(&self) -> Option<f64> {
        self.last.map(|p| p.elapsed().as_secs_f64())
    }
}

/// Network interfaces that mirror traffic already counted on a physical NIC
/// (loopback, bridges, veth pairs, VPN tunnels, Hyper-V virtual switches).
/// They are still listed in the detail view but excluded from host totals.
pub fn is_virtual_interface(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n == "lo"
        || n.starts_with("loopback")
        || n.starts_with("veth")
        || n.starts_with("docker")
        || n.starts_with("br-")
        || n.starts_with("virbr")
        || n.starts_with("vnet")
        || n.starts_with("cni")
        || n.starts_with("flannel")
        || n.starts_with("tailscale")
        || n.starts_with("wg")
        || n.starts_with("tun")
        || n.starts_with("vethernet")
        || n.contains("pseudo-interface")
}

/// Filesystems that are not real storage and are hidden from mount lists.
pub fn is_pseudo_fs(fs: &str) -> bool {
    matches!(
        fs,
        "tmpfs"
            | "devtmpfs"
            | "proc"
            | "sysfs"
            | "cgroup"
            | "cgroup2"
            | "overlay"
            | "squashfs"
            | "devpts"
            | "securityfs"
            | "debugfs"
            | "tracefs"
            | "configfs"
            | "fusectl"
            | "mqueue"
            | "hugetlbfs"
            | "pstore"
            | "bpf"
            | "autofs"
            | "binfmt_misc"
            | "efivarfs"
            | "ramfs"
            | "nsfs"
            | "rpc_pipefs"
            | "fuse.portal"
            | "fuse.gvfsd-fuse"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_on_char_boundary() {
        let s = "ąąą".to_string(); // 2 bytes each
        assert_eq!(truncate_utf8(s.clone(), 3), "ą");
        assert_eq!(truncate_utf8(s.clone(), 100), s);
    }

    #[test]
    fn rate_handles_zero_elapsed() {
        assert_eq!(rate(100, 0.0), 0);
        assert_eq!(rate(100, 0.5), 200);
    }

    #[test]
    fn virtual_interfaces() {
        assert!(is_virtual_interface("lo"));
        assert!(is_virtual_interface("veth12ab"));
        assert!(is_virtual_interface("vEthernet (WSL)"));
        assert!(is_virtual_interface("tailscale0"));
        assert!(!is_virtual_interface("eth0"));
        assert!(!is_virtual_interface("enp3s0"));
        assert!(!is_virtual_interface("Ethernet 2"));
    }
}
