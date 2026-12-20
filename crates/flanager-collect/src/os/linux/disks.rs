//! Whole-device disk I/O from `/proc/diskstats`.

use std::collections::HashMap;
use std::time::Instant;

use flanager_proto::types::DiskStats;

use crate::util::rate;

/// `/proc/diskstats` sectors are always 512 bytes, whatever the device's
/// logical block size.
const SECTOR: u64 = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Counters {
    reads: u64,
    sectors_read: u64,
    writes: u64,
    sectors_written: u64,
    /// Milliseconds the device had I/O in flight.
    io_ticks_ms: u64,
}

/// Physical whole disks only: no partitions, loop, ram, zram, device-mapper
/// or md devices (those would double-count the underlying disk).
pub(super) fn is_whole_disk(name: &str) -> bool {
    fn digits(s: &str) -> bool {
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
    }
    fn letters(s: &str) -> bool {
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase())
    }
    if let Some(rest) = name.strip_prefix("nvme") {
        // nvme<ctrl>n<ns>; not nvme0n1p1 or the hidden nvme0c0n1 paths.
        return rest
            .split_once('n')
            .is_some_and(|(c, n)| digits(c) && digits(n));
    }
    if let Some(rest) = name.strip_prefix("mmcblk") {
        return digits(rest);
    }
    ["xvd", "sd", "vd", "hd"]
        .iter()
        .find_map(|p| name.strip_prefix(p))
        .is_some_and(letters)
}

pub(super) fn parse_diskstats(text: &str) -> Vec<(String, Counters)> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let name = f.nth(2)?;
            if !is_whole_disk(name) {
                return None;
            }
            let v: Vec<u64> = f.take(10).map(|x| x.parse().unwrap_or(0)).collect();
            if v.len() < 10 {
                return None;
            }
            Some((
                name.to_string(),
                Counters {
                    reads: v[0],
                    sectors_read: v[2],
                    writes: v[4],
                    sectors_written: v[6],
                    io_ticks_ms: v[9],
                },
            ))
        })
        .collect()
}

#[derive(Default)]
pub(super) struct DiskTracker {
    prev: HashMap<String, Counters>,
    prev_at: Option<Instant>,
    last: Vec<DiskStats>,
    /// When each device last had I/O.
    active_at: HashMap<String, Instant>,
}

impl DiskTracker {
    /// Read the counters and return the summed (read, write) bytes/s; per
    /// device results are kept for [`Self::last`].
    pub fn sample(&mut self) -> (u64, u64) {
        let Ok(text) = std::fs::read_to_string("/proc/diskstats") else {
            self.last.clear();
            return (0, 0);
        };
        let now = Instant::now();
        let secs = self.prev_at.map(|t| now.duration_since(t).as_secs_f64());
        let cur = parse_diskstats(&text);
        let (rd, wr, rows) = compute(&self.prev, &cur, secs);
        for row in &rows {
            if row.read_bps > 0 || row.write_bps > 0 {
                self.active_at.insert(row.device.clone(), now);
            }
        }
        self.prev = cur.into_iter().collect();
        self.prev_at = Some(now);
        self.last = rows;
        (rd, wr)
    }

    pub fn last(&self) -> &[DiskStats] {
        &self.last
    }

    /// Whether `device` had I/O within `within`: a disk that did is spinning,
    /// so asking it for its temperature cannot spin it up.
    pub fn recently_active(&self, device: &str, within: std::time::Duration) -> bool {
        self.active_at
            .get(device)
            .is_some_and(|t| t.elapsed() <= within)
    }
}

fn compute(
    prev: &HashMap<String, Counters>,
    cur: &[(String, Counters)],
    secs: Option<f64>,
) -> (u64, u64, Vec<DiskStats>) {
    let mut rd_total = 0;
    let mut wr_total = 0;
    let mut rows = Vec::with_capacity(cur.len());
    for (name, c) in cur {
        let mut row = DiskStats {
            device: name.clone(),
            ..Default::default()
        };
        if let (Some(p), Some(secs)) = (prev.get(name), secs.filter(|s| *s > 0.0)) {
            let d = |a: u64, b: u64| a.saturating_sub(b);
            row.read_bps = rate(d(c.sectors_read, p.sectors_read) * SECTOR, secs);
            row.write_bps = rate(d(c.sectors_written, p.sectors_written) * SECTOR, secs);
            row.read_iops = Some((d(c.reads, p.reads) as f64 / secs) as f32);
            row.write_iops = Some((d(c.writes, p.writes) as f64 / secs) as f32);
            let busy = d(c.io_ticks_ms, p.io_ticks_ms) as f64 / (secs * 1000.0) * 100.0;
            row.busy_pct = Some(busy.clamp(0.0, 100.0) as f32);
            rd_total += row.read_bps;
            wr_total += row.write_bps;
        }
        rows.push(row);
    }
    (rd_total, wr_total, rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_disk_filter() {
        for yes in [
            "nvme0n1", "nvme12n3", "sda", "sdab", "vda", "xvdb", "hdc", "mmcblk0",
        ] {
            assert!(is_whole_disk(yes), "{yes}");
        }
        for no in [
            "nvme0n1p1",
            "nvme0c0n1",
            "nvme0",
            "sda1",
            "vda3",
            "loop0",
            "ram0",
            "zram0",
            "dm-0",
            "md127",
            "mmcblk0p1",
            "mmcblk0boot0",
            "sr0",
            "sd",
        ] {
            assert!(!is_whole_disk(no), "{no}");
        }
    }

    const T0: &str = "\
 253       0 vda 1000 10 20000 500 2000 20 40000 900 0 3000 1400 0 0 0 0 0 0
 253       1 vda1 271 3562 34588 77 2 0 2 0 0 21 79 4 0 2420240 1 0 0
 251       0 zram0 11479893 0 91841672 98244 20736912 0 165928000 339589 0 661391 437833 0 0 0 0 0 0
 259       0 nvme0n1 10 0 80 1 5 0 40 1 0 10 2
   7       0 loop0 1 0 2 0 0 0 0 0 0 0 0
";
    const T1: &str = "\
 253       0 vda 1100 10 22048 500 2050 20 44096 900 0 3500 1400 0 0 0 0 0 0
 259       0 nvme0n1 10 0 80 1 5 0 40 1 0 10 2
";

    #[test]
    fn parses_and_rates() {
        let p0 = parse_diskstats(T0);
        assert_eq!(
            p0.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            ["vda", "nvme0n1"]
        );
        let prev: HashMap<_, _> = p0.into_iter().collect();
        let cur = parse_diskstats(T1);
        let (rd, wr, rows) = compute(&prev, &cur, Some(2.0));
        // 2048 sectors in 2 s = 524288 B/s; 4096 sectors = 1 MiB/s.
        assert_eq!((rd, wr), (524_288, 1_048_576));
        let vda = &rows[0];
        assert_eq!(vda.read_iops, Some(50.0));
        assert_eq!(vda.write_iops, Some(25.0));
        assert_eq!(vda.busy_pct, Some(25.0));
        assert_eq!(rows[1].busy_pct, Some(0.0));

        // First sample: rows listed, no rates.
        let (rd, _, rows) = compute(&HashMap::new(), &cur, None);
        assert_eq!(rd, 0);
        assert_eq!(rows[0].busy_pct, None);
    }
}
