//! Human-readable formatting shared by the UI and the CLI.

const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];

/// `1536` -> `"1.5 KiB"`.
pub fn bytes(n: u64) -> String {
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else if v >= 100.0 {
        format!("{v:.0} {}", UNITS[i])
    } else if v >= 10.0 {
        format!("{v:.1} {}", UNITS[i])
    } else {
        format!("{v:.2} {}", UNITS[i])
    }
}

/// Compact form for tight columns: `"11.2G"`, `"640M"`, `"12K"`.
pub fn bytes_short(n: u64) -> String {
    const SHORT: [&str; 6] = ["B", "K", "M", "G", "T", "P"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < SHORT.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n}B")
    } else if v >= 100.0 {
        format!("{v:.0}{}", SHORT[i])
    } else {
        format!("{v:.1}{}", SHORT[i])
    }
}

/// Bytes per second, SI-style like the spec mock-up: `"4.2 MB/s"`.
pub fn rate(bps: u64) -> String {
    const R: [&str; 5] = ["B/s", "KB/s", "MB/s", "GB/s", "TB/s"];
    let mut v = bps as f64;
    let mut i = 0;
    while v >= 1000.0 && i < R.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    if i == 0 {
        format!("{bps} B/s")
    } else if v >= 100.0 {
        format!("{v:.0} {}", R[i])
    } else {
        format!("{v:.1} {}", R[i])
    }
}

/// `"3d 4h"`, `"5h 12m"`, `"42m"`, `"18s"`.
pub fn duration(secs: u64) -> String {
    let d = secs / 86_400;
    let h = (secs % 86_400) / 3600;
    let m = (secs % 3600) / 60;
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m")
    } else {
        format!("{secs}s")
    }
}

/// `"2h ago"`, `"just now"`.
pub fn ago(secs: u64) -> String {
    if secs < 10 {
        "just now".into()
    } else {
        format!("{} ago", duration(secs))
    }
}

pub fn pct(v: f32) -> String {
    if v >= 10.0 {
        format!("{v:.0}%")
    } else {
        format!("{v:.1}%")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!(bytes(512), "512 B");
        assert_eq!(bytes(1536), "1.50 KiB");
        assert_eq!(bytes(32 * 1024 * 1024 * 1024), "32.0 GiB");
        assert_eq!(bytes_short(11_200_000_000), "10.4G");
        assert_eq!(rate(4_200_000), "4.2 MB/s");
        assert_eq!(rate(999), "999 B/s");
        assert_eq!(duration(7200 + 60 * 5), "2h 5m");
        assert_eq!(duration(90_000), "1d 1h");
        assert_eq!(ago(3), "just now");
        assert_eq!(ago(7200), "2h 0m ago");
        assert_eq!(pct(5.25), "5.2%");
        assert_eq!(pct(34.4), "34%");
    }
}
