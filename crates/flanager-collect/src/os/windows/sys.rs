//! Small Win32 queries: performance info, OS version, account names, and the
//! execution-context mapping for WSL/VM worker processes.

use std::collections::HashMap;

use flanager_proto::types::ProcessContext;
use windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
use windows::Win32::Security::{GetLengthSid, IsValidSid, LookupAccountSidW, PSID, SID_NAME_USE};
use windows::Win32::System::ProcessStatus::{GetPerformanceInfo, PERFORMANCE_INFORMATION};
use windows::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
};
use windows::core::{HSTRING, PWSTR};

pub struct PerfInfo {
    pub process_count: u32,
    pub committed_bytes: u64,
    pub commit_limit_bytes: u64,
    /// System file cache (standby + modified lists), Task Manager's "Cached".
    pub cache_bytes: u64,
}

pub fn perf_info() -> Option<PerfInfo> {
    let mut pi = PERFORMANCE_INFORMATION {
        cb: size_of::<PERFORMANCE_INFORMATION>() as u32,
        ..Default::default()
    };
    // SAFETY: correctly sized out-struct.
    unsafe { GetPerformanceInfo(&mut pi, pi.cb) }.ok()?;
    let page = pi.PageSize as u64;
    Some(PerfInfo {
        process_count: pi.ProcessCount,
        committed_bytes: pi.CommitTotal as u64 * page,
        commit_limit_bytes: pi.CommitLimit as u64 * page,
        cache_bytes: pi.SystemCache as u64 * page,
    })
}

/// Execution context of Windows processes that front a virtualization
/// boundary. The host cannot see which distro or VM a worker serves without
/// administrator rights (the worker's token and command line are protected),
/// so names are left `None` rather than guessed.
pub fn context_for(name: &str) -> Option<ProcessContext> {
    let lower = name.to_ascii_lowercase();
    let base = lower.strip_suffix(".exe").unwrap_or(&lower);
    match base {
        // WSL2 utility VM memory/CPU accounting process.
        "vmmemwsl" => Some(ProcessContext::Wsl { distro: None }),
        // Hyper-V VM memory process (Windows Sandbox, Docker/Hyper-V VMs, and
        // WSL2 on builds that predate vmmemWSL) and the per-VM worker.
        "vmmem" | "vmwp" => Some(ProcessContext::Vm { name: None }),
        _ => None,
    }
}

const CURRENT_VERSION: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";

fn reg_string(value: &str) -> Option<String> {
    registry_string(CURRENT_VERSION, value)
}

pub(super) fn registry_string(path: &str, value: &str) -> Option<String> {
    let key = HSTRING::from(path);
    let name = HSTRING::from(value);
    let mut buf = [0u16; 256];
    let mut size = (buf.len() * 2) as u32;
    // SAFETY: buffer and its byte size; RRF_RT_REG_SZ guarantees termination.
    let st = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &key,
            &name,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if st.is_err() {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let s = String::from_utf16_lossy(&buf[..len]).trim().to_string();
    (!s.is_empty()).then_some(s)
}

fn reg_dword(value: &str) -> Option<u32> {
    let key = HSTRING::from(CURRENT_VERSION);
    let name = HSTRING::from(value);
    let mut v = 0u32;
    let mut size = 4u32;
    // SAFETY: 4-byte out value.
    let st = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &key,
            &name,
            RRF_RT_REG_DWORD,
            None,
            Some((&mut v as *mut u32).cast()),
            Some(&mut size),
        )
    };
    st.is_ok().then_some(v)
}

pub struct OsVersion {
    /// e.g. "Windows 11 Pro 24H2 (build 26100.4061)".
    pub display: String,
    /// e.g. "10.0.26100.4061".
    pub kernel: Option<String>,
}

pub fn os_version() -> Option<OsVersion> {
    let product = reg_string("ProductName")?;
    let build: Option<u32> = reg_string("CurrentBuildNumber")
        .or_else(|| reg_string("CurrentBuild"))
        .and_then(|b| b.parse().ok());
    let ubr = reg_dword("UBR");
    let display_version = reg_string("DisplayVersion").or_else(|| reg_string("ReleaseId"));
    let display = format_os_version(&product, display_version.as_deref(), build, ubr);
    let kernel = match (
        reg_dword("CurrentMajorVersionNumber"),
        reg_dword("CurrentMinorVersionNumber"),
        build,
    ) {
        (Some(maj), Some(min), Some(b)) => Some(match ubr {
            Some(u) => format!("{maj}.{min}.{b}.{u}"),
            None => format!("{maj}.{min}.{b}"),
        }),
        _ => None,
    };
    Some(OsVersion { display, kernel })
}

/// Windows 11 still reports "Windows 10" in `ProductName`; builds 22000 and
/// newer of the client editions are Windows 11.
pub fn format_os_version(
    product: &str,
    display_version: Option<&str>,
    build: Option<u32>,
    ubr: Option<u32>,
) -> String {
    let mut name = product.trim().to_string();
    if build.is_some_and(|b| b >= 22000)
        && let Some(rest) = name.strip_prefix("Windows 10")
    {
        name = format!("Windows 11{rest}");
    }
    if let Some(dv) = display_version.filter(|v| !v.is_empty()) {
        name.push(' ');
        name.push_str(dv);
    }
    match (build, ubr) {
        (Some(b), Some(u)) => name.push_str(&format!(" (build {b}.{u})")),
        (Some(b), None) => name.push_str(&format!(" (build {b})")),
        _ => {}
    }
    name
}

