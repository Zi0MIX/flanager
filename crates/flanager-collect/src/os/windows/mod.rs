//! Windows native provider.
//!
//! Layers on the `sysinfo` baseline:
//! - disks: PDH `PhysicalDisk(*)` throughput, IOPS and busy time;
//! - network: `GetIfTable2` interface list, link state and NIC totals;
//! - memory: commit charge and system cache from `GetPerformanceInfo`;
//! - processes: the whole table from one `NtQuerySystemInformation` call per
//!   sample (replacing sysinfo's per-process refresh), owners resolved per
//!   SID, and WSL/VM execution context for `vmmemWSL`/`vmmem`/`vmwp`;
//! - Docker containers from the shared [`crate::docker::DockerMonitor`];
//! - GPUs: NVML for NVIDIA devices, WDDM PDH counters for every adapter
//!   (AMD/Intel device load, per-process GPU% and VRAM for all vendors), with
//!   load no native host process owns reported as unattributed;
//! - OS version from the registry (`Windows 11 Pro 24H2 (build 26100.4061)`).
//!
//! CPU telemetry is optional via PawnIO.

mod disk;
mod gpu;
mod net;
mod pdh;
pub(crate) mod procs;
#[cfg(target_arch = "x86_64")]
pub(crate) mod ryzen;
mod sys;

use std::collections::HashSet;

use flanager_proto::types::*;

use crate::CollectorConfig;
use crate::docker::DockerMonitor;
use crate::gpu::nvml::Nvml;
use crate::gpu::{host_gpu_memory, unattributed_util, unattributed_vram};
use disk::DiskPdh;
use gpu::{Adapter, PdhGpu, PdhGpuSample, VENDOR_NVIDIA};
use net::NetState;
use sys::SidNames;

pub(crate) use procs::terminate as terminate_process;

/// Unattributed GPU load at or above this (percent) gets a note when a WSL or
/// VM worker is running.
const NOTE_VIRT_THRESHOLD: f32 = 1.0;
/// Without a WSL/VM worker, only larger gaps are reported; small ones come
/// from the device and per-process counters sampling different windows.
const NOTE_OTHER_THRESHOLD: f32 = 10.0;

pub(crate) struct OsProvider {
    docker: Option<DockerMonitor>,
    disk: Option<DiskPdh>,
    #[cfg(target_arch = "x86_64")]
    ryzen: Option<ryzen::Monitor>,
    net: NetState,
    net_ok: bool,
    nvml: Option<Nvml>,
    adapters: Vec<Adapter>,
    /// NVML device index -> DXGI adapter LUID.
    nvml_luids: Vec<Option<u64>>,
    gpu_pdh: Option<PdhGpu>,
    sids: SidNames,
    procs: procs::ProcTable,
}

impl OsProvider {
    pub fn new(cfg: &CollectorConfig) -> Self {
        let nvml = Nvml::try_load();
        let adapters = gpu::enum_adapters();
        let nvml_luids = match &nvml {
            Some(n) => match_nvml_adapters(&n.device_names(), &adapters),
            None => Vec::new(),
        };
        let gpu_pdh = if adapters.is_empty() {
            None
        } else {
            PdhGpu::new(
                adapters
                    .iter()
                    .filter(|a| a.is_integrated())
                    .map(|a| a.luid)
                    .collect(),
            )
        };
        let mut net = NetState::default();
        let net_ok = net.refresh();
        Self {
            docker: DockerMonitor::start(&cfg.docker),
            disk: DiskPdh::new(),
            #[cfg(target_arch = "x86_64")]
            ryzen: ryzen::Monitor::start(),
            net,
            net_ok,
            nvml,
            adapters,
            nvml_luids,
            gpu_pdh,
            sids: SidNames::default(),
            procs: procs::ProcTable::default(),
        }
    }

    /// Adapters not covered by NVML: their device data comes from PDH. With
    /// NVML loaded, every NVIDIA adapter is assumed to be an NVML device.
    fn pdh_only_adapters(&self) -> impl Iterator<Item = &Adapter> {
        let nvml = self.nvml.is_some();
        self.adapters
            .iter()
            .filter(move |a| !(nvml && a.vendor_id == VENDOR_NVIDIA))
    }

