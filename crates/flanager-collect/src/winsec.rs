//! File-permission checks for the Windows service.
//!
//! The service runs as LocalSystem. If an ordinary user could replace its
//! executable, plant a DLL next to it, edit its config (trusting another CA,
//! enabling actions) or read its private key, that user would gain SYSTEM
//! rights or impersonate the agent. `install` uses these checks to refuse
//! such layouts, and restricts the key to SYSTEM and Administrators.

use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows::Win32::Foundation::{GENERIC_ALL, GENERIC_READ, GENERIC_WRITE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW,
    GetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT, SetNamedSecurityInfoW,
};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, EqualSid, GetAce,
    GetSecurityDescriptorDacl, GetSecurityDescriptorOwner, INHERIT_ONLY_ACE, IsValidAcl,
    OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
};
use windows::Win32::System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE};
use windows::core::{BOOL, PCWSTR};

// Access bits (winnt.h).
const FILE_WRITE_DATA: u32 = 0x0002; // also FILE_ADD_FILE on directories
const FILE_APPEND_DATA: u32 = 0x0004; // also FILE_ADD_SUBDIRECTORY
const FILE_DELETE_CHILD: u32 = 0x0040;
const DELETE: u32 = 0x0001_0000;
const WRITE_DAC: u32 = 0x0004_0000;
const WRITE_OWNER: u32 = 0x0008_0000;
const FILE_READ_DATA: u32 = 0x0001;
const MODIFY: u32 =
    FILE_WRITE_DATA | FILE_APPEND_DATA | FILE_DELETE_CHILD | DELETE | WRITE_DAC | WRITE_OWNER;

// An individual administrator's unelevated processes still have that user's SID.
const TRUSTED_SIDS: &[&str] = &[
    "S-1-5-18",                                                       // SYSTEM
    "S-1-5-32-544",                                                   // Administrators
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464", // TrustedInstaller
];

