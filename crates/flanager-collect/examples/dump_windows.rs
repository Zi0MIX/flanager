//! Dump one summary and one detail sample from the local collector.
//!
//! `cargo run -p flanager-collect --example dump_windows [-- --bench SECS [--detail] [--hz N]]`
//! With `--bench`, samples at N Hz (default 1) for SECS seconds and prints
//! the CPU time the process used (budget check). Add `--baseline` to
//! run only the sysinfo calls the baseline makes on Windows, to split the
//! cost.

use std::time::{Duration, Instant};

use flanager_collect::{Collector, CollectorConfig, DockerEndpoint, SystemCollector};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args
        .get(1)
        .and_then(|a| flanager_collect::serve_helper(a))
        .is_some()
    {
        return;
    }
    flanager_collect::enable_helpers();
    let bench = args
        .iter()
        .position(|a| a == "--bench")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse::<u64>().ok());
    let detail = args.iter().any(|a| a == "--detail");
    let hz = args
        .iter()
        .position(|a| a == "--hz")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|h| *h > 0.0)
        .unwrap_or(1.0);
    let period = Duration::from_secs_f64(1.0 / hz);
    if let Some(secs) = bench.filter(|_| args.iter().any(|a| a == "--baseline")) {
        bench_baseline(secs, detail, period);
        return;
    }

    let t0 = Instant::now();
    let mut c = SystemCollector::new(CollectorConfig {
        host_id: "dump".into(),
        docker: DockerEndpoint::Default,
    });
    let init = t0.elapsed();

    if let Some(secs) = bench {
        let cpu0 = process_cpu();
        let start = Instant::now();
        let mut next = start;
        let mut n = 0u64;
        while start.elapsed() < Duration::from_secs(secs) {
            if detail {
                std::hint::black_box(c.sample_detail());
            } else {
                std::hint::black_box(c.sample_summary());
            }
            n += 1;
            next += period;
            if let Some(d) = next.checked_duration_since(Instant::now()) {
                std::thread::sleep(d);
            }
        }
        let cpu = process_cpu() - cpu0;
        let wall = start.elapsed().as_secs_f64();
        println!(
            "{} samples ({} at {hz} Hz) over {wall:.1}s: cpu {cpu:.3}s = {:.3}% of one core",
            n,
            if detail { "detail" } else { "summary" },
            100.0 * cpu / wall
        );
        return;
    }

    println!("init: {init:?}");
    println!("{:#?}", c.static_info());
    println!("first summary: {:?}", c.sample_summary());
    std::thread::sleep(Duration::from_millis(1000));
    // By the second one NVML's worker has started.
    c.sample_detail();
    std::thread::sleep(Duration::from_millis(1000));
    let t = Instant::now();
    let mut d = c.sample_detail();
    let took = t.elapsed();
    d.processes.sort_by(|a, b| {
        b.gpu_pct
            .unwrap_or(0.0)
            .total_cmp(&a.gpu_pct.unwrap_or(0.0))
    });
    let procs = std::mem::take(&mut d.processes);
    println!("summary: {:?}", d.summary);
    println!("memory: {:?}", d.memory);
    for g in &d.gpus {
        println!("gpu: {g:?}");
    }
    for x in &d.disks {
        println!("disk: {x:?}");
    }
    for x in &d.mounts {
        println!("mount: {x:?}");
    }
    for x in &d.networks {
        println!("net: {x:?}");
    }
    for x in &d.sensors {
        println!("sensor: {x:?}");
    }
    for x in &d.containers {
        println!("container: {x:?}");
    }
    for x in &d.notes {
        println!("note: {x}");
    }
    println!(
        "detail sample took {took:?}; {} processes; top by GPU:",
        procs.len()
    );
    for p in procs.iter().take(10) {
        println!(
            "  {:>6} {:<28} {:<10} user={:<28} gpu={:?} vram={:?} thr={:?}",
            p.pid,
            p.name,
            p.context.badge(),
            p.user.as_deref().unwrap_or("-"),
            p.gpu_pct,
            p.gpu_vram_bytes,
            p.threads
        );
    }
    let with_gpu = procs.iter().filter(|p| p.gpu_pct.is_some()).count();
    let with_vram = procs.iter().filter(|p| p.gpu_vram_bytes.is_some()).count();
    println!("processes with gpu%: {with_gpu}, with vram: {with_vram}");
    for p in procs.iter().filter(|p| p.user.is_none()) {
        println!("  no user: {} {}", p.pid, p.name);
    }
    let no_user = procs.iter().filter(|p| p.user.is_none()).count();
    let no_thr = procs.iter().filter(|p| p.threads.is_none()).count();
    println!("processes without user: {no_user}, without threads: {no_thr}");
    for p in procs
        .iter()
        .filter(|p| p.context.kind() != flanager_collect::ContextKind::Host)
    {
        println!("  non-host: {} {} {}", p.pid, p.name, p.context.badge());
    }
}

