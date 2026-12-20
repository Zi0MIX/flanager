//! Desktop Summit Ridge and Vermeer sensor layouts. See AMD Family 17h
//! PPR, Linux k10temp and LibreHardwareMonitor's Amd17Cpu for plane order.
mod api;
mod vermeer;
use super::Snapshot;
use flanager_proto::{PawnIoStats, RyzenCore, RyzenInfo, RyzenStats};
use std::path::PathBuf;
use std::time::Instant;
use windows::Win32::System::SystemInformation::{
    CacheData, CacheInstruction, CacheUnified, GetLogicalProcessorInformation, RelationCache,
    RelationProcessorCore, SYSTEM_LOGICAL_PROCESSOR_INFORMATION,
};
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadAffinityMask};

const KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\PawnIO";

fn directory() -> Option<PathBuf> {
    let dir = PathBuf::from(super::super::sys::registry_string(KEY, "InstallLocation")?);
    dir.is_absolute().then_some(dir)
}

pub(super) fn installed() -> bool {
    directory().is_some_and(|p| p.join("AMDFamily17.bin").is_file()) && cpu().is_some()
}

struct Cpu {
    family: u32,
    model: u32,
    stepping: u32,
    offset: f32,
}

#[allow(unused_unsafe)] // __cpuid is unsafe on Rust 1.90.
fn cpu() -> Option<Cpu> {
    // SAFETY: CPUID is available on x64. Check brand leaves before use.
    unsafe {
        use std::arch::x86_64::__cpuid;
        let vendor = __cpuid(0);
        if [vendor.ebx, vendor.edx, vendor.ecx] != [0x68747541, 0x69746e65, 0x444d4163]
            || __cpuid(0x80000000).eax < 0x80000004
        {
            return None;
        }
        let id = __cpuid(1).eax;
        let family = ((id >> 8) & 15) + ((id >> 20) & 255);
        let model = ((id >> 4) & 15) | ((id >> 12) & 0xf0);
        if !matches!((family, model), (0x17, 1) | (0x19, 0x21)) {
            return None;
        }
        let mut bytes = Vec::new();
        for leaf in 0x80000002..=0x80000004 {
            let r = __cpuid(leaf);
            for v in [r.eax, r.ebx, r.ecx, r.edx] {
                bytes.extend(v.to_le_bytes());
            }
        }
        let name = String::from_utf8_lossy(&bytes);
        if !["Ryzen 3 ", "Ryzen 5 ", "Ryzen 7 ", "Ryzen 9 "]
            .iter()
            .any(|s| name.contains(s))
        {
            return None;
        }
        let offset = if ["1600X", "1700X", "1800X"].iter().any(|s| name.contains(s)) {
            20.0
        } else {
            0.0
        };
        Some(Cpu {
            family,
            model,
            stepping: id & 15,
            offset,
        })
    }
}

fn physical_cores(info: &mut RyzenInfo) -> Vec<usize> {
    type Entry = SYSTEM_LOGICAL_PROCESSOR_INFORMATION;
    let mut bytes = 0;
    // SAFETY: size query followed by a typed, aligned allocation. Failure
    // (including topology changes) omits core data instead of guessing SMT.
    unsafe {
        let _ = GetLogicalProcessorInformation(None, &mut bytes);
        let mut items = vec![Entry::default(); bytes as usize / size_of::<Entry>()];
        if items.is_empty()
            || bytes as usize != size_of_val(items.as_slice())
            || GetLogicalProcessorInformation(Some(items.as_mut_ptr()), &mut bytes).is_err()
        {
            return vec![];
        }
        // RelationCache gives one entry per distinct cache. L1/L2 are per
        // core, while multiple CCXs contribute to the total L3 capacity.
        for item in items.iter().filter(|e| e.Relationship == RelationCache) {
            let c = item.Anonymous.Cache;
            let kib = c.Size / 1024;
            #[allow(non_upper_case_globals, reason = "Windows cache type constants")]
            match (c.Level, c.Type) {
                (1, CacheData) => info.cache_kib[0] = Some(kib),
                (1, CacheInstruction) => info.cache_kib[1] = Some(kib),
                (2, CacheUnified) => info.cache_kib[2] = Some(kib),
                (3, CacheUnified) => *info.cache_kib[3].get_or_insert(0) += kib,
                _ => {}
            }
        }
        let mut masks = items
            .iter()
            .filter(|e| e.Relationship == RelationProcessorCore && e.ProcessorMask != 0)
            .map(|e| 1usize << e.ProcessorMask.trailing_zeros())
            .collect::<Vec<_>>();
        masks.sort_unstable();
        masks
    }
}

