//! Per-process refinement: container provenance from `/proc/<pid>/cgroup`,
//! visibility of `/proc/<pid>/io`, and thread counts.
//!
//! Cgroup membership and I/O readability are fixed for the life of a process
//! (except a container's init during its first instants), so both are read
//! once per `(pid, start_time)` and cached; steady-state cost per detail
//! sample is a hash lookup per process.

use std::collections::HashMap;

use flanager_proto::types::{ProcessContext, ProcessRow};

/// A process younger than this whose cgroup said "host" is re-checked, since
/// container runtimes move the init process into its cgroup right after fork.
const YOUNG_SECS: u64 = 10;

#[derive(Debug, Clone)]
struct Entry {
    container_id: Option<String>,
    io_readable: bool,
    recheck: bool,
    seen: u64,
}

#[derive(Default)]
pub(super) struct ProcCache {
    map: HashMap<(u32, u64), Entry>,
    round: u64,
}

impl ProcCache {
    /// Tag containers, hide unreadable disk I/O and fill missing thread
    /// counts. Returns notes for `HostDetail.notes`.
    pub fn refine(
        &mut self,
        rows: &mut [ProcessRow],
        names_by_short_id: &HashMap<String, String>,
    ) -> Vec<String> {
        self.round += 1;
        let round = self.round;
        let now = crate::now_unix_ms() / 1000;
        let mut io_hidden = 0usize;
        for row in rows.iter_mut() {
            let young = now.saturating_sub(row.start_time_unix) < YOUNG_SECS;
            let e = self
                .map
                .entry((row.pid, row.start_time_unix))
                .or_insert_with(|| Entry {
                    container_id: read_container_id(row.pid),
                    io_readable: std::fs::read(format!("/proc/{}/io", row.pid)).is_ok(),
                    recheck: young,
                    seen: round,
                });
            if e.seen != round && e.recheck {
                e.container_id = read_container_id(row.pid);
                e.recheck = young && e.container_id.is_none();
            }
            e.seen = round;

            if let Some(id) = &e.container_id {
                let short = &id[..id.len().min(12)];
                row.context = ProcessContext::Docker {
                    container_id: short.to_string(),
                    container_name: names_by_short_id.get(short).cloned(),
                };
            }
            if !e.io_readable {
                row.disk_read_bps = None;
                row.disk_write_bps = None;
                io_hidden += 1;
            }
            // Authoritative: sysinfo's task set leaves out the leader thread.
            if let Some(n) = read_num_threads(row.pid) {
                row.threads = Some(n);
            }
        }
        self.map.retain(|_, e| e.seen == round);

        let mut notes = Vec::new();
        if io_hidden > 0 {
            notes.push(format!(
                "Per-process disk I/O is hidden for {io_hidden} processes owned by other \
                 users; set full_process_visibility = true in agent.toml and reinstall the \
                 service (or run the agent as root) to see it."
            ));
        }
        notes
    }
}

fn read_container_id(pid: u32) -> Option<String> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    parse_cgroup(&text)
}

/// Process counter for summaries that lists `/proc` without per-process
/// reads in steady state: whether a PID is a kernel thread is read once (from
/// `/proc/<pid>/stat` flags) and cached, so the count matches the detail
/// process list, which leaves kernel threads out.
#[derive(Default)]
pub(super) struct PidCounter {
    kthread: HashMap<u32, (bool, u64)>,
    round: u64,
}

impl PidCounter {
    pub fn count(&mut self) -> Option<u32> {
        self.round += 1;
        let round = self.round;
        let mut n = 0u32;
        for e in std::fs::read_dir("/proc").ok()?.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            let is_kthread = match self.kthread.get(&pid) {
                Some(&(k, _)) => k,
                None => match std::fs::read_to_string(format!("/proc/{pid}/stat"))
                    .ok()
                    .and_then(|s| parse_stat_kthread(&s))
                {
                    Some(k) => k,
                    None => continue, // exited meanwhile
                },
            };
            self.kthread.insert(pid, (is_kthread, round));
            if !is_kthread {
                n += 1;
            }
        }
        self.kthread.retain(|_, (_, r)| *r == round);
        Some(n)
    }
}

/// `PF_KTHREAD` in the flags field (field 9) of `/proc/<pid>/stat`.
fn parse_stat_kthread(stat: &str) -> Option<bool> {
    const PF_KTHREAD: u64 = 0x0020_0000;
    let rest = &stat[stat.rfind(')')? + 1..];
    let flags: u64 = rest.split_whitespace().nth(6)?.parse().ok()?;
    Some(flags & PF_KTHREAD != 0)
}

/// `num_threads` (field 20) of `/proc/<pid>/stat`.
fn read_num_threads(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_stat_threads(&stat)
}

fn parse_stat_threads(stat: &str) -> Option<u32> {
    // comm (field 2) may contain spaces and parentheses; fields after the
    // last ')' start at field 3.
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(17)?.parse().ok()
}