/// The sysinfo calls the baseline makes per sample on Windows (processes and
/// network come from the native provider), without the OS provider, to split
/// the measured cost between baseline and native provider.
fn bench_baseline(secs: u64, detail: bool, period: Duration) {
    use sysinfo::{CpuRefreshKind, MemoryRefreshKind};
    let mut sys = sysinfo::System::new();
    let mut disks = sysinfo::Disks::new_with_refreshed_list();
    let cpu0 = process_cpu();
    let start = Instant::now();
    let mut next = start;
    let mut n = 0;
    while start.elapsed() < Duration::from_secs(secs) {
        sys.refresh_cpu_specifics(CpuRefreshKind::nothing().with_cpu_usage());
        sys.refresh_memory_specifics(MemoryRefreshKind::everything());
        if detail {
            sys.refresh_cpu_specifics(CpuRefreshKind::nothing().with_frequency());
            disks.refresh(true);
        }
        n += 1;
        next += period;
        if let Some(d) = next.checked_duration_since(Instant::now()) {
            std::thread::sleep(d);
        }
    }
    let cpu = process_cpu() - cpu0;
    let wall = start.elapsed().as_secs_f64();
    println!(
        "baseline only: {n} samples ({}) over {wall:.1}s: cpu {cpu:.3}s = {:.3}% of one core",
        if detail { "detail" } else { "summary" },
        100.0 * cpu / wall
    );
}

/// Process CPU time in seconds. On Windows `GetProcessTimes` is sampled at
/// the 15.6 ms clock tick, far too coarse for millisecond-scale samples, so
/// the exact cycle count is converted at the CPU's nominal frequency.
#[cfg(windows)]
fn process_cpu() -> f64 {
    use windows::Win32::System::Threading::GetCurrentProcess;
    use windows::Win32::System::WindowsProgramming::QueryProcessCycleTime;
    static HZ: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    let hz = *HZ.get_or_init(|| {
        let mut sys = sysinfo::System::new();
        sys.refresh_cpu_specifics(sysinfo::CpuRefreshKind::nothing().with_frequency());
        let mhz = sys
            .cpus()
            .iter()
            .map(|c| c.frequency())
            .max()
            .unwrap_or(3000);
        eprintln!("(cycle accounting at {mhz} MHz)");
        mhz as f64 * 1e6
    });
    let mut cycles = 0u64;
    // SAFETY: pseudo-handle of the current process and an out value.
    let _ = unsafe { QueryProcessCycleTime(GetCurrentProcess(), &mut cycles) };
    cycles as f64 / hz
}

#[cfg(not(windows))]
fn process_cpu() -> f64 {
    let mut sys = sysinfo::System::new();
    let pid = sysinfo::Pid::from_u32(std::process::id());
    sys.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::Some(&[pid]),
        false,
        sysinfo::ProcessRefreshKind::nothing().with_cpu(),
    );
    sys.process(pid)
        .map(|p| p.accumulated_cpu_time() as f64 / 1000.0)
        .unwrap_or(0.0)
}
