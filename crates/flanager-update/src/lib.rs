//! Signed releases.
//!
//! Trust model: the only thing that makes an update acceptable is an Ed25519
//! signature by a release key compiled into the running program. Where the
//! files came from (GitHub, a mirror, a viewer relaying them) is never
//! trusted, and neither is the unprivileged process that staged them: the
//! privileged step in [`apply`] verifies everything again from bytes it
//! holds in memory, then installs exactly those bytes.
//!
//! Installation is left to the operating system's package manager (Windows
//! Installer, dpkg, rpm), so an update is the same operation as installing
//! the new package by hand. Binaries copied into place by hand are told
//! about new releases but never replace themselves.

pub mod apply;
#[cfg(any(windows, target_os = "linux"))]
pub mod elevate;
#[cfg(feature = "fetch")]
pub mod fetch;
pub mod installed;
pub mod manifest;
#[cfg(feature = "fetch")]
pub mod push;

pub use installed::{Component, Installed, Layout};
pub use manifest::{Asset, Manifest, SignedManifest, TRUSTED_KEYS, Version};

/// This build's version.
pub fn current_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).expect("the package version is valid semver")
}

pub fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let text = text.as_bytes();
    if text.len() != N * 2 || !text.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let mut out = [0u8; N];
    for (o, pair) in out.iter_mut().zip(text.chunks(2)) {
        *o = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(out)
}
