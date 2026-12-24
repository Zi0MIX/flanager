//! Temperature sensors from `/sys/class/hwmon`.
//!
//! The sensor list (file paths and labels) is discovered once and refreshed
//! every few minutes; each sample then only reads the `temp*_input` files.
//! Each read asks the device's driver (an NVMe drive even sends a command),
//! so the parent does it on a [`crate::device::DeviceThread`].

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use flanager_proto::types::TempSensor;

use super::disks::is_whole_disk;
use super::power::RuntimePm;
use super::{read_i64, read_trim};

const RESCAN_EVERY: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
struct Temp {
    /// Display label, e.g. "k10temp Tctl" or "nvme Composite (nvme0)".
    label: String,
    input: PathBuf,
    /// Runtime PM of the sensor's device (a GPU's hwmon): not read while
    /// it is suspended, which would wake it.
    pm: Option<RuntimePm>,
}

#[derive(Debug, Clone)]
struct Drive {
    input: PathBuf,
    /// drivetemp (SATA/SAS): asking a spun-down disk may spin it up.
    spinning_media: bool,
    pm: Option<RuntimePm>,
}

#[derive(Debug, Default)]
struct Scan {
    sensors: Vec<Temp>,
    /// Best-ranked CPU package sensors (the hottest one is reported).
    cpu: Vec<PathBuf>,
    /// Whole block device name -> drive temperature input.
    drives: HashMap<String, Drive>,
}

pub(super) enum Ask {
    Cpu,
    /// Everything. Lists the disks known to be spinning (recent I/O).
    All(HashSet<String>),
}

impl crate::device::Request for Ask {
    fn kind(&self) -> u8 {
        matches!(self, Self::All(_)) as u8
    }
}

#[derive(Default)]
pub(super) struct Temperatures {
    pub cpu: Option<f32>,
    /// Empty when only the CPU was asked for.
    pub sensors: Vec<TempSensor>,
    /// Whole block device name -> temperature. Likewise.
    pub drives: HashMap<String, f32>,
}

/// For [`crate::device::DeviceThread`].
pub(super) fn open() -> crate::device::Reader<Ask, Temperatures> {
    let mut hwmon = Hwmon::default();
    Box::new(move |ask| Temperatures {
        cpu: hwmon.cpu_temp(),
        sensors: match &ask {
            Ask::Cpu => Vec::new(),
            Ask::All(_) => hwmon.sensors(),
        },
        drives: match &ask {
            Ask::Cpu => HashMap::new(),
            Ask::All(spinning) => hwmon.drive_temps(&|dev| spinning.contains(dev)),
        },
    })
}

#[derive(Default)]
struct Hwmon {
    scan: Scan,
    scanned_at: Option<Instant>,
}

impl Hwmon {
    fn ensure_scanned(&mut self) {
        if self.scanned_at.is_none_or(|t| t.elapsed() > RESCAN_EVERY) {
            self.scan = scan_at(Path::new("/sys/class/hwmon"), Path::new("/sys/block"));
            self.scanned_at = Some(Instant::now());
        }
    }

    pub fn cpu_temp(&mut self) -> Option<f32> {
        self.ensure_scanned();
        self.scan
            .cpu
            .iter()
            .filter_map(|p| read_temp(p))
            .reduce(f32::max)
    }

    pub fn sensors(&mut self) -> Vec<TempSensor> {
        self.ensure_scanned();
        self.scan
            .sensors
            .iter()
            .filter(|t| !t.pm.as_ref().is_some_and(RuntimePm::asleep))
            .filter_map(|t| {
                Some(TempSensor {
                    label: t.label.clone(),
                    temp_c: read_temp(&t.input)?,
                })
            })
            .collect()
    }

    /// Drive temperatures. `spinning` says whether a disk is known to be
    /// spinning (recent I/O); SATA/SAS disks that are not are skipped, since
    /// the query may spin them up.
    pub fn drive_temps(&mut self, spinning: &dyn Fn(&str) -> bool) -> HashMap<String, f32> {
        self.ensure_scanned();
        self.scan
            .drives
            .iter()
            .filter(|(dev, d)| {
                !(d.spinning_media && !spinning(dev))
                    && !d.pm.as_ref().is_some_and(RuntimePm::asleep)
            })
            .filter_map(|(dev, d)| Some((dev.clone(), read_temp(&d.input)?)))
            .collect()
    }
}

/// Millidegrees to degrees; implausible readings (disconnected probes report
/// values like -273 or 255) are dropped.
fn read_temp(path: &Path) -> Option<f32> {
    let c = read_i64(path)? as f32 / 1000.0;
    (c > -40.0 && c < 150.0).then_some(c)
}

#[derive(Debug, Clone)]
struct ChipTemp {
    idx: u32,
    label: Option<String>,
    input: PathBuf,
}

#[derive(Debug, Clone)]
struct Chip {
    name: String,
    hwmon: String,
    dev: Option<PathBuf>,
    dev_name: Option<String>,
    temps: Vec<ChipTemp>,
}

