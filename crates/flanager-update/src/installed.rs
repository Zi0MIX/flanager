//! What is installed on this machine, and how.
//!
//! Every package ships a one-line marker (`<format> <version>`) next to its
//! program. The marker says which package format to update with. It is not a
//! security boundary: the privileged step separately requires that the
//! install directory is writable only by administrators.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::Version;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Component {
    Desktop,
    Agent,
}

impl Component {
    pub const ALL: [Component; 2] = [Component::Agent, Component::Desktop];

    /// Package name, and program name without extension.
    pub fn package(self) -> &'static str {
        match self {
            Component::Desktop => "flanager",
            Component::Agent => "flanager-agent",
        }
    }

    pub fn program(self) -> String {
        format!("{}{}", self.package(), std::env::consts::EXE_SUFFIX)
    }
}

/// Where packages put things on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// Programs.
    pub bin: PathBuf,
    /// Package markers.
    pub markers: PathBuf,
    /// Private to administrators: verified packages, logs and the outcome of
    /// the last update.
    pub work: PathBuf,
}

/// Agent-owned drop directory watched by the root helper (Linux).
pub const LINUX_SPOOL: &str = "/var/lib/flanager";
/// Creating this file in the spool asks the root helper to install.
pub const REQUEST_NAME: &str = "request";

impl Layout {
    #[cfg(not(windows))]
    pub fn system() -> Self {
        Self {
            bin: "/usr/bin".into(),
            markers: "/usr/lib/flanager".into(),
            work: "/var/lib/flanager-update".into(),
        }
    }

    /// From Windows Installer's record of the install directory, which only
    /// administrators can write. Never from the location of the running
    /// program or from the environment.
    #[cfg(windows)]
    pub fn system() -> Self {
        let dir = install_dir().unwrap_or_else(|| r"C:\Program Files\flanager".into());
        Self {
            bin: dir.clone(),
            markers: dir.clone(),
            work: dir.join("updates"),
        }
    }

    pub fn program(&self, component: Component) -> PathBuf {
        self.bin.join(component.program())
    }

    pub fn marker(&self, component: Component) -> PathBuf {
        self.markers
            .join(format!("{}.package", component.package()))
    }

    pub fn installed(&self, component: Component) -> Option<Installed> {
        let text = std::fs::read_to_string(self.marker(component)).ok()?;
        let (format, version) = text.trim().split_once(' ')?;
        if !matches!(format, "msi" | "deb" | "rpm") {
            return None;
        }
        Some(Installed {
            format: format.to_string(),
            version: version.parse().ok()?,
        })
    }

    /// The package the running program belongs to, or `None` when this
    /// program is a copy from elsewhere, even if a package is installed too.
    pub fn running(&self, component: Component) -> Option<Installed> {
        let exe = std::env::current_exe().ok()?;
        same_file(&exe, &self.program(component)).then_some(())?;
        self.installed(component)
    }
}

#[cfg(windows)]
fn install_dir() -> Option<PathBuf> {
    use windows::Win32::System::Registry::{
        HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY, RegGetValueW,
    };
    use windows::core::w;
    let mut buf = [0u16; 512];
    let mut len = std::mem::size_of_val(&buf) as u32;
    // SAFETY: `len` is the size of `buf` in bytes; the result is a
    // NUL-terminated string within it.
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\flanager"),
            w!("InstallDir"),
            RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut len),
        )
    }
    .ok()
    .ok()?;
    let text = String::from_utf16_lossy(&buf[..(len as usize / 2).saturating_sub(1)]);
    let dir = PathBuf::from(text.trim_end_matches('\\'));
    dir.is_absolute().then_some(dir)
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    /// "msi", "deb" or "rpm".
    pub format: String,
    pub version: Version,
}

impl Installed {
    /// The asset target to update this installation with.
    pub fn target(&self) -> String {
        target(&self.format)
    }
}

pub fn target(format: &str) -> String {
    format!(
        "{}-{}-{format}",
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers_identify_packaged_installs_only() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout {
            bin: dir.path().into(),
            markers: dir.path().into(),
            work: dir.path().join("work"),
        };
        assert_eq!(layout.installed(Component::Agent), None);
        let marker = layout.marker(Component::Agent);
        for bad in ["", "deb", "deb nonsense", "exe 0.2.0"] {
            std::fs::write(&marker, bad).unwrap();
            assert_eq!(layout.installed(Component::Agent), None, "{bad:?}");
        }
        std::fs::write(&marker, "rpm 0.2.0-rc.1\n").unwrap();
        let i = layout.installed(Component::Agent).unwrap();
        assert_eq!(i.version.to_string(), "0.2.0-rc.1");
        assert!(i.target().ends_with("-rpm"));
        assert_eq!(layout.installed(Component::Desktop), None);
        // The test runner is not the packaged program.
        assert_eq!(layout.running(Component::Agent), None);
    }
}