    pub fn refine_static(&mut self, info: &mut HostStaticInfo) {
        if let Some(v) = sys::os_version() {
            info.os_version = v.display;
            if let Some(k) = v.kernel {
                info.kernel_version = k;
            }
        }
        let mut names = self
            .nvml
            .as_ref()
            .map(|n| n.device_names())
            .unwrap_or_default();
        names.extend(self.pdh_only_adapters().map(|a| a.name.clone()));
        if !names.is_empty() {
            info.gpu_names = names;
        }
    }

    /// The `GetIfTable2` reader replaces sysinfo's network refresh, which
    /// costs ~10 ms per sample and drops adapters that share an interface
    /// GUID with a filter-driver row (Ethernet and Tailscale on some hosts).
    pub fn native_network(&self) -> bool {
        self.net_ok
    }

    /// The native table replaces sysinfo's process refresh, which opens
    /// every process on every sample.
    pub fn native_processes(&mut self) -> Option<Vec<ProcessRow>> {
        self.procs.sample(&mut self.sids)
    }

    pub fn summary(&mut self, s: &mut HostSummary, _elapsed: Option<f64>, procs_fresh: bool) {
        #[cfg(target_arch = "x86_64")]
        if let Some(monitor) = &mut self.ryzen {
            monitor.summary(s);
        }
        if let Some(disk) = self.disk.as_mut() {
            disk.refresh();
            if let Some((r, w)) = disk.total {
                s.disk_read_bps = r;
                s.disk_write_bps = w;
            }
        }

        self.net_ok = self.net.refresh();
        if self.net_ok {
            let (rx, tx) = self.net.totals();
            s.net_rx_bps = rx;
            s.net_tx_bps = tx;
        }

        if !procs_fresh && let Some(pi) = sys::perf_info() {
            s.process_count = pi.process_count;
        }

        // NVML queries wake a laptop's powered-down discrete GPU, and every
        // second they would keep it awake. In the background tier NVML is
        // only asked about GPUs that drive a display (those never power
        // down); the others are read from the GPU Engine and GPU Adapter
        // Memory counters, which the graphics kernel keeps without touching
        // the device.
        let mut gpu_max: Option<f32> = None;
        let mut add = |u: f32| gpu_max = Some(gpu_max.map_or(u, |m| m.max(u)));
        let mut vram: Vec<(Option<u64>, Option<u64>)> = Vec::new();
        let mut shared: Vec<(Option<u64>, Option<u64>)> = Vec::new();
        let mut pdh_luids: Vec<u64> = self.pdh_only_adapters().map(|a| a.luid).collect();
        if let Some(n) = self.nvml.as_ref() {
            for (idx, luid) in self.nvml_luids.iter().enumerate() {
                if n.drives_display(idx) {
                    if let Some(u) = n.util_of(idx) {
                        add(u);
                    }
                    let mem = n.memory_of(idx);
                    vram.push((mem.map(|m| m.0), mem.map(|m| m.1)));
                } else if let Some(l) = luid {
                    pdh_luids.push(*l);
                }
            }
        }
        if !pdh_luids.is_empty()
            && let Some(g) = self.gpu_pdh.as_mut()
        {
            let sample = g.sample();
            for luid in pdh_luids {
                if let Some(u) = sample.device_util.get(&luid) {
                    add(*u);
                }
                if let Some(a) = self.adapters.iter().find(|a| a.luid == luid) {
                    if a.is_integrated() {
                        &mut shared
                    } else {
                        &mut vram
                    }
                    .push(a.vram(Some(sample)));
                }
            }
        }
        s.gpu_max_pct = gpu_max;
        (s.gpu_vram_used_bytes, s.gpu_vram_total_bytes) = host_gpu_memory(vram, shared);

        if let Some(d) = &self.docker {
            s.container_running = d.running_count();
        }
    }