fn wide(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// A SID from its string form, freed on drop.
struct Sid(PSID);

impl Sid {
    fn parse(s: &str) -> Option<Self> {
        let w: Vec<u16> = s.encode_utf16().chain(Some(0)).collect();
        let mut sid = PSID::default();
        // SAFETY: NUL-terminated input, out pointer freed with LocalFree.
        unsafe { ConvertStringSidToSidW(PCWSTR(w.as_ptr()), &mut sid) }.ok()?;
        Some(Sid(sid))
    }
}

impl Drop for Sid {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSidToSidW.
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

/// A security descriptor allocated by the system, freed on drop.
struct Sd(PSECURITY_DESCRIPTOR);

impl Drop for Sd {
    fn drop(&mut self) {
        // SAFETY: allocated by GetNamedSecurityInfoW or the SDDL converter.
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

fn read_sd(path: &Path) -> Result<Sd, String> {
    let w = wide(path);
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: NUL-terminated path; the descriptor is freed by `Sd`.
    let err = unsafe {
        GetNamedSecurityInfoW(
            PCWSTR(w.as_ptr()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            None,
            None,
            None,
            None,
            &mut sd,
        )
    };
    if err.is_err() {
        return Err(format!(
            "cannot read the permissions of {}: {}",
            path.display(),
            std::io::Error::from_raw_os_error(err.0 as i32)
        ));
    }
    Ok(Sd(sd))
}

fn sddl_sd(sddl: &str) -> Result<Sd, String> {
    let w: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
    let mut psd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: NUL-terminated SDDL; freed by `Sd`.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(w.as_ptr()),
            SDDL_REVISION_1,
            &mut psd,
            None,
        )
    }
    .map_err(|e| format!("cannot build a security descriptor: {}", e.message()))?;
    Ok(Sd(psd))
}

fn trusted_sids() -> Result<Vec<Sid>, String> {
    TRUSTED_SIDS
        .iter()
        .map(|s| Sid::parse(s).ok_or_else(|| format!("invalid trusted SID {s}")))
        .collect()
}

fn owner_is_trusted(sd: &Sd, trusted: &[Sid]) -> bool {
    let mut owner = PSID::default();
    let mut defaulted = BOOL(0);
    // SAFETY: the owner points into the live descriptor.
    unsafe {
        GetSecurityDescriptorOwner(sd.0, &mut owner, &mut defaulted).is_ok()
            && !owner.is_invalid()
            && trusted.iter().any(|t| EqualSid(owner, t.0).is_ok())
    }
}

/// A token for a hypothetical ordinary user misses grants to named accounts
/// and custom groups. Inspect every applicable grant instead. Conservatively
/// reject ambiguous rules even if a deny entry might cancel a grant.
fn untrusted_grant(sd: &Sd, trusted: &[Sid], rights: u32) -> Result<bool, String> {
    let mut dacl = std::ptr::null_mut();
    let mut present = BOOL(0);
    let mut defaulted = BOOL(0);
    // SAFETY: the descriptor is OS-provided and owns the ACL and all ACEs
    // for the duration of this scan. GetAce indexes only the validated ACL.
    unsafe {
        GetSecurityDescriptorDacl(sd.0, &mut present, &mut dacl, &mut defaulted)
            .map_err(|e| e.message())?;
        if !present.as_bool() || dacl.is_null() {
            return Ok(true); // Missing and NULL DACLs grant full access.
        }
        if !IsValidAcl(dacl).as_bool() {
            return Err("invalid file access control list".into());
        }
        let mut mask = rights | GENERIC_ALL.0;
        if rights & FILE_READ_DATA != 0 {
            mask |= GENERIC_READ.0;
        }
        if rights & (FILE_WRITE_DATA | FILE_APPEND_DATA) != 0 {
            mask |= GENERIC_WRITE.0;
        }
        for i in 0..u32::from((*dacl).AceCount) {
            let mut raw = std::ptr::null_mut();
            GetAce(dacl, i, &mut raw).map_err(|e| e.message())?;
            let header = &*raw.cast::<ACE_HEADER>();
            if u32::from(header.AceFlags) & INHERIT_ONLY_ACE.0 != 0 {
                continue;
            }
            match u32::from(header.AceType) {
                ACCESS_DENIED_ACE_TYPE => continue,
                ACCESS_ALLOWED_ACE_TYPE => {}
                _ => return Ok(true), // Unsupported layouts cannot prove safety.
            }
            // Standard allow ACEs contain the SID inline starting at SidStart.
            let ace = &*raw.cast::<ACCESS_ALLOWED_ACE>();
            let sid = PSID(std::ptr::addr_of!(ace.SidStart).cast_mut().cast());
            if ace.Mask & mask != 0 && !trusted.iter().any(|t| EqualSid(sid, t.0).is_ok()) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// What a path is used for, which decides the rights that matter.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Use {
    /// The service executable: its directory must not accept new files
    /// either, or a planted DLL would be loaded as SYSTEM.
    Executable,
    /// Read by the service (config, certificates, key).
    Data,
}

/// Why non-administrators could change `path` (or swap it out through one
/// of its directories), or `None` when they cannot.
pub fn writable_by_users(path: &Path, usage: Use) -> Result<Option<String>, String> {
    let trusted = trusted_sids()?;
    let dir_bad = FILE_DELETE_CHILD | DELETE | WRITE_DAC | WRITE_OWNER;

    let mut current = Some(path);
    let mut first = true;
    while let Some(p) = current {
        // A UNC path or bare prefix has no further ancestors to check.
        if p.as_os_str().is_empty() {
            break;
        }
        let sd = read_sd(p)?;
        if !owner_is_trusted(&sd, &trusted) {
            return Ok(Some(format!(
                "{} is owned by an account other than SYSTEM, Administrators or TrustedInstaller",
                p.display()
            )));
        }
        let mut bad = if first { MODIFY } else { dir_bad };
        if !first && usage == Use::Executable && p == path.parent().unwrap_or(p) {
            bad |= FILE_WRITE_DATA | FILE_APPEND_DATA;
        }
        if untrusted_grant(&sd, &trusted, bad)? {
            return Ok(Some(format!(
                "permissions may allow non-administrators to {} {}",
                if first {
                    "modify or replace"
                } else {
                    "change the contents of"
                },
                p.display()
            )));
        }
        first = false;
        current = p.parent();
    }
    Ok(None)
}

/// Whether ordinary users can read `path`.
pub fn readable_by_users(path: &Path) -> Result<bool, String> {
    untrusted_grant(&read_sd(path)?, &trusted_sids()?, FILE_READ_DATA)
}

/// Make `path` (the private key) readable only by SYSTEM and Administrators,
/// owned by Administrators, with inheritance from its directory cut.
pub fn restrict_to_admins(path: &Path) -> Result<(), String> {
    apply_sddl(path, "O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)")
}

/// Whether ordinary users can create files or folders in `dir`.
pub fn users_can_add_to(dir: &Path) -> Result<bool, String> {
    untrusted_grant(
        &read_sd(dir)?,
        &trusted_sids()?,
        FILE_WRITE_DATA | FILE_APPEND_DATA,
    )
}

/// Let only SYSTEM and Administrators change `dir` (the service writes and
/// rotates its log there); users keep read access. Files below it inherit
/// the new rules, except those with a protected DACL such as the key.
pub fn restrict_dir(dir: &Path) -> Result<(), String> {
    apply_sddl(
        dir,
        "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)",
    )
}

fn apply_sddl(path: &Path, sddl: &str) -> Result<(), String> {
    let sd = sddl_sd(sddl)?;
    let mut present = BOOL(0);
    let mut defaulted = BOOL(0);
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut owner = PSID::default();
    // SAFETY: valid descriptor; pointers point into it.
    unsafe {
        GetSecurityDescriptorDacl(sd.0, &mut present, &mut dacl, &mut defaulted)
            .map_err(|e| e.message())?;
        GetSecurityDescriptorOwner(sd.0, &mut owner, &mut defaulted).map_err(|e| e.message())?;
    }
    let mut what = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
    if !owner.is_invalid() {
        what |= OWNER_SECURITY_INFORMATION;
    }
    let w = wide(path);
    // SAFETY: NUL-terminated path; owner and DACL live in `sd`.
    let err = unsafe {
        SetNamedSecurityInfoW(
            PCWSTR(w.as_ptr()),
            SE_FILE_OBJECT,
            what,
            (!owner.is_invalid()).then_some(owner),
            None,
            Some(dacl as *const ACL),
            None,
        )
    };
    if err.is_err() {
        return Err(format!(
            "cannot restrict access to {}: {}",
            path.display(),
            std::io::Error::from_raw_os_error(err.0 as i32)
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_directories_are_not_user_writable() {
        let windir = std::env::var_os("SystemRoot").unwrap();
        let kernel = Path::new(&windir).join("System32").join("kernel32.dll");
        assert_eq!(writable_by_users(&kernel, Use::Executable).unwrap(), None);
    }

    fn set_dacl(path: &Path, sddl: &str) {
        let sd = sddl_sd(sddl).unwrap();
        let mut present = BOOL(0);
        let mut defaulted = BOOL(0);
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let w = wide(path);
        unsafe {
            GetSecurityDescriptorDacl(sd.0, &mut present, &mut dacl, &mut defaulted).unwrap();
            let e = SetNamedSecurityInfoW(
                PCWSTR(w.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(dacl as *const ACL),
                None,
            );
            assert!(e.is_ok(), "{e:?}");
        }
    }

    #[test]
    fn restricted_dir_takes_users_create_rights_away() {
        let temp = tempfile::tempdir().unwrap();
        let d = temp.path().to_owned();
        std::fs::write(d.join("agent.toml"), b"x").unwrap();
        // Like C:\ProgramData: users may add files and folders.
        set_dacl(
            &d,
            "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;OW)(A;OICI;0x1200a9;;;BU)(A;CI;0x116;;;BU)",
        );
        let key = d.join("node.key");
        std::fs::write(&key, b"private").unwrap();
        // Keep owner access for cleanup without requiring an elevated test runner.
        set_dacl(&key, "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;SDRC;;;OW)");
        let before = users_can_add_to(&d).unwrap();
        restrict_dir(&d).unwrap();
        let after = users_can_add_to(&d).unwrap();
        let exposed = readable_by_users(&key).unwrap();
        let readable = readable_by_users(&d.join("agent.toml")).unwrap();
        // The owner may still rewrite the DACL; open it up again to clean up.
        set_dacl(&d, "D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
        set_dacl(&d.join("agent.toml"), "D:P(A;;FA;;;OW)");
        temp.close().unwrap();
        assert!(before);
        assert!(!after);
        assert!(readable, "users keep read access");
        assert!(
            !exposed,
            "directory inheritance must not expose the private key"
        );
    }

    #[test]
    fn explicit_and_inherited_grants_to_named_principals_are_checked() {
        let trusted = trusted_sids().unwrap();
        for principal in [
            "WD",
            "S-1-5-21-111-222-333-1001",
            "S-1-5-21-111-222-333-2017",
        ] {
            for flags in ["", "ID"] {
                let sd = sddl_sd(&format!(
                    "O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;{flags};GW;;;{principal})"
                ))
                .unwrap();
                assert!(owner_is_trusted(&sd, &trusted));
                assert!(untrusted_grant(&sd, &trusted, MODIFY).unwrap());
                assert!(untrusted_grant(&sd, &trusted, FILE_WRITE_DATA).unwrap());
            }
        }
        let sd = sddl_sd("O:SYD:P(A;;FR;;;S-1-5-21-111-222-333-1001)").unwrap();
        assert!(!untrusted_grant(&sd, &trusted, MODIFY).unwrap());
        assert!(untrusted_grant(&sd, &trusted, FILE_READ_DATA).unwrap());
    }

    #[test]
    fn protected_ownership_and_inheritance_are_distinct_from_current_access() {
        let trusted = trusted_sids().unwrap();
        let personal = sddl_sd("O:S-1-5-21-111-222-333-1001D:P(A;;FA;;;BA)").unwrap();
        assert!(!owner_is_trusted(&personal, &trusted));
        let dir = sddl_sd("O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;OICIIO;GA;;;CO)(A;;FR;;;BU)").unwrap();
        assert!(owner_is_trusted(&dir, &trusted));
        assert!(!untrusted_grant(&dir, &trusted, MODIFY).unwrap());
        let missing = sddl_sd("O:SY").unwrap();
        assert!(untrusted_grant(&missing, &trusted, MODIFY).unwrap());
    }
}
