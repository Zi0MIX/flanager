//! Native thread waits and incoming process handles, queried only on request.
use super::*;
use crate::inspect::Scan;
use windows::Wdk::System::SystemInformation::SYSTEM_INFORMATION_CLASS;
use windows::Win32::System::Diagnostics::Debug::*;

pub(crate) fn scan(scan: &mut Scan) -> Result<(), String> {
    // SAFETY: query-only handle, closed by Handle even on early return.
    let target = Handle(
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, scan.pid) }
            .map_err(|e| format!("Cannot inspect this process: {}", e.message()))?,
    );
    let created = creation_time(target.0);
    scan.check(created.map(|t| filetime_to_unix(t as i64)))?;
    let mut table = ProcTable::default();
    table.query().ok_or("Cannot query the process list")?;
    let mut tids = Vec::new();
    for (rec, threads) in Records::new(&table.buf) {
        let pid = rec.unique_process_id as u32;
        scan.identities.insert(
            pid,
            (filetime_to_unix(rec.create_time), image_name(rec, pid)),
        );
        if pid == scan.pid && Some(rec.create_time as u64) == created {
            tids.extend(threads.iter().map(|t| t.ClientId.UniqueThread.0 as u32));
        }
    }
    if tids.is_empty() {
        return Err("Process has no live threads".into());
    }
    waits(scan, &tids);
    if let Err(why) = references(scan, target.0) {
        scan.note(why);
    }
    let mut exit = 0;
    // SAFETY: target remains open throughout the scan.
    if unsafe { GetExitCodeProcess(target.0, &mut exit) }.is_err() || exit != STILL_ACTIVE.0 as u32
    {
        return Err("Process exited during inspection".into());
    }
    Ok(())
}

#[allow(non_upper_case_globals, reason = "Windows SDK constants in match arms")]
fn waits(scan: &mut Scan, tids: &[u32]) {
    // SAFETY: synchronous session, no callback. Closed below.
    let session = unsafe { OpenThreadWaitChainSession(Default::default(), None) };
    if session.is_null() {
        scan.note("Windows wait chains are unavailable.");
        return;
    }
    let mut skipped = 0;
    for &tid in tids {
        if Instant::now() >= scan.deadline {
            scan.note("Time limit reached. Some threads were not inspected.");
            break;
        }
        let mut nodes = [WAITCHAIN_NODE_INFO::default(); WCT_MAX_NODE_COUNT as usize];
        let mut count = WCT_MAX_NODE_COUNT;
        let mut cycle = Default::default();
        // SAFETY: synchronous session, count matches allocated array.
        let result = unsafe {
            GetThreadWaitChain(
                session,
                None,
                WAIT_CHAIN_THREAD_OPTIONS(WCT_OUT_OF_PROC_FLAG.0 | WCT_OUT_OF_PROC_CS_FLAG.0),
                tid,
                &mut count,
                nodes.as_mut_ptr(),
                &mut cycle,
            )
        };
        if result.is_err() || count > WCT_MAX_NODE_COUNT {
            skipped += 1;
            continue;
        }
        let chain = &nodes[..count as usize];
        if chain.first().and_then(thread_pid) != Some(scan.pid) {
            continue;
        }
        if cycle.as_bool() {
            scan.note(format!(
                "Windows reports a wait cycle involving thread {tid}."
            ));
        }
        // Only the first external owner is a direct dependency of this process.
        for pair in chain.windows(2) {
            if let Some(pid) = thread_pid(&pair[1])
                && pid != scan.pid
                && pid != 0
            {
                let kind = match pair[0].ObjectType {
                    WctMutexType => "mutex",
                    WctCriticalSectionType => "critical section",
                    WctSendMessageType => "window message",
                    WctAlpcType => "ALPC call",
                    WctComType | WctComActivationType => "COM call",
                    WctProcessWaitType => "process exit",
                    WctThreadWaitType => "thread exit",
                    _ => "thread wait",
                };
                scan.add(pid, format!("Thread {tid} waits on {kind}"), false);
                break;
            }
        }
    }
    // SAFETY: finished with this synchronous session.
    unsafe { CloseThreadWaitChainSession(session) };
    if skipped > 0 {
        scan.note(format!("Windows could not inspect {skipped} thread(s)."));
    }
}

fn thread_pid(node: &WAITCHAIN_NODE_INFO) -> Option<u32> {
    // SAFETY: the tag selects the ThreadObject union member.
    if node.ObjectType == WctThreadType {
        Some(unsafe { node.Anonymous.ThreadObject.ProcessId })
    } else {
        None
    }
}