    pub fn detail(&mut self, d: &mut HostDetail, _elapsed: Option<f64>) {
        // Execution context before anything that depends on "native host".
        for p in d.processes.iter_mut() {
            if p.context == ProcessContext::Host
                && let Some(ctx) = sys::context_for(&p.name)
            {
                p.context = ctx;
            }
        }
        let unknown_owner = d.processes.iter().filter(|p| p.user.is_none()).count();

        if let Some(pi) = sys::perf_info() {
            d.memory.committed_bytes = Some(pi.committed_bytes);
            d.memory.commit_limit_bytes = Some(pi.commit_limit_bytes);
            d.memory.cached_bytes = Some(pi.cache_bytes);
        }

        if let Some(disk) = &self.disk {
            d.disks = disk.disks.clone();
        }
        if self.net_ok {
            d.networks = self.net.list();
        }

        self.gpu_detail(d);
        #[cfg(target_arch = "x86_64")]
        if let Some(monitor) = &self.ryzen {
            monitor.fill(d);
        }

        // Docker Desktop runs containers inside its WSL VM, so their processes
        // are not host processes and get no provenance mapping here.
        if let Some(docker) = &self.docker {
            docker.mark_detail_active();
            d.containers = docker.containers();
        }

        if unknown_owner > 0 {
            d.notes.push(format!(
                "Owner unknown for {unknown_owner} processes the agent cannot open (protected processes, and system services unless the agent runs elevated or as a service)"
            ));
        }
    }

    fn gpu_detail(&mut self, d: &mut HostDetail) {
        let host_pids: HashSet<u32> = d
            .processes
            .iter()
            .filter(|p| p.context == ProcessContext::Host)
            .map(|p| p.pid)
            .collect();
        let nv = self
            .nvml
            .as_mut()
            .map(|n| n.sample_verified(&|pid| host_pids.contains(&pid)));
        let nv_proc_util = self
            .nvml
            .as_ref()
            .map(|n| n.proc_util_supported())
            .unwrap_or_default();
        let pdh: Option<PdhGpuSample> = self.gpu_pdh.as_mut().map(|g| g.sample().clone());

        // PDH sums over native host processes on one adapter.
        let host_util_on = |pdh: &PdhGpuSample, luid: u64| -> Vec<f32> {
            pdh.proc_util
                .iter()
                .filter(|(pid, _)| host_pids.contains(pid))
                .filter_map(|(_, list)| list.iter().find(|(l, _)| *l == luid).map(|(_, u)| *u))
                .collect()
        };
        let host_vram_on = |pdh: &PdhGpuSample, luid: u64| -> Option<Vec<Option<u64>>> {
            pdh.has_proc_vram.then(|| {
                pdh.proc_vram
                    .iter()
                    .filter(|(pid, _)| host_pids.contains(pid))
                    .filter_map(|(_, list)| {
                        list.iter().find(|(l, _)| *l == luid).map(|(_, b)| Some(*b))
                    })
                    .collect()
            })
        };

        let mut gpus: Vec<GpuStats> = Vec::new();
        // Parallel to `gpus`: whether the device is an integrated GPU.
        let mut integrated: Vec<bool> = Vec::new();
        // LUIDs whose per-process utilization comes from NVML.
        let mut nvml_util_luids: HashSet<u64> = HashSet::new();
        let mut nvml_luids: HashSet<u64> = HashSet::new();
        if let Some(nv) = &nv {
            for (i, mut dev) in nv.devices.clone().into_iter().enumerate() {
                let luid = self.nvml_luids.get(i).copied().flatten();
                if let Some(l) = luid {
                    nvml_luids.insert(l);
                    if nv_proc_util.get(i).copied().unwrap_or(false) {
                        nvml_util_luids.insert(l);
                    }
                }
                if let (Some(pdh), Some(l)) = (&pdh, luid) {
                    if dev.unattributed_util_pct.is_none() {
                        dev.unattributed_util_pct = unattributed_util(
                            pdh.device_util.get(&l).copied(),
                            Some(host_util_on(pdh, l)),
                        );
                    }
                    // WDDM hides per-process VRAM from NVML; the OS-side
                    // adapter and process counters are consistent with each
                    // other, so both sides come from PDH.
                    if dev.unattributed_vram_bytes.is_none() {
                        dev.unattributed_vram_bytes = unattributed_vram(
                            pdh.adapter_vram.get(&l).copied(),
                            host_vram_on(pdh, l),
                        );
                    }
                }
                gpus.push(dev);
                integrated.push(false);
            }
        }
        if let Some(pdh) = &pdh {
            for a in self.pdh_only_adapters() {
                let util = pdh.device_util.get(&a.luid).copied();
                let (used, total) = a.vram(Some(pdh));
                gpus.push(GpuStats {
                    name: a.name.clone(),
                    util_pct: util,
                    vram_used_bytes: used,
                    vram_total_bytes: total,
                    temp_c: None,
                    power_watts: None,
                    unattributed_util_pct: unattributed_util(util, Some(host_util_on(pdh, a.luid))),
                    unattributed_vram_bytes: unattributed_vram(used, host_vram_on(pdh, a.luid)),
                });
                integrated.push(a.is_integrated());
            }
        }

        for p in d.processes.iter_mut() {
            let nvp = nv.as_ref().and_then(|n| n.processes.get(&p.pid));
            let mut util = nvp.and_then(|x| x.util_pct);
            let mut vram = nvp.and_then(|x| x.vram_bytes);
            let nvml_has_vram = vram.is_some();
            if let Some(pdh) = &pdh {
                if let Some(list) = pdh.proc_util.get(&p.pid) {
                    for (luid, u) in list {
                        util = Some(if nvml_util_luids.contains(luid) {
                            // NVML is authoritative here; absent from its
                            // samples means idle on that device.
                            util.unwrap_or(0.0)
                        } else {
                            util.map_or(*u, |x| x.max(*u))
                        });
                    }
                }
                if let Some(list) = pdh.proc_vram.get(&p.pid) {
                    for (luid, b) in list {
                        if nvml_has_vram && nvml_luids.contains(luid) {
                            continue;
                        }
                        vram = Some(vram.unwrap_or(0) + b);
                    }
                }
            }
            p.gpu_pct = util;
            p.gpu_vram_bytes = vram;
        }

        d.summary.gpu_max_pct = gpus.iter().filter_map(|g| g.util_pct).reduce(f32::max);
        // While the host is watched every NVIDIA device is read through
        // NVML, so the totals match the per-device figures shown with them.
        (
            d.summary.gpu_vram_used_bytes,
            d.summary.gpu_vram_total_bytes,
        ) = {
            let mem = |want: bool| {
                gpus.iter()
                    .zip(&integrated)
                    .filter(move |(_, i)| **i == want)
                    .map(|(g, _)| (g.vram_used_bytes, g.vram_total_bytes))
            };
            host_gpu_memory(mem(false), mem(true))
        };
        d.notes.extend(gpu_notes(&gpus, &d.processes));
        d.gpus = gpus;
    }
}