fn is_container_id(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Container ID from `/proc/<pid>/cgroup` contents (cgroup v1 or v2).
///
/// Recognized path segments:
/// - systemd driver: `docker-<id>.scope`, `cri-containerd-<id>.scope`,
///   `crio-<id>.scope`, `libpod-<id>.scope` (Podman);
/// - cgroupfs driver: a bare 64-hex segment such as `/docker/<id>` or
///   `/kubepods/burstable/pod<uid>/<id>`.
///
/// For nested containers the outermost ID wins: it is the one the host's
/// container daemon knows.
pub(super) fn parse_cgroup(text: &str) -> Option<String> {
    // Prefer the unified (v2) line; otherwise any v1 controller line.
    let mut lines: Vec<&str> = text.lines().collect();
    lines.sort_by_key(|l| !l.starts_with("0::"));
    for line in lines {
        let Some(path) = line.splitn(3, ':').nth(2) else {
            continue;
        };
        for seg in path.split('/') {
            let base = seg.strip_suffix(".scope").unwrap_or(seg);
            let id = ["docker-", "cri-containerd-", "crio-", "libpod-"]
                .iter()
                .find_map(|p| base.strip_prefix(p))
                .unwrap_or(base);
            if is_container_id(id) {
                return Some(id.to_ascii_lowercase());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "4f1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f8";

    #[test]
    fn cgroup_v2_systemd_docker() {
        let t = format!("0::/system.slice/docker-{ID}.scope\n");
        assert_eq!(parse_cgroup(&t).as_deref(), Some(ID));
    }

    #[test]
    fn cgroup_v2_cgroupfs_docker_and_rootless() {
        assert_eq!(
            parse_cgroup(&format!("0::/docker/{ID}")).as_deref(),
            Some(ID)
        );
        let rootless = format!(
            "0::/user.slice/user-1000.slice/user@1000.service/user.slice/docker-{ID}.scope\n"
        );
        assert_eq!(parse_cgroup(&rootless).as_deref(), Some(ID));
    }

    #[test]
    fn cgroup_v2_containerd_crio_podman() {
        let cri = format!(
            "0::/kubepods.slice/kubepods-burstable.slice/kubepods-burstable-pod1234.slice/cri-containerd-{ID}.scope"
        );
        assert_eq!(parse_cgroup(&cri).as_deref(), Some(ID));
        let crio = format!("0::/kubepods.slice/kubepods-pod1.slice/crio-{ID}.scope");
        assert_eq!(parse_cgroup(&crio).as_deref(), Some(ID));
        let podman = format!(
            "0::/user.slice/user-1000.slice/user@1000.service/user.slice/libpod-{ID}.scope/container"
        );
        assert_eq!(parse_cgroup(&podman).as_deref(), Some(ID));
        let podman_root = format!("0::/machine.slice/libpod-{ID}.scope");
        assert_eq!(parse_cgroup(&podman_root).as_deref(), Some(ID));
    }

    #[test]
    fn cgroup_v1() {
        let t =
            format!("12:pids:/docker/{ID}\n11:memory:/docker/{ID}\n1:name=systemd:/docker/{ID}\n");
        assert_eq!(parse_cgroup(&t).as_deref(), Some(ID));
        let k8s = format!("3:cpu,cpuacct:/kubepods/burstable/pod0c1d/{ID}\n");
        assert_eq!(parse_cgroup(&k8s).as_deref(), Some(ID));
    }

    #[test]
    fn nested_takes_outermost_and_uppercase_normalized() {
        let inner = "a".repeat(64);
        let t = format!("0::/docker/{}/docker/{inner}", ID.to_uppercase());
        assert_eq!(parse_cgroup(&t).as_deref(), Some(ID));
    }

    #[test]
    fn host_processes() {
        for t in [
            "0::/user.slice/user-1000.slice/session-641.scope\n",
            "0::/system.slice/docker.service\n",
            "0::/system.slice/containerd.service\n",
            "0::/\n",
            "0::/init.scope\n",
            "12:pids:/user.slice\n",
            "",
            "garbage",
        ] {
            assert_eq!(parse_cgroup(t), None, "{t:?}");
        }
        // 63 hex chars is not an ID.
        assert_eq!(parse_cgroup(&format!("0::/docker/{}", &ID[..63])), None);
    }

    #[test]
    fn stat_threads() {
        let stat = "1234 (my (weird) proc) S 1 1234 1234 0 -1 4194560 100 0 0 0 5 3 0 0 20 0 7 0 \
                    12345 1000000 100 18446744073709551615";
        assert_eq!(parse_stat_threads(stat), Some(7));
        assert_eq!(parse_stat_threads("garbage"), None);
        assert_eq!(parse_stat_kthread(stat), Some(false));
        let kworker =
            "8 (kworker/0:0H-events_highpri) I 2 0 0 0 -1 69238880 0 0 0 0 0 0 0 0 0 -20 1 0";
        assert_eq!(parse_stat_kthread(kworker), Some(true));
        assert!(read_num_threads(std::process::id()).unwrap() >= 1);
    }
}
