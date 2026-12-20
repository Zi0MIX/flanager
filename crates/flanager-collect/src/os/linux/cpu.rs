//! CPU telemetry from Linux kernel interfaces. Never load modules, wake
//! GPUs, change permissions or issue raw MSR accesses.
mod powercap;
pub use powercap::serve;

use super::read_trim;
use flanager_proto::{HostDetail, LinuxCore, LinuxCpu};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Cpu {
    last_scan: Option<Instant>,
    topology: BTreeMap<(u32, u32), usize>,
    rails: Vec<(String, PathBuf)>,
    energy: powercap::Meter,
}

fn directories(path: &Path) -> impl Iterator<Item = PathBuf> {
    std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
}

fn number(path: PathBuf) -> Option<u32> {
    read_trim(path)?.parse().ok()
}

impl Cpu {
    fn scan(&mut self, sys: &Path) {
        self.topology.clear();
        self.rails.clear();
        for path in directories(&sys.join("devices/system/cpu")) {
            let Some(thread) = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix("cpu"))
                .and_then(|n| n.parse::<usize>().ok())
            else {
                continue;
            };
            let t = path.join("topology");
            if let (Some(package), Some(core)) = (
                number(t.join("physical_package_id")),
                number(t.join("core_id")),
            ) {
                self.topology
                    .entry((package, core))
                    .and_modify(|v| *v = (*v).min(thread))
                    .or_insert(thread);
            }
        }
        let hwmon = sys.join("class/hwmon");
        let mut zen = directories(&hwmon)
            .filter(|p| read_trim(p.join("name")).as_deref() == Some("zenpower"));
        // Do not attribute one socket's rails to the whole machine.
        if let Some(chip) = zen.next()
            && zen.next().is_none()
        {
            for p in directories(&chip) {
                let Some(stem) = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .and_then(|s| s.strip_suffix("_label"))
                else {
                    continue;
                };
                if let Some(name) = read_trim(&p)
                    && matches!(
                        name.as_str(),
                        "SVI2_Core" | "SVI2_SoC" | "SVI2_P_Core" | "SVI2_P_SoC"
                    )
                {
                    self.rails.push((name, chip.join(format!("{stem}_input"))));
                }
            }
        }
        self.energy = powercap::Meter::discover(&sys.join("class/powercap"));
        self.last_scan = Some(Instant::now());
    }

    pub fn fill(&mut self, d: &mut HostDetail, cpus: &[sysinfo::Cpu]) {
        if self
            .last_scan
            .is_none_or(|t| t.elapsed() > Duration::from_secs(300))
        {
            self.scan(Path::new("/sys"));
        }
        let mut data = self.properties(d, |thread| {
            let cpu = cpus.get(thread)?;
            // sysinfo enumerates online logical CPUs. Skip a mismatch on hotplug.
            if cpu.name().strip_prefix("cpu")?.parse::<usize>().ok()? != thread {
                return None;
            }
            let mhz = cpu.frequency();
            (1..=12_000).contains(&mhz).then_some(mhz as f32)
        });
        if self.energy.available() {
            data.package_watts = self.energy.sample(Instant::now());
        } else if let Some(watts) = powercap::local_service() {
            data.package_watts = Some(watts);
            d.local_sensor_service = true;
        }
        if data != LinuxCpu::default() {
            d.linux_cpu = Some(Box::new(data));
        }
    }

    fn properties(&self, d: &HostDetail, clock: impl Fn(usize) -> Option<f32>) -> LinuxCpu {
        let mut data = LinuxCpu::default();
        for (name, path) in &self.rails {
            let Some(value) = read_trim(path).and_then(|v| v.parse::<u64>().ok()) else {
                continue;
            };
            let volts = (1..=3000).contains(&value).then_some(value as f32 / 1000.);
            let watts = (value <= 1_000_000_000).then_some(value as f32 / 1_000_000.);
            match name.as_str() {
                "SVI2_Core" => data.core_voltage = volts,
                "SVI2_SoC" => data.soc_voltage = volts,
                "SVI2_P_Core" => data.core_watts = watts,
                "SVI2_P_SoC" => data.soc_watts = watts,
                _ => (),
            }
        }
        let temps: BTreeMap<u32, f32> = d
            .sensors
            .iter()
            .filter_map(|s| {
                Some((
                    s.label.strip_prefix("coretemp Core ")?.parse().ok()?,
                    s.temp_c,
                ))
            })
            .collect();
        let single = self.topology.keys().next().map(|k| k.0)
            == self.topology.keys().next_back().map(|k| k.0);
        for (&(package, core), &thread) in &self.topology {
            let current_mhz = clock(thread);
            let temperature_c = temps.get(&core).copied().filter(|_| single);
            if current_mhz.is_some() || temperature_c.is_some() {
                data.cores.push(LinuxCore {
                    package,
                    core,
                    current_mhz,
                    temperature_c,
                });
            }
        }
        data
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flanager_proto::TempSensor;
    #[test]
    fn one_clock_per_physical_core_and_named_rails_only() {
        let temp = tempfile::tempdir().unwrap();
        let sys = temp.path().to_owned();
        for thread in 0..4 {
            let dir = sys.join(format!("devices/system/cpu/cpu{thread}/topology"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("core_id"), (thread / 2).to_string()).unwrap();
            std::fs::write(dir.join("physical_package_id"), "0").unwrap();
        }
        let chip = sys.join("class/hwmon/hwmon2");
        std::fs::create_dir_all(&chip).unwrap();
        for (name, val) in [
            ("name", "zenpower"),
            ("in1_label", "SVI2_Core"),
            ("in1_input", "1125"),
            ("power1_label", "SVI2_P_Core"),
            ("power1_input", "24500000"),
        ] {
            std::fs::write(chip.join(name), val).unwrap();
        }
        let mut cpu = Cpu::default();
        cpu.scan(&sys);
        let mut d = HostDetail::default();
        d.sensors.push(TempSensor {
            label: "coretemp Core 1".into(),
            temp_c: 52.,
        });
        let data = cpu.properties(&d, |i| Some(2200. + i as f32));
        assert_eq!(data.cores.len(), 2);
        assert_eq!(data.cores[1].current_mhz, Some(2202.));
        assert_eq!(data.cores[1].temperature_c, Some(52.));
        assert_eq!(data.core_watts, Some(24.5));
        assert_eq!(data.core_voltage, Some(1.125));
        assert_eq!(data.package_watts, None);
    }
}