/// Map NVML devices to DXGI LUIDs: first by identical name, then remaining
/// NVIDIA adapters in enumeration order. NVML exposes no LUID, so on hosts
/// with several identical NVIDIA cards the pairing may be swapped; that only
/// affects which card the PDH VRAM fallback reads.
fn match_nvml_adapters(nvml_names: &[String], adapters: &[Adapter]) -> Vec<Option<u64>> {
    let nvidia: Vec<&Adapter> = adapters
        .iter()
        .filter(|a| a.vendor_id == VENDOR_NVIDIA)
        .collect();
    let mut used = vec![false; nvidia.len()];
    let mut out: Vec<Option<u64>> = nvml_names
        .iter()
        .map(|name| {
            let i = nvidia
                .iter()
                .enumerate()
                .position(|(i, a)| !used[i] && a.name.eq_ignore_ascii_case(name))?;
            used[i] = true;
            Some(nvidia[i].luid)
        })
        .collect();
    for slot in out.iter_mut().filter(|s| s.is_none()) {
        if let Some(i) = used.iter().position(|u| !u) {
            used[i] = true;
            *slot = Some(nvidia[i].luid);
        }
    }
    out
}

/// Notes about GPU load no native host process owns.
fn gpu_notes(gpus: &[GpuStats], procs: &[ProcessRow]) -> Vec<String> {
    let wsl = procs.iter().any(|p| p.context.kind() == ContextKind::Wsl);
    let vm = procs.iter().any(|p| p.context.kind() == ContextKind::Vm);
    let mut notes = Vec::new();
    for g in gpus {
        let Some(u) = g.unattributed_util_pct else {
            continue;
        };
        let cause = if wsl {
            Some("likely WSL2 workload (vmmemWSL running)")
        } else if vm {
            Some("likely VM workload (vmmem/vmwp running)")
        } else {
            None
        };
        match cause {
            Some(c) if u >= NOTE_VIRT_THRESHOLD => notes.push(format!(
                "{}: {u:.0}% GPU load not owned by a host process: {c}",
                g.name
            )),
            None if u >= NOTE_OTHER_THRESHOLD => notes.push(format!(
                "{}: {u:.0}% GPU load not owned by any visible host process (unattributed)",
                g.name
            )),
            _ => {}
        }
    }
    notes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter(luid: u64, name: &str, vendor_id: u32) -> Adapter {
        Adapter {
            luid,
            name: name.into(),
            vendor_id,
            dedicated_bytes: 0,
            shared_bytes: 0,
            integrated: None,
        }
    }

    #[test]
    fn nvml_adapter_matching() {
        let adapters = [
            adapter(1, "AMD Radeon(TM) Graphics", 0x1002),
            adapter(2, "NVIDIA GeForce RTX 3060 Ti", VENDOR_NVIDIA),
            adapter(3, "NVIDIA RTX A2000", VENDOR_NVIDIA),
        ];
        let names = [
            "NVIDIA RTX A2000".to_string(),
            "NVIDIA GeForce RTX 3060 Ti".to_string(),
        ];
        assert_eq!(
            match_nvml_adapters(&names, &adapters),
            vec![Some(3), Some(2)]
        );
        // Name mismatch falls back to enumeration order; extra NVML devices get None.
        let names = [
            "Mystery".to_string(),
            "Other".to_string(),
            "Third".to_string(),
        ];
        assert_eq!(
            match_nvml_adapters(&names, &adapters),
            vec![Some(2), Some(3), None]
        );
    }

    fn proc_row(pid: u32, name: &str, context: ProcessContext) -> ProcessRow {
        ProcessRow {
            pid,
            ppid: None,
            start_time_unix: 0,
            name: name.into(),
            context,
            user: None,
            state: ProcState::Running,
            cpu_pct: 0.0,
            gpu_pct: None,
            gpu_vram_bytes: None,
            mem_rss_bytes: 0,
            disk_read_bps: None,
            disk_write_bps: None,
            threads: None,
            cmdline: String::new(),
        }
    }

    #[test]
    fn notes_name_wsl_when_present() {
        let gpu = GpuStats {
            name: "GPU".into(),
            unattributed_util_pct: Some(93.0),
            ..Default::default()
        };
        let procs = [
            proc_row(1, "explorer.exe", ProcessContext::Host),
            proc_row(2, "vmmemWSL", ProcessContext::Wsl { distro: None }),
        ];
        let notes = gpu_notes(std::slice::from_ref(&gpu), &procs);
        assert_eq!(notes.len(), 1);
        assert!(
            notes[0].contains("93%") && notes[0].contains("WSL2"),
            "{notes:?}"
        );

        // Without a WSL/VM worker, small gaps are sampling noise.
        let quiet = GpuStats {
            unattributed_util_pct: Some(4.0),
            ..gpu.clone()
        };
        assert!(gpu_notes(&[quiet], &procs[..1]).is_empty());
        assert_eq!(gpu_notes(&[gpu], &procs[..1]).len(), 1);
    }

    #[test]
    fn live_provider() {
        let cfg = CollectorConfig {
            host_id: "t".into(),
            docker: crate::DockerEndpoint::Disabled,
        };
        let mut p = OsProvider::new(&cfg);
        let mut info = HostStaticInfo {
            host_id: "t".into(),
            hostname: "t".into(),
            os_kind: OsKind::Windows,
            os_version: String::new(),
            kernel_version: String::new(),
            cpu_model: String::new(),
            physical_cores: 0,
            logical_cores: 0,
            total_mem_bytes: 0,
            total_swap_bytes: 0,
            gpu_names: Vec::new(),
            agent_version: String::new(),
            update: None,
        };
        p.refine_static(&mut info);
        assert!(info.os_version.starts_with("Windows"));
        let mut s = HostSummary::default();
        p.summary(&mut s, None, false);
        assert!(s.process_count > 0);
    }
}