// Only use a chipset explicitly identified in the firmware board name.
fn chipset(board: &str) -> String {
    let board = board.to_ascii_uppercase();
    [
        "A320", "B350", "X370", "B450", "X470", "A520", "B550", "X570",
    ]
    .into_iter()
    .find(|name| {
        board
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|s| s == *name)
    })
    .map(|name| format!("AMD {name}"))
    .unwrap_or_default()
}

// DDR4 UMC DimmCfg and DramTiming1/2 fields (ZenStates-Core DDR4Dictionary).
fn memory_clock(raw: u32) -> Option<u16> {
    let ratio = raw & 127;
    (12..=96)
        .contains(&ratio)
        .then_some(((ratio * 100 + 1) / 3) as u16)
}

fn timings(a: u32, b: u32) -> Option<[u8; 4]> {
    let values = [a & 63, (a >> 16) & 63, (b >> 16) & 63, (a >> 8) & 127];
    (values[..3].iter().all(|v| (4..=48).contains(v)) && (10..=100).contains(&values[3]))
        .then_some(values.map(|v| v as u8))
}

fn temperature(raw: u32, offset: f32) -> Option<f32> {
    let range = raw & 0x80000 != 0 || raw & 0x30000 == 0x30000;
    let temp = (raw >> 21) as f32 * 0.125 - if range { 49.0 } else { 0.0 } - offset;
    (temp > 0.0 && temp <= 125.0).then_some(temp)
}

fn voltage(raw: u32) -> Option<f32> {
    let vid = (raw >> 16) & 255;
    (vid > 0 && vid < 248).then_some(1.55 - vid as f32 * 0.00625)
}

fn clock(status: u64) -> Option<f32> {
    let divisor = (status >> 8) & 63;
    let mhz = 200.0 * (status & 255) as f32 / divisor as f32;
    (mhz > 0.0 && mhz <= 8000.0).then_some(mhz)
}

#[derive(Default)]
struct Energy(Option<(Instant, u32)>);

impl Energy {
    fn watts(&mut self, now: Instant, count: Option<u64>, joules: Option<f32>) -> Option<f32> {
        let prev = self.0.take();
        let count = count? as u32;
        self.0 = Some((now, count));
        let (last, old) = prev?;
        let seconds = now.duration_since(last).as_secs_f32();
        let delta = count.wrapping_sub(old);
        let watts = delta as f32 * joules? / seconds;
        ((0.1..=4.0).contains(&seconds) && delta != 0 && watts <= 1000.0).then_some(watts)
    }
}

pub(super) struct Reader {
    module: api::Module,
    smu: Option<api::Module>,
    cpu: Cpu,
    info: RyzenInfo,
    joules: Option<f32>,
    package: Energy,
    cores: Vec<(usize, Energy)>,
}

