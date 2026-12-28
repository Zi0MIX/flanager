//! Number and unit formatting for the UI. One set of rules everywhere:
//!
//! - Capacities are binary (KiB, MiB, GiB): one decimal below 100 units,
//!   whole units above. A `used / total` pair names the unit once when both
//!   sides share it.
//! - Rates are decimal bytes per second (kB/s, MB/s): one decimal below 10
//!   units, whole units above.
//! - Percentages: whole from 10, one decimal below, `0%` for zero and
//!   `<0.1%` for tiny positives.
//! - Missing values are `—`, distinct from a measured zero.
//!
//! The CLI keeps `flanager_proto::fmt`, so its output does not change.

pub const MISSING: &str = "—";

const CAP: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
const CAP_SHORT: [&str; 6] = ["B", "K", "M", "G", "T", "P"];

/// Scale `n` to binary units: (value, unit index).
fn scale_bin(n: u64) -> (f64, usize) {
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < CAP.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    // Rounding can carry to 1024 of a unit ("1024 MiB"); promote instead.
    if i > 0 && i < CAP.len() - 1 && round_cap(v) >= 1024.0 {
        v /= 1024.0;
        i += 1;
    }
    (v, i)
}

fn round_cap(v: f64) -> f64 {
    if v >= 100.0 {
        v.round()
    } else {
        (v * 10.0).round() / 10.0
    }
}

fn num_cap(v: f64, i: usize) -> String {
    if i == 0 || v >= 100.0 {
        format!("{v:.0}")
    } else {
        format!("{v:.1}")
    }
}

/// `"512 B"`, `"1.5 KiB"`, `"10.2 GiB"`, `"930 GiB"`.
pub fn cap(n: u64) -> String {
    let (v, i) = scale_bin(n);
    format!("{} {}", num_cap(v, i), CAP[i])
}

/// Compact capacity for tight cells: `"512B"`, `"1.5K"`, `"10.2G"`.
pub fn cap_short(n: u64) -> String {
    let (v, i) = scale_bin(n);
    format!("{}{}", num_cap(v, i), CAP_SHORT[i])
}

/// `"7.3 / 8.0 GiB"`, or `"650 MiB / 7.0 GiB"` when the units differ.
pub fn cap_pair(used: u64, total: u64) -> String {
    let (u, ui) = scale_bin(used);
    let (t, ti) = scale_bin(total);
    if ui == ti {
        format!("{} / {} {}", num_cap(u, ui), num_cap(t, ti), CAP[ti])
    } else {
        format!("{} / {}", cap(used), cap(total))
    }
}

/// `"7.3/8.0G"`, or `"650M/7.0G"` when the units differ.
pub fn cap_pair_short(used: u64, total: u64) -> String {
    let (u, ui) = scale_bin(used);
    let (t, ti) = scale_bin(total);
    if ui == ti {
        format!("{}/{}{}", num_cap(u, ui), num_cap(t, ti), CAP_SHORT[ti])
    } else {
        format!("{}/{}", cap_short(used), cap_short(total))
    }
}

const RATE: [&str; 5] = ["B/s", "kB/s", "MB/s", "GB/s", "TB/s"];
const RATE_SHORT: [&str; 5] = ["B", "k", "M", "G", "T"];

fn scale_dec(n: u64) -> (f64, usize) {
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1000.0 && i < RATE.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    if i > 0 && i < RATE.len() - 1 && round_rate(v) >= 1000.0 {
        v /= 1000.0;
        i += 1;
    }
    (v, i)
}

fn round_rate(v: f64) -> f64 {
    if v >= 10.0 {
        v.round()
    } else {
        (v * 10.0).round() / 10.0
    }
}

fn num_rate(v: f64, i: usize) -> String {
    if i == 0 || v >= 10.0 {
        format!("{v:.0}")
    } else {
        format!("{v:.1}")
    }
}

/// `"980 B/s"`, `"4.2 kB/s"`, `"31 MB/s"`.
pub fn rate(bps: u64) -> String {
    let (v, i) = scale_dec(bps);
    format!("{} {}", num_rate(v, i), RATE[i])
}

/// Compact rate for table cells, at most six characters: `"0"`, `"980B"`,
/// `"4.2k"`, `"31M"`. The column heading carries the "/s".
pub fn rate_short(bps: u64) -> String {
    if bps == 0 {
        return "0".into();
    }
    let (v, i) = scale_dec(bps);
    format!("{}{}", num_rate(v, i), RATE_SHORT[i])
}

/// `"8.7%"`, `"34%"`, `"0%"`, `"<0.1%"`.
pub fn pct(v: f32) -> String {
    format!("{}%", pct_num(v))
}

