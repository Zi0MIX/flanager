pub use flanager_collect::winsec::*;
use std::ffi::c_void;
use windows::core::PCWSTR;

/// Put the service in a job that keeps it from crowding out the machine: a
/// commit limit (a leak ends in a restart of the agent instead of starving the
/// machine), the GPU and Ryzen readers and at most half a logical CPU. Best
/// effort; each limit that fails is reported and the rest still apply.
///
/// The job also fixes the priority at normal, so that the agent takes turns
/// with other programs and never goes ahead of them. Unlike `Nice=` on Linux, a
/// lower one is no smaller share: while programs of normal priority keep every
/// CPU busy, Windows lets a thread below them wait for about 5 s each time it
/// wants to run, and viewers lose the agent just when the machine is worth
/// watching.
pub fn limit_own_resources(memory: usize) -> Vec<String> {
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_CPU_RATE_CONTROL_ENABLE,
        JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
        JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_JOB_MEMORY,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PRIORITY_CLASS,
        JOBOBJECT_CPU_RATE_CONTROL_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectCpuRateControlInformation, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, NORMAL_PRIORITY_CLASS};
    let mut errors = Vec::new();
    // SAFETY: anonymous job; the handle is kept open for the process lifetime
    // (closing it would not lift the limits, but keeping it is clearer). The
    // info structs outlive the calls that read them.
    unsafe {
        let job = match CreateJobObjectW(None, PCWSTR::null()) {
            Ok(j) => j,
            Err(e) => return vec![format!("job object: {}", e.message())],
        };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        // The workers share both budgets and must not outlive the service.
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_JOB_MEMORY
            | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            | JOB_OBJECT_LIMIT_PRIORITY_CLASS
            | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
            // The updater stops this service, so it must be able to leave
            // the job. Only a child created with the breakaway flag does.
            | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        info.BasicLimitInformation.PriorityClass = NORMAL_PRIORITY_CLASS.0;
        // This process, and for each worker the next one as well: one that is
        // stuck in a driver may take its time to die.
        info.BasicLimitInformation.ActiveProcessLimit = 1 + 2;
        #[cfg(target_arch = "x86_64")]
        if flanager_collect::ryzen_installed() {
            info.BasicLimitInformation.ActiveProcessLimit += 2;
        }
        info.JobMemoryLimit = memory;
        if let Err(e) = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const c_void,
            std::mem::size_of_val(&info) as u32,
        ) {
            errors.push(format!("memory and priority limits: {}", e.message()));
        }
        // CpuRate is in 1/10000 of all CPUs; half of one is 5000 / count.
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get()) as u32;
        let mut cpu = JOBOBJECT_CPU_RATE_CONTROL_INFORMATION {
            ControlFlags: JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP,
            ..Default::default()
        };
        cpu.Anonymous.CpuRate = (5000 / cpus).max(1);
        if let Err(e) = SetInformationJobObject(
            job,
            JobObjectCpuRateControlInformation,
            &cpu as *const _ as *const c_void,
            std::mem::size_of_val(&cpu) as u32,
        ) {
            errors.push(format!("CPU limit: {}", e.message()));
        }
        if let Err(e) = AssignProcessToJobObject(job, GetCurrentProcess()) {
            return vec![format!("joining the job object: {}", e.message())];
        }
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetPriorityClass, NORMAL_PRIORITY_CLASS,
    };

    /// The limits last as long as the process, so a second one takes them.
    #[test]
    fn limits_apply_and_leave_the_agent_at_normal_priority() {
        const CHILD: &str = "FLANAGER_TEST_JOB_LIMITS";
        if std::env::var_os(CHILD).is_some() {
            assert_eq!(limit_own_resources(512 << 20), Vec::<String>::new());
            // SAFETY: the pseudo handle of this process is always valid.
            let class = unsafe { GetPriorityClass(GetCurrentProcess()) };
            assert_eq!(class, NORMAL_PRIORITY_CLASS.0);
            return;
        }
        let name = std::thread::current().name().unwrap().to_owned();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&child.stdout);
        assert!(child.status.success() && out.contains("1 passed"), "{out}");
    }
}