/// SID -> account name, cached by the SID's bytes (including failures).
#[derive(Default)]
pub struct SidNames {
    cache: HashMap<Vec<u8>, Option<String>>,
}

impl SidNames {
    pub fn name_for_psid(&mut self, psid: PSID) -> Option<String> {
        // SAFETY: IsValidSid accepts any pointer to a candidate SID; the
        // length is read only from a valid one.
        let key = unsafe {
            if psid.0.is_null() || !IsValidSid(psid).as_bool() {
                return None;
            }
            std::slice::from_raw_parts(psid.0.cast::<u8>(), GetLengthSid(psid) as usize).to_vec()
        };
        if let Some(v) = self.cache.get(&key) {
            return v.clone();
        }
        let v = lookup_psid(psid);
        self.cache.insert(key, v.clone());
        v
    }
}

fn lookup_psid(psid: PSID) -> Option<String> {
    let mut name = [0u16; 256];
    let mut domain = [0u16; 256];
    let mut name_len = name.len() as u32;
    let mut domain_len = domain.len() as u32;
    let mut use_ = SID_NAME_USE::default();
    // SAFETY: valid SID, buffers with their lengths in characters.
    let res = unsafe {
        LookupAccountSidW(
            None,
            psid,
            Some(PWSTR(name.as_mut_ptr())),
            &mut name_len,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut domain_len,
            &mut use_,
        )
    };
    match res {
        Ok(()) => {
            let s = String::from_utf16_lossy(&name[..name_len as usize]);
            (!s.is_empty()).then_some(s)
        }
        Err(e) => {
            if e.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() {
                tracing::debug!("account name longer than 255 chars");
            }
            None
        }
    }
}

/// Whether this is a laptop, as far as its power supply tells. `true` if
/// unknown.
pub fn has_battery() -> bool {
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    /// "No system battery" in `BatteryFlag`.
    const NONE: u8 = 128;
    let mut status = SYSTEM_POWER_STATUS::default();
    // SAFETY: out pointer to a local struct.
    unsafe { GetSystemPowerStatus(&mut status) }.is_err() || status.BatteryFlag != NONE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_11_is_derived_from_build() {
        assert_eq!(
            format_os_version("Windows 10 Pro", Some("24H2"), Some(26100), Some(4061)),
            "Windows 11 Pro 24H2 (build 26100.4061)"
        );
        assert_eq!(
            format_os_version("Windows 10 Enterprise", Some("22H2"), Some(19045), None),
            "Windows 10 Enterprise 22H2 (build 19045)"
        );
        assert_eq!(
            format_os_version(
                "Windows Server 2022 Datacenter",
                Some("21H2"),
                Some(20348),
                Some(1)
            ),
            "Windows Server 2022 Datacenter 21H2 (build 20348.1)"
        );
        assert_eq!(
            format_os_version("Windows 10 Pro", None, None, None),
            "Windows 10 Pro"
        );
    }

    #[test]
    fn contexts() {
        assert_eq!(
            context_for("vmmemWSL"),
            Some(ProcessContext::Wsl { distro: None })
        );
        assert_eq!(
            context_for("vmmem"),
            Some(ProcessContext::Vm { name: None })
        );
        assert_eq!(
            context_for("vmwp.exe"),
            Some(ProcessContext::Vm { name: None })
        );
        assert_eq!(
            context_for("VMWP.EXE"),
            Some(ProcessContext::Vm { name: None })
        );
        assert_eq!(context_for("wsl.exe"), None);
        assert_eq!(context_for("vmcompute.exe"), None);
        assert_eq!(context_for("explorer.exe"), None);
    }

    #[test]
    fn live_queries() {
        use windows::Win32::Foundation::{HLOCAL, LocalFree};
        use windows::Win32::Security::Authorization::ConvertStringSidToSidW;

        let pi = perf_info().expect("GetPerformanceInfo");
        assert!(pi.process_count > 0);
        assert!(pi.commit_limit_bytes >= pi.committed_bytes);
        let v = os_version().expect("registry");
        assert!(v.display.starts_with("Windows"), "{}", v.display);

        let mut psid = PSID::default();
        // SAFETY: freed below.
        unsafe { ConvertStringSidToSidW(&HSTRING::from("S-1-5-18"), &mut psid) }.unwrap();
        let mut names = SidNames::default();
        assert_eq!(names.name_for_psid(psid).as_deref(), Some("SYSTEM"));
        // Served from the cache the second time.
        assert_eq!(names.cache.len(), 1);
        assert_eq!(names.name_for_psid(psid).as_deref(), Some("SYSTEM"));
        assert_eq!(names.cache.len(), 1);
        assert_eq!(names.name_for_psid(PSID::default()), None);
        // SAFETY: allocated by ConvertStringSidToSidW.
        unsafe {
            LocalFree(Some(HLOCAL(psid.0)));
        }
    }
}
