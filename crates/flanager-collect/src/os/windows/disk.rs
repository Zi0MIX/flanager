//! Physical disk throughput, IOPS and busy time from PDH `PhysicalDisk(*)`.

use std::collections::BTreeMap;

use flanager_proto::types::DiskStats;

use super::pdh::{self, Counter, Query};

#[derive(Default, Clone, Copy)]
struct Vals {
    read_bps: Option<f64>,
    write_bps: Option<f64>,
    reads: Option<f64>,
    writes: Option<f64>,
    idle: Option<f64>,
}

pub struct DiskPdh {
    read_bytes: Counter,
    write_bytes: Counter,
    reads: Counter,
    writes: Counter,
    idle: Counter,
    query: Query,
    /// Totals and per-disk stats from the last collection.
    pub total: Option<(u64, u64)>,
    pub disks: Vec<DiskStats>,
}

impl DiskPdh {
    pub fn new() -> Option<Self> {
        let query = Query::open()?;
        let read_bytes = query.add(r"\PhysicalDisk(*)\Disk Read Bytes/sec")?;
        let write_bytes = query.add(r"\PhysicalDisk(*)\Disk Write Bytes/sec")?;
        let reads = query.add(r"\PhysicalDisk(*)\Disk Reads/sec")?;
        let writes = query.add(r"\PhysicalDisk(*)\Disk Writes/sec")?;
        let idle = query.add(r"\PhysicalDisk(*)\% Idle Time")?;
        // Prime the rate counters so the first real sample has data.
        query.collect();
        Some(Self {
            read_bytes,
            write_bytes,
            reads,
            writes,
            idle,
            query,
            total: None,
            disks: Vec::new(),
        })
    }

    /// Collect once and refresh `total` and `disks`.
    pub fn refresh(&mut self) {
        self.total = None;
        self.disks.clear();
        if !self.query.collect() {
            return;
        }
        let mut by_inst: BTreeMap<String, Vals> = BTreeMap::new();
        fn read(c: &mut Counter, map: &mut BTreeMap<String, Vals>, set: fn(&mut Vals, f64)) {
            c.for_each(|name, v| set(map.entry(pdh::to_string(name)).or_default(), v));
        }
        read(&mut self.read_bytes, &mut by_inst, |s, v| {
            s.read_bps = Some(v)
        });
        read(&mut self.write_bytes, &mut by_inst, |s, v| {
            s.write_bps = Some(v)
        });
        read(&mut self.reads, &mut by_inst, |s, v| s.reads = Some(v));
        read(&mut self.writes, &mut by_inst, |s, v| s.writes = Some(v));
        read(&mut self.idle, &mut by_inst, |s, v| s.idle = Some(v));

        for (inst, v) in by_inst {
            let rd = v.read_bps.map(|b| b.max(0.0).round() as u64);
            let wr = v.write_bps.map(|b| b.max(0.0).round() as u64);
            if inst == "_Total" {
                if let (Some(r), Some(w)) = (rd, wr) {
                    self.total = Some((r, w));
                }
                continue;
            }
            self.disks.push(DiskStats {
                device: disk_label(&inst),
                read_bps: rd.unwrap_or(0),
                write_bps: wr.unwrap_or(0),
                read_iops: v.reads.map(|x| x.max(0.0) as f32),
                write_iops: v.writes.map(|x| x.max(0.0) as f32),
                busy_pct: v.idle.map(busy_from_idle),
                temp_c: None,
            });
        }
    }
}

/// `% Idle Time` -> busy percent, clamped (the counter overshoots slightly).
pub fn busy_from_idle(idle: f64) -> f32 {
    (100.0 - idle).clamp(0.0, 100.0) as f32
}

/// PDH instance `0 C: D:` -> `Disk 0 (C: D:)`; `1` -> `Disk 1`.
pub fn disk_label(inst: &str) -> String {
    let inst = inst.trim();
    match inst.split_once(' ') {
        Some((num, letters)) if num.bytes().all(|b| b.is_ascii_digit()) => {
            format!("Disk {num} ({})", letters.trim())
        }
        None if !inst.is_empty() && inst.bytes().all(|b| b.is_ascii_digit()) => {
            format!("Disk {inst}")
        }
        _ => inst.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels() {
        assert_eq!(disk_label("0 C:"), "Disk 0 (C:)");
        assert_eq!(disk_label("1 D: E:"), "Disk 1 (D: E:)");
        assert_eq!(disk_label("2"), "Disk 2");
        assert_eq!(disk_label("odd name"), "odd name");
    }

    #[test]
    fn busy() {
        assert_eq!(busy_from_idle(100.0), 0.0);
        assert_eq!(busy_from_idle(25.0), 75.0);
        assert_eq!(busy_from_idle(-3.0), 100.0);
        assert_eq!(busy_from_idle(104.0), 0.0);
    }
}