fn references(scan: &mut Scan, target: HANDLE) -> Result<(), &'static str> {
    // SystemExtendedHandleInformation has two pointer-sized header words,
    // followed by SYSTEM_HANDLE_TABLE_ENTRY_INFO_EX (three words + 16 bytes).
    // Use the type index of our own target handle to filter the snapshot.
    // Object addresses may be redacted. Compare identities with the OS.
    const CLASS: SYSTEM_INFORMATION_CLASS = SYSTEM_INFORMATION_CLASS(64);
    const STRIDE: usize = 3 + 16 / size_of::<usize>();
    const LIMIT: usize = 32 * 1024 * 1024;
    let mut words = vec![0usize; 65536];
    for _ in 0..4 {
        let mut bytes = 0;
        // SAFETY: aligned, initialized storage and its capacity in bytes.
        let status = unsafe {
            NtQuerySystemInformation(
                CLASS,
                words.as_mut_ptr().cast(),
                std::mem::size_of_val(&words[..]) as u32,
                &mut bytes,
            )
        };
        if status.0 == STATUS_INFO_LENGTH_MISMATCH {
            let needed = (bytes as usize).saturating_add(512 * 1024);
            if needed > LIMIT {
                return Err("Handle table exceeds the inspection memory limit.");
            }
            words.resize(needed / size_of::<usize>(), 0);
            continue;
        }
        if !status.is_ok() || words[0] > (words.len() - 2) / STRIDE {
            return Err("Windows did not provide the handle table.");
        }
        let entries = words[2..].as_chunks::<STRIDE>().0.iter().take(words[0]);
        let own = std::process::id() as usize;
        let process_type = entries
            .clone()
            .find(|e| e[1] == own && e[2] == target.0 as usize)
            .map(|entry| type_index(entry))
            .ok_or("Could not identify process handles.")?;
        let mut candidates: HashMap<u32, Vec<usize>> = HashMap::new();
        for entry in entries {
            if type_index(entry) == process_type
                && entry[1] != scan.pid as usize
                && !(entry[1] == own && entry[2] == target.0 as usize)
            {
                candidates
                    .entry(entry[1] as u32)
                    .or_default()
                    .push(entry[2]);
            }
        }
        let mut skipped = 0;
        for (pid, handles) in candidates {
            if Instant::now() >= scan.deadline {
                scan.note("Time limit reached. Some process handles were not checked.");
                break;
            }
            let Some(n) = count_matches(pid, &handles, target, scan.deadline) else {
                skipped += 1;
                continue;
            };
            if n > 0 {
                scan.add(pid, format!("Open process handles: {n}"), true);
            }
        }
        if skipped > 0 {
            scan.note(format!(
                "Could not inspect handles of {skipped} protected or exited processes."
            ));
        }
        return Ok(());
    }
    Err("Handle table changed too quickly. Try refreshing.")
}

fn type_index(entry: &[usize]) -> u16 {
    // ObjectTypeIndex follows GrantedAccess (u32) and CreatorBackTraceIndex (u16).
    (entry[3 + 6 / size_of::<usize>()] >> ((6 % size_of::<usize>()) * 8)) as u16
}

fn count_matches(pid: u32, handles: &[usize], target: HANDLE, deadline: Instant) -> Option<usize> {
    use windows::Win32::Foundation::{CompareObjectHandles, DuplicateHandle};
    use windows::Win32::System::Threading::{GetCurrentProcess, PROCESS_DUP_HANDLE};

    // SAFETY: handles are scoped to this lookup. Never close the original or
    // request any access rights on the temporary identity-only copy.
    let owner = Handle(unsafe { OpenProcess(PROCESS_DUP_HANDLE, false, pid) }.ok()?);
    let mut count = 0;
    for &value in handles {
        if Instant::now() >= deadline {
            return None;
        }
        let mut copy = HANDLE::default();
        // SAFETY: valid owner and output. A handle that closed in the meantime
        // fails the call or compares unequal to the pinned target.
        if unsafe {
            DuplicateHandle(
                owner.0,
                HANDLE(value as _),
                GetCurrentProcess(),
                &mut copy,
                0,
                false,
                Default::default(),
            )
        }
        .is_ok()
        {
            let copy = Handle(copy);
            // SAFETY: both handles remain open through the comparison.
            if unsafe { CompareObjectHandles(copy.0, target) }.as_bool() {
                count += 1;
            }
        }
    }
    Some(count)
}