fn read_chip(dir: &Path) -> Option<Chip> {
    let name = read_trim(dir.join("name"))?;
    let dev = std::fs::canonicalize(dir.join("device")).ok();
    let dev_name = dev
        .as_ref()
        .and_then(|d| d.file_name())
        .map(|n| n.to_string_lossy().into_owned());
    let mut temps: Vec<ChipTemp> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let f = e.file_name();
            let f = f.to_str()?;
            let idx: u32 = f
                .strip_prefix("temp")?
                .strip_suffix("_input")?
                .parse()
                .ok()?;
            Some(ChipTemp {
                idx,
                label: read_trim(dir.join(format!("temp{idx}_label"))).filter(|l| !l.is_empty()),
                input: e.path(),
            })
        })
        .collect();
    temps.sort_by_key(|t| t.idx);
    Some(Chip {
        name,
        hwmon: dir.file_name()?.to_string_lossy().into_owned(),
        dev,
        dev_name,
        temps,
    })
}

/// Rank of a sensor as the CPU package temperature (lower is better).
fn cpu_rank(chip: &str, label: Option<&str>, idx: u32) -> Option<u8> {
    match (chip, label) {
        ("k10temp" | "zenpower", Some("Tdie")) => Some(0),
        ("k10temp" | "zenpower", Some("Tctl")) => Some(1),
        ("k10temp" | "zenpower", None) if idx == 1 => Some(2),
        ("coretemp", Some(l)) if l.starts_with("Package id") => Some(0),
        // ARM SoCs (Raspberry Pi and similar).
        ("cpu_thermal" | "soc_thermal", _) if idx == 1 => Some(3),
        _ => None,
    }
}