/// [`pct`] without the sign, for columns headed "CPU%".
pub fn pct_num(v: f32) -> String {
    if v <= 0.0 || !v.is_finite() {
        "0".into()
    } else if v < 0.05 {
        "<0.1".into()
    } else if v < 9.95 {
        format!("{v:.1}")
    } else {
        format!("{v:.0}")
    }
}

/// Two largest units, without a trailing zero unit: `"3d 4h"`, `"2h"`,
/// `"5h 12m"`, `"42m"`, `"18s"`.
pub fn duration(secs: u64) -> String {
    let d = secs / 86_400;
    let h = (secs % 86_400) / 3600;
    let m = (secs % 3600) / 60;
    match (d, h, m) {
        (d, 0, _) if d > 0 => format!("{d}d"),
        (d, h, _) if d > 0 => format!("{d}d {h}h"),
        (_, h, 0) if h > 0 => format!("{h}h"),
        (_, h, m) if h > 0 => format!("{h}h {m}m"),
        (_, _, m) if m > 0 => format!("{m}m"),
        _ => format!("{secs}s"),
    }
}

/// The largest unit alone, for tight places: `"14d"`, `"5h"`, `"42m"`.
pub fn duration_short(secs: u64) -> String {
    match secs {
        86_400.. => format!("{}d", secs / 86_400),
        3600.. => format!("{}h", secs / 3600),
        60.. => format!("{}m", secs / 60),
        _ => format!("{secs}s"),
    }
}

/// `"just now"`, `"12s ago"`, `"2h 14m ago"`.
pub fn ago(secs: u64) -> String {
    if secs < 3 {
        "just now".into()
    } else {
        format!("{} ago", duration(secs))
    }
}

/// `"63 °C"`.
pub fn temp(c: f32) -> String {
    format!("{c:.0} °C")
}

pub fn opt<T>(v: Option<T>, f: impl FnOnce(T) -> String) -> String {
    v.map(f).unwrap_or_else(|| MISSING.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const K: u64 = 1024;
    const M: u64 = K * K;
    const G: u64 = M * K;

    #[test]
    fn capacities() {
        assert_eq!(cap(512), "512 B");
        assert_eq!(cap(1536), "1.5 KiB");
        assert_eq!(cap(10 * G + G / 5), "10.2 GiB");
        assert_eq!(cap(930 * G), "930 GiB");
        // 1023.96 MiB rounds to a whole GiB rather than "1024 MiB".
        assert_eq!(cap(1024 * M - 40 * K), "1.0 GiB");
        assert_eq!(cap_short(650 * M), "650M");
        assert_eq!(cap_short(7 * G), "7.0G");
        assert_eq!(cap_short(0), "0B");
    }

    #[test]
    fn pairs_share_a_unit_only_when_equal() {
        assert_eq!(cap_pair(7 * G + 3 * G / 10, 8 * G), "7.3 / 8.0 GiB");
        assert_eq!(cap_pair(650 * M, 7 * G), "650 MiB / 7.0 GiB");
        assert_eq!(cap_pair_short(10 * G, 16 * G), "10.0/16.0G");
        assert_eq!(cap_pair_short(650 * M, 7 * G), "650M/7.0G");
    }

    #[test]
    fn rates() {
        assert_eq!(rate(980), "980 B/s");
        assert_eq!(rate(4_200), "4.2 kB/s");
        assert_eq!(rate(31_400_000), "31 MB/s");
        assert_eq!(rate(999_600), "1.0 MB/s");
        assert_eq!(rate_short(0), "0");
        assert_eq!(rate_short(980), "980B");
        assert_eq!(rate_short(355_000), "355k");
        assert_eq!(rate_short(13_200_000), "13M");
        assert!(rate_short(999_999_999_999).len() <= 6);
    }

    #[test]
    fn percentages() {
        assert_eq!(pct(0.0), "0%");
        assert_eq!(pct(0.01), "<0.1%");
        assert_eq!(pct(8.66), "8.7%");
        assert_eq!(pct(9.97), "10%");
        assert_eq!(pct(34.4), "34%");
        assert_eq!(pct(240.0), "240%");
        assert_eq!(pct_num(f32::NAN), "0");
    }

    #[test]
    fn durations() {
        assert_eq!(duration(18), "18s");
        assert_eq!(duration(42 * 60), "42m");
        assert_eq!(duration(7200), "2h");
        assert_eq!(duration(7200 + 300), "2h 5m");
        assert_eq!(duration(86_400), "1d");
        assert_eq!(duration(90_000), "1d 1h");
        assert_eq!(duration_short(14 * 86_400 + 7200), "14d");
        assert_eq!(duration_short(7200 + 300), "2h");
        assert_eq!(duration_short(59), "59s");
        assert_eq!(ago(1), "just now");
        assert_eq!(ago(7200), "2h ago");
    }
}
