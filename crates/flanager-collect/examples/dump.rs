//! Dump samples from the local collector (Linux provider checks).
//!
//! `cargo run -p flanager-collect --example dump [-- --bench SECS [--detail]]`
//!
//! Without `--bench`: one summary and one detail sample (1 s apart) with
//! processes grouped by context. With `--bench`: samples at 1 Hz for SECS
//! seconds and prints the process CPU time used (budget check).

use std::time::{Duration, Instant};

use flanager_collect::{Collector, CollectorConfig, DockerEndpoint, SystemCollector};

fn process_cpu_secs() -> f64 {
    // utime + stime from /proc/self/stat, in clock ticks (100 Hz on Linux).
    #[cfg(target_os = "linux")]
    {
        if let Ok(s) = std::fs::read_to_string("/proc/self/stat")
            && let Some(rest) = s.rfind(')').map(|i| &s[i + 1..])
        {
            let f: Vec<&str> = rest.split_whitespace().collect();
            let ut: f64 = f.get(11).and_then(|v| v.parse().ok()).unwrap_or(0.0);
            let st: f64 = f.get(12).and_then(|v| v.parse().ok()).unwrap_or(0.0);
            return (ut + st) / 100.0;
        }
    }
    0.0
}

/// Replays only the baseline's sysinfo process refresh at 1 Hz, to separate
/// sysinfo's cost from the native provider's.
fn bench_sysinfo(secs: u64, tasks: bool) {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let mut kind = ProcessRefreshKind::nothing()
        .with_cpu()
        .with_memory()
        .with_disk_usage()
        .with_cmd(UpdateKind::OnlyIfNotSet)
        .with_exe(UpdateKind::OnlyIfNotSet)
        .with_user(UpdateKind::OnlyIfNotSet);
    if !tasks {
        kind = kind.without_tasks();
    }
    let mut sys = System::new();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    let cpu0 = process_cpu_secs();
    let start = Instant::now();
    let mut n = 0u64;
    while start.elapsed() < Duration::from_secs(secs) {
        sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
        n += 1;
        std::thread::sleep(Duration::from_secs(1));
    }
    let cpu = process_cpu_secs() - cpu0;
    let wall = start.elapsed().as_secs_f64();
    println!(
        "sysinfo process refresh only (tasks={tasks}), {} entries: {:.2}% of one core ({:.1} ms/refresh)",
        sys.processes().len(),
        100.0 * cpu / wall,
        1000.0 * cpu / n as f64
    );
}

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
    if let Some(secs) = args
        .iter()
        .position(|a| a == "--bench-sysinfo")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse::<u64>().ok())
    {
        bench_sysinfo(secs, true);
        bench_sysinfo(secs, false);
        return;
    }
    let bench = args
        .iter()
        .position(|a| a == "--bench")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse::<u64>().ok());
    let detail = args.iter().any(|a| a == "--detail");

    let t0 = Instant::now();
    let mut c = SystemCollector::new(CollectorConfig {
        host_id: "dump".into(),
        docker: DockerEndpoint::Default,
    });
    println!("init: {:?}", t0.elapsed());

    if let Some(secs) = bench {
        // Warm up caches (first detail primes process CPU and reads every
        // process's cgroup/io once).
        std::hint::black_box(c.sample_detail());
        std::thread::sleep(Duration::from_secs(1));
        let cpu0 = process_cpu_secs();
        let start = Instant::now();
        let mut next = start;
        let mut n = 0u64;
        let mut worst = Duration::ZERO;
        while start.elapsed() < Duration::from_secs(secs) {
            let t = Instant::now();
            if detail {
                std::hint::black_box(c.sample_detail());
            } else {
                std::hint::black_box(c.sample_summary());
            }
            worst = worst.max(t.elapsed());
            n += 1;
            next += Duration::from_secs(1);
            if let Some(d) = next.checked_duration_since(Instant::now()) {
                std::thread::sleep(d);
            }
        }
        let cpu = process_cpu_secs() - cpu0;
        let wall = start.elapsed().as_secs_f64();
        println!(
            "{n} {} samples over {wall:.1}s: cpu {cpu:.2}s = {:.2}% of one core \
             ({:.1} ms/sample, worst wall {worst:?})",
            if detail { "detail" } else { "summary" },
            100.0 * cpu / wall,
            1000.0 * cpu / n as f64,
        );
        return;
    }

    println!("{:#?}", c.static_info());
    println!("{:#?}", c.sample_summary());
    std::thread::sleep(Duration::from_secs(1));
    let _ = c.sample_detail();
    std::thread::sleep(Duration::from_secs(3));
    let t = Instant::now();
    let mut d = c.sample_detail();
    let took = t.elapsed();
    let procs = std::mem::take(&mut d.processes);
    println!("{d:#?}");
    println!("detail sample took {took:?}; {} processes", procs.len());
    let non_host: Vec<_> = procs
        .iter()
        .filter(|p| p.context != flanager_collect::ProcessContext::Host)
        .collect();
    println!("non-host processes: {}", non_host.len());
    for p in &non_host {
        println!(
            "  {:>7} {:<20} {:<32} thr={:?} io={:?}/{:?} cmd={}",
            p.pid,
            p.name,
            p.context.badge(),
            p.threads,
            p.disk_read_bps,
            p.disk_write_bps,
            p.cmdline.chars().take(60).collect::<String>()
        );
    }
    let gpu: Vec<_> = procs
        .iter()
        .filter(|p| p.gpu_pct.is_some() || p.gpu_vram_bytes.is_some())
        .collect();
    println!("processes with GPU data: {}", gpu.len());
    for p in gpu.iter().take(10) {
        println!(
            "  {:>7} {:<20} gpu={:?} vram={:?}",
            p.pid, p.name, p.gpu_pct, p.gpu_vram_bytes
        );
    }
    let io_none = procs.iter().filter(|p| p.disk_read_bps.is_none()).count();
    let thr_none = procs.iter().filter(|p| p.threads.is_none()).count();
    println!("io=None: {io_none}, threads=None: {thr_none}");
}