fn scan_at(hwmon_root: &Path, block_root: &Path) -> Scan {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(hwmon_root)
        .map(|rd| rd.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    // hwmon2 before hwmon10.
    dirs.sort_by_key(|p| {
        p.file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix("hwmon"))
            .and_then(|n| n.parse::<u32>().ok())
            .unwrap_or(u32::MAX)
    });
    let chips: Vec<Chip> = dirs.iter().filter_map(|d| read_chip(d)).collect();

    let mut name_count: HashMap<&str, usize> = HashMap::new();
    for c in &chips {
        *name_count.entry(c.name.as_str()).or_default() += 1;
    }

    let mut scan = Scan::default();
    let mut best_rank = u8::MAX;
    for chip in &chips {
        // Disk temperatures are listed per disk (below), where reads can be
        // limited to disks that are spinning anyway.
        if chip.name == "drivetemp" {
            continue;
        }
        let dup = name_count[chip.name.as_str()] > 1;
        let pm = chip.dev.as_deref().and_then(RuntimePm::probe);
        let asleep = pm.as_ref().is_some_and(RuntimePm::asleep);
        for t in &chip.temps {
            // Skip broken probes, without waking a suspended device to ask.
            if !asleep && read_temp(&t.input).is_none() {
                continue;
            }
            let sensor = t.label.clone().unwrap_or_else(|| format!("temp{}", t.idx));
            let mut label = format!("{} {}", chip.name, sensor);
            if dup {
                let which = chip.dev_name.as_deref().unwrap_or(&chip.hwmon);
                label = format!("{label} ({which})");
            }
            scan.sensors.push(Temp {
                label,
                input: t.input.clone(),
                pm: pm.clone(),
            });
            if let Some(rank) = cpu_rank(&chip.name, t.label.as_deref(), t.idx) {
                if rank < best_rank {
                    best_rank = rank;
                    scan.cpu.clear();
                }
                if rank == best_rank {
                    scan.cpu.push(t.input.clone());
                }
            }
        }
    }

    // Drive temperatures: NVMe controllers and SATA/SAS (drivetemp) chips
    // whose device is (an ancestor of) the block device's device.
    let disks: Vec<(String, Option<PathBuf>)> = std::fs::read_dir(block_root)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_str()?.to_string();
                    is_whole_disk(&name)
                        .then(|| (name, std::fs::canonicalize(e.path().join("device")).ok()))
                })
                .collect()
        })
        .unwrap_or_default();
    for chip in chips
        .iter()
        .filter(|c| c.name == "nvme" || c.name == "drivetemp")
    {
        let Some(input) = chip
            .temps
            .iter()
            .find(|t| t.label.as_deref() == Some("Composite"))
            .or_else(|| chip.temps.first())
            .map(|t| t.input.clone())
        else {
            continue;
        };
        for (disk, disk_dev) in &disks {
            let by_path = matches!((disk_dev, &chip.dev), (Some(d), Some(c)) if d.starts_with(c));
            // Native NVMe multipath links namespaces to the subsystem, so
            // also match controller "nvme0" to namespace "nvme0n1".
            let by_name = chip.name == "nvme"
                && chip.dev_name.as_deref().is_some_and(|c| {
                    disk.strip_prefix(c).is_some_and(|r| {
                        r.starts_with('n') && r[1..].bytes().all(|b| b.is_ascii_digit())
                    })
                });
            if by_path || by_name {
                scan.drives.entry(disk.clone()).or_insert_with(|| Drive {
                    input: input.clone(),
                    spinning_media: chip.name == "drivetemp",
                    pm: chip.dev.as_deref().and_then(RuntimePm::probe),
                });
            }
        }
    }
    scan
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn cpu_ranking() {
        assert_eq!(cpu_rank("k10temp", Some("Tctl"), 1), Some(1));
        assert_eq!(cpu_rank("k10temp", Some("Tdie"), 2), Some(0));
        assert_eq!(cpu_rank("k10temp", Some("Tccd1"), 3), None);
        assert_eq!(cpu_rank("coretemp", Some("Package id 0"), 1), Some(0));
        assert_eq!(cpu_rank("coretemp", Some("Core 0"), 2), None);
        assert_eq!(cpu_rank("nvme", Some("Composite"), 1), None);
        assert_eq!(cpu_rank("cpu_thermal", None, 1), Some(3));
    }

    fn write(p: &Path, s: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    }

    /// Fake sysfs: k10temp, coretemp-less AMD box with two NVMe drives and
    /// one SATA disk with drivetemp.
    #[test]
    fn scans_fake_sysfs() {
        let root = std::env::temp_dir().join(format!("flanager-hwmon-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let devices = root.join("devices");
        let hw = root.join("hwmon");
        let block = root.join("block");

        let pci_cpu = devices.join("pci0/0000:00:18.3");
        let nvme0 = devices.join("pci0/0000:01:00.0/nvme/nvme0");
        let nvme1 = devices.join("pci0/0000:02:00.0/nvme/nvme1");
        let sata = devices.join("pci0/0000:03:00.0/ata1/host0/target0:0:0/0:0:0:0");
        for d in [&pci_cpu, &nvme0, &nvme1, &sata] {
            fs::create_dir_all(d).unwrap();
        }

        // hwmon0: k10temp
        write(&hw.join("hwmon0/name"), "k10temp\n");
        symlink(&pci_cpu, hw.join("hwmon0/device")).unwrap();
        write(&hw.join("hwmon0/temp1_input"), "61250\n");
        write(&hw.join("hwmon0/temp1_label"), "Tctl\n");
        write(&hw.join("hwmon0/temp3_input"), "55000\n");
        write(&hw.join("hwmon0/temp3_label"), "Tccd1\n");
        // hwmon1/2: nvme controllers (one attached to the PCI device, as on
        // older kernels), hwmon10: drivetemp, hwmon3: broken sensor.
        write(&hw.join("hwmon1/name"), "nvme\n");
        symlink(&nvme0, hw.join("hwmon1/device")).unwrap();
        write(&hw.join("hwmon1/temp1_input"), "40850\n");
        write(&hw.join("hwmon1/temp1_label"), "Composite\n");
        write(&hw.join("hwmon2/name"), "nvme\n");
        symlink(devices.join("pci0/0000:02:00.0"), hw.join("hwmon2/device")).unwrap();
        write(&hw.join("hwmon2/temp1_input"), "45000\n");
        write(&hw.join("hwmon10/name"), "drivetemp\n");
        symlink(&sata, hw.join("hwmon10/device")).unwrap();
        write(&hw.join("hwmon10/temp1_input"), "33000\n");
        write(&hw.join("hwmon3/name"), "acpitz\n");
        write(&hw.join("hwmon3/temp1_input"), "-273000\n");

        fs::create_dir_all(&block).unwrap();
        for (name, dev) in [("nvme0n1", &nvme0), ("nvme1n1", &nvme1), ("sda", &sata)] {
            fs::create_dir_all(block.join(name)).unwrap();
            symlink(dev, block.join(name).join("device")).unwrap();
        }
        fs::create_dir_all(block.join("loop0")).unwrap();

        let scan = scan_at(&hw, &block);
        let labels: Vec<&str> = scan.sensors.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "k10temp Tctl",
                "k10temp Tccd1",
                "nvme Composite (nvme0)",
                "nvme temp1 (0000:02:00.0)",
            ]
        );
        assert_eq!(scan.cpu, [hw.join("hwmon0/temp1_input")]);
        assert_eq!(scan.drives.len(), 3);
        assert_eq!(read_temp(&scan.drives["nvme0n1"].input), Some(40.85));
        assert_eq!(read_temp(&scan.drives["nvme1n1"].input), Some(45.0));
        assert_eq!(read_temp(&scan.drives["sda"].input), Some(33.0));
        assert!(scan.drives["sda"].spinning_media);
        assert!(!scan.drives["nvme0n1"].spinning_media);
        assert!(
            !scan
                .sensors
                .iter()
                .any(|t| t.label.starts_with("drivetemp")),
            "drivetemp is read per disk only"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
