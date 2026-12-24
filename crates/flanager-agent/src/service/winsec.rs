pub use flanager_collect::winsec::*;
use std::ffi::c_void;
use windows::core::PCWSTR;

/// Put the service in a job that keeps it from crowding out the machine,
/// mirroring the limits of the systemd unit: a commit limit (a leak ends in
/// a restart of the agent instead of starving the machine), below-normal
/// priority, the GPU and Ryzen readers and at most half a logical CPU. Best
/// effort; each limit that fails is reported and the rest still apply.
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
    use windows::Win32::System::Threading::{BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess};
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
        info.BasicLimitInformation.PriorityClass = BELOW_NORMAL_PRIORITY_CLASS.0;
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