impl Reader {
    pub fn open() -> Result<Self, &'static str> {
        let cpu = cpu().ok_or("unsupported PawnIO CPU")?;
        let dir = directory().ok_or("PawnIO is not installed")?;
        let module = api::Module::open(&dir)?;
        let smu = (cpu.family == 0x19)
            .then(|| api::Module::vermeer(&dir))
            .flatten();
        let joules = module
            .msr(0xc0010299)
            .map(|v| ((v >> 8) & 31) as i32)
            .filter(|&n| n > 0)
            .map(|n| 2f32.powi(-n));
        let board = super::super::sys::registry_string(
            r"HARDWARE\DESCRIPTION\System\BIOS",
            "BaseBoardProduct",
        )
        .unwrap_or_default();
        let mut info = RyzenInfo {
            family: Some(cpu.family),
            model: Some(cpu.model),
            stepping: Some(cpu.stepping),
            socket: "Socket AM4".into(),
            chipset: chipset(&board),
            ..Default::default()
        };
        if let Some([ratio, a, b]) = module.memory() {
            info.memory_mhz = memory_clock(ratio);
            info.timings = timings(a, b);
        }
        let cores = physical_cores(&mut info)
            .into_iter()
            .map(|m| (m, Energy::default()))
            .collect();
        Ok(Self {
            module,
            smu,
            cpu,
            info,
            joules,
            package: Energy::default(),
            cores,
        })
    }

    pub fn sample(&mut self) -> Result<Snapshot, String> {
        let [temp, flags, core, soc] = self.module.sensors(self.cpu.family == 0x19);
        let plane =
            |bit: u32, raw: Option<u32>| (flags? & bit == 0).then(|| voltage(raw?)).flatten();
        let mut data = RyzenStats {
            info: self.info.clone(),
            live_supported: true,
            temperature_c: temp.and_then(|v| temperature(v, self.cpu.offset)),
            soc_voltage: plane(2, soc),
            ..Default::default()
        };
        let mut extra = PawnIoStats {
            package_watts: self.package.watts(
                Instant::now(),
                self.module.msr(0xc001029b),
                self.joules,
            ),
            core_voltage: plane(1, core),
            ..Default::default()
        };
        for (mask, energy) in &mut self.cores {
            // SAFETY: one thread per physical core in this processor group.
            // Restore the worker's previous affinity after each pair of reads.
            let (freq, count) = unsafe {
                let thread = GetCurrentThread();
                let old = SetThreadAffinityMask(thread, *mask);
                if old == 0 {
                    (None, None)
                } else {
                    let pair = (self.module.msr(0xc0010293), self.module.msr(0xc001029a));
                    SetThreadAffinityMask(thread, old);
                    pair
                }
            };
            data.cores.push(RyzenCore {
                current_mhz: freq.and_then(clock),
                ..Default::default()
            });
            extra
                .core_watts
                .push(energy.watts(Instant::now(), count, self.joules));
        }
        if !extra.core_watts.is_empty() {
            data.core_watts = extra.core_watts.iter().copied().sum();
        }
        if data.temperature_c.is_none()
            && data.cores.iter().all(|c| c.current_mhz.is_none())
            && extra.package_watts.is_none()
            && extra.core_voltage.is_none()
            && data.soc_voltage.is_none()
        {
            return Err("PawnIO returned no sensor readings".into());
        }
        if let Some(table) = self.smu.as_ref().and_then(api::Module::table) {
            vermeer::apply(&table, &mut data);
        }
        Ok(Snapshot {
            data,
            pawnio: extra,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn zen_formats_and_invalid_registers() {
        assert_eq!(temperature(400 << 21, 0.), Some(50.));
        assert_eq!(temperature(400 << 21, 20.), Some(30.));
        assert_eq!(temperature((792 << 21) | 0x80000, 0.), Some(50.));
        assert_eq!(temperature(u32::MAX, 0.), None);
        assert!((voltage(88 << 16).unwrap() - 1.0).abs() < f32::EPSILON);
        assert_eq!(voltage(0), None);
        assert_eq!(clock((8 << 8) | 120), Some(3000.));
        assert_eq!(clock(120), None);
    }

    #[test]
    fn ddr4_and_chipset_require_recognizable_values() {
        assert_eq!(memory_clock(48), Some(1600));
        assert_eq!(memory_clock(54), Some(1800));
        assert_eq!(memory_clock(u32::MAX), None);
        assert_eq!(timings(0x16162a12, 0x160000), Some([18, 22, 22, 42]));
        assert_eq!(timings(0, 0), None);
        assert_eq!(timings(u32::MAX, u32::MAX), None);
        assert_eq!(chipset("PRIME X470-PRO"), "AMD X470");
        assert_eq!(chipset("B450 TOMAHAWK"), "AMD B450");
        assert_eq!(chipset("OEM X4700"), "");
    }

    #[test]
    fn watts_handle_rollover_gaps_and_reset() {
        let mut energy = Energy::default();
        let now = Instant::now();
        let mut tick =
            |sec, count| energy.watts(now + Duration::from_secs(sec), count, Some(1. / 65536.));
        assert_eq!(tick(0, Some(0xffff0000)), None);
        assert_eq!(tick(1, Some(65536)), Some(2.));
        assert_eq!(tick(2, None), None);
        assert_eq!(tick(3, Some(65536)), None);
        assert_eq!(tick(4, Some(0)), None);
        assert_eq!(tick(12, Some(65536)), None);
    }
}
