//! The release manifest: `release.json` with a detached signature in
//! `release.json.sig`.

use std::path::Path;

use ring::digest::{Context, SHA256};
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::{Deserialize, Serialize};

pub use semver::Version;

use crate::Component;

/// Ed25519 public keys (hex) whose releases this build installs. To rotate,
/// ship a release signed by the old key that also lists the new one, and
/// drop the old key in the release after that.
pub const TRUSTED_KEYS: &[&str] =
    &["41b3e7412783984f9b94b382878279e00904c1476d042d2cfbcef14c8d59e05f"];

pub const MANIFEST_NAME: &str = "release.json";
pub const SIGNATURE_NAME: &str = "release.json.sig";
/// Small enough to relay to an agent in one frame.
pub const MAX_MANIFEST: u64 = 32 * 1024;
pub const MAX_SIGNATURE: u64 = 1024;
/// Upper bound for one package, whatever the manifest says.
pub const MAX_PACKAGE: u64 = 128 << 20;
const SCHEMA: u32 = 1;
/// Signed together with the manifest, so a signature made by this key for
/// any other purpose is never valid here.
const DOMAIN: &[u8] = b"flanager release manifest v1\n";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema: u32,
    pub product: String,
    pub version: Version,
    pub published_unix: u64,
    pub assets: Vec<Asset>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asset {
    /// Plain file name, the same in the release and on disk.
    pub name: String,
    pub component: Component,
    /// OS, architecture and package format, such as "linux-x86_64-deb".
    pub target: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyError {
    /// Not signed by a trusted key. Never install or relay it.
    Untrusted,
    Invalid(String),
}

impl std::fmt::Display for VerifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VerifyError::Untrusted => {
                f.write_str("the release is not signed by a trusted flanager release key")
            }
            VerifyError::Invalid(why) => write!(f, "the release manifest is unusable: {why}"),
        }
    }
}

/// A manifest whose signature has been checked. The only way to get one is
/// [`SignedManifest::verify`].
#[derive(Debug, Clone, PartialEq)]
pub struct SignedManifest {
    raw: Vec<u8>,
    signature: String,
    manifest: Manifest,
}

impl std::ops::Deref for SignedManifest {
    type Target = Manifest;
    fn deref(&self) -> &Manifest {
        &self.manifest
    }
}

impl SignedManifest {
    /// Check the signature first; nothing in `raw` is parsed before that.
    pub fn verify(raw: &[u8], signature: &str, keys: &[&str]) -> Result<Self, VerifyError> {
        if raw.len() as u64 > MAX_MANIFEST {
            return Err(VerifyError::Untrusted);
        }
        let sig = crate::unhex::<64>(signature.trim()).ok_or(VerifyError::Untrusted)?;
        let message = signed_bytes(raw);
        let genuine = keys.iter().filter_map(|k| crate::unhex::<32>(k)).any(|k| {
            UnparsedPublicKey::new(&ED25519, k)
                .verify(&message, &sig)
                .is_ok()
        });
        if !genuine {
            return Err(VerifyError::Untrusted);
        }
        let manifest: Manifest =
            serde_json::from_slice(raw).map_err(|e| VerifyError::Invalid(e.to_string()))?;
        manifest.check().map_err(VerifyError::Invalid)?;
        Ok(Self {
            raw: raw.to_vec(),
            signature: signature.trim().to_string(),
            manifest,
        })
    }

    pub fn raw(&self) -> &[u8] {
        &self.raw
    }

    pub fn signature(&self) -> &str {
        &self.signature
    }
}

/// The exact bytes a release key signs.
pub fn signed_bytes(raw: &[u8]) -> Vec<u8> {
    [DOMAIN, raw].concat()
}

impl Manifest {
    pub fn new(version: Version, published_unix: u64, assets: Vec<Asset>) -> Self {
        Self {
            schema: SCHEMA,
            product: "flanager".into(),
            version,
            published_unix,
            assets,
        }
    }

    pub fn check(&self) -> Result<(), String> {
        if self.schema != SCHEMA || self.product != "flanager" {
            return Err("made for a different updater; install this release by hand".into());
        }
        // Build metadata has no precedence, so it could disguise a replay.
        if !self.version.build.is_empty() {
            return Err("the version carries build metadata".into());
        }
        for (i, a) in self.assets.iter().enumerate() {
            if !safe_name(&a.name) {
                return Err(format!("unsafe asset name {:?}", a.name));
            }
            if a.size == 0 || a.size > MAX_PACKAGE || crate::unhex::<32>(&a.sha256).is_none() {
                return Err(format!("bad size or digest for {}", a.name));
            }
            if self.assets[..i]
                .iter()
                .any(|b| b.name == a.name || (b.component, &b.target) == (a.component, &a.target))
            {
                return Err(format!("{} is listed twice", a.name));
            }
        }
        Ok(())
    }

    pub fn asset(&self, component: Component, target: &str) -> Option<&Asset> {
        self.assets
            .iter()
            .find(|a| a.component == component && a.target == target)
    }

    /// Refuse anything that is not strictly newer than `installed`: an old
    /// release stays validly signed, with whatever holes it had.
    pub fn require_newer(&self, installed: &Version) -> Result<(), String> {
        if self.version > *installed {
            Ok(())
        } else {
            Err(format!(
                "release {} is not newer than the installed {installed}",
                self.version
            ))
        }
    }
}

/// One path component of plain characters: no separators, drive letters,
/// alternate streams, leading dots or option-like dashes.
fn safe_name(name: &str) -> bool {
    (1..=120).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && !name.ends_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Incremental size and SHA-256 check of one asset.
pub struct Checker {
    hash: Context,
    left: u64,
    want: [u8; 32],
}

impl Checker {
    pub fn new(asset: &Asset) -> Self {
        Self {
            hash: Context::new(&SHA256),
            left: asset.size,
            want: crate::unhex(&asset.sha256).unwrap_or_default(),
        }
    }

    /// Account for `part`, failing as soon as there is more than promised.
    pub fn update(&mut self, part: &[u8]) -> Result<(), String> {
        self.left = self
            .left
            .checked_sub(part.len() as u64)
            .ok_or("the package is larger than the release says")?;
        self.hash.update(part);
        Ok(())
    }

    pub fn finish(self) -> Result<(), String> {
        if self.left != 0 {
            return Err("the package is incomplete".into());
        }
        if self.hash.finish().as_ref() != self.want {
            return Err("the package does not match the signed release".into());
        }
        Ok(())
    }
}

impl Asset {
    pub fn check(&self, bytes: &[u8]) -> Result<(), String> {
        let mut c = Checker::new(self);
        c.update(bytes)?;
        c.finish()
    }

    /// Read this asset from `dir` into memory and verify those bytes.
    pub fn read_verified(&self, dir: &Path) -> Result<Vec<u8>, String> {
        let bytes = read_file(&dir.join(&self.name), self.size)?;
        self.check(&bytes)?;
        Ok(bytes)
    }
}

/// Read and verify the manifest pair in `dir`.
pub fn read_signed(dir: &Path, keys: &[&str]) -> Result<SignedManifest, String> {
    let raw = read_file(&dir.join(MANIFEST_NAME), MAX_MANIFEST)?;
    let sig = read_file(&dir.join(SIGNATURE_NAME), MAX_SIGNATURE)?;
    let sig = std::str::from_utf8(&sig).unwrap_or_default();
    SignedManifest::verify(&raw, sig, keys).map_err(|e| e.to_string())
}

/// Bounded read of a regular file that does not follow a final symlink and
/// cannot block on a FIFO: the directory may belong to someone else.
pub(crate) fn read_file(path: &Path, max: u64) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let fail = |e: std::io::Error| format!("cannot read {}: {e}", path.display());
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let file = options.open(path).map_err(fail)?;
    let md = file.metadata().map_err(fail)?;
    if !md.is_file() || md.len() > max {
        return Err(format!(
            "{} is not a file of the expected size",
            path.display()
        ));
    }
    let mut bytes = Vec::with_capacity(md.len() as usize);
    file.take(max + 1).read_to_end(&mut bytes).map_err(fail)?;
    if bytes.len() as u64 > max {
        return Err(format!("{} is larger than expected", path.display()));
    }
    Ok(bytes)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    pub fn keypair() -> (Ed25519KeyPair, String) {
        let doc = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
        let key = Ed25519KeyPair::from_pkcs8(doc.as_ref()).unwrap();
        let public = crate::hex(key.public_key().as_ref());
        (key, public)
    }

    pub fn asset(name: &str, component: Component, target: &str, bytes: &[u8]) -> Asset {
        Asset {
            name: name.into(),
            component,
            target: target.into(),
            size: bytes.len() as u64,
            sha256: crate::hex(ring::digest::digest(&SHA256, bytes).as_ref()),
        }
    }

    pub fn sign(key: &Ed25519KeyPair, m: &Manifest) -> (Vec<u8>, String) {
        let raw = serde_json::to_vec(m).unwrap();
        let sig = crate::hex(key.sign(&signed_bytes(&raw)).as_ref());
        (raw, sig)
    }

    fn manifest(version: &str) -> Manifest {
        Manifest::new(
            version.parse().unwrap(),
            1,
            vec![asset("a.deb", Component::Agent, "linux-x86_64-deb", b"pkg")],
        )
    }

    #[test]
    fn embedded_keys_are_usable() {
        assert!(!TRUSTED_KEYS.is_empty());
        for k in TRUSTED_KEYS {
            assert!(crate::unhex::<32>(k).is_some(), "{k}");
        }
    }

    #[test]
    fn only_untampered_manifests_from_trusted_keys_verify() {
        let (key, public) = keypair();
        let (_, stranger) = keypair();
        let (raw, sig) = sign(&key, &manifest("1.2.3"));
        let ok = SignedManifest::verify(&raw, &format!("{sig}\n"), &[&stranger, &public]).unwrap();
        assert_eq!(ok.version.to_string(), "1.2.3");
        let untrusted = |raw: &[u8], sig: &str, keys: &[&str]| {
            assert_eq!(
                SignedManifest::verify(raw, sig, keys),
                Err(VerifyError::Untrusted)
            );
        };
        untrusted(&raw, &sig, &[&stranger]);
        untrusted(&raw, &sig, &[]);
        untrusted(&raw, "", &[&public]);
        untrusted(&raw, &sig[2..], &[&public]);
        let mut changed = raw.clone();
        changed[20] ^= 1;
        untrusted(&changed, &sig, &[&public]);
        // A bare signature over the same bytes lacks the domain prefix.
        let bare = crate::hex(key.sign(&raw).as_ref());
        untrusted(&raw, &bare, &[&public]);
    }

    #[test]
    fn signed_but_unsafe_manifests_are_refused() {
        let (key, public) = keypair();
        let refused = |m: &Manifest| {
            let (raw, sig) = sign(&key, m);
            assert!(matches!(
                SignedManifest::verify(&raw, &sig, &[&public]),
                Err(VerifyError::Invalid(_))
            ));
        };
        for name in [
            "", "../a", "a/b", r"a\b", "c:x", "-i.deb", ".hidden", "a.", "a b", "nul\0",
        ] {
            let mut m = manifest("1.0.0");
            m.assets[0].name = name.into();
            refused(&m);
        }
        refused(&manifest("1.0.0+replay"));
        let mut m = manifest("1.0.0");
        m.schema = 2;
        refused(&m);
        let mut m = manifest("1.0.0");
        m.assets[0].size = MAX_PACKAGE + 1;
        refused(&m);
        let mut m = manifest("1.0.0");
        m.assets.push(m.assets[0].clone());
        refused(&m);
    }

    #[test]
    fn versions_only_move_forward() {
        let m = manifest("0.10.0");
        for older in ["0.9.9", "0.10.0-rc.1", "0.2.0"] {
            m.require_newer(&older.parse().unwrap()).unwrap();
        }
        for not_older in ["0.10.0", "0.10.1", "1.0.0-rc.1"] {
            m.require_newer(&not_older.parse().unwrap()).unwrap_err();
        }
    }

    #[test]
    fn packages_must_match_size_and_digest() {
        let a = asset("a.deb", Component::Agent, "t", b"pkg");
        a.check(b"pkg").unwrap();
        assert!(a.check(b"pkgs").unwrap_err().contains("larger"));
        assert!(a.check(b"pk").unwrap_err().contains("incomplete"));
        assert!(a.check(b"pkG").unwrap_err().contains("does not match"));
        let dir = tempfile::tempdir().unwrap();
        assert!(a.read_verified(dir.path()).is_err());
        std::fs::write(dir.path().join("a.deb"), b"pkg").unwrap();
        assert_eq!(a.read_verified(dir.path()).unwrap(), b"pkg");
        std::fs::write(dir.path().join("a.deb"), b"pkg-with-more").unwrap();
        assert!(a.read_verified(dir.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn staged_symlinks_and_fifos_are_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink("/etc/passwd", &link).unwrap();
        assert!(read_file(&link, 1 << 20).is_err());
        let fifo = dir.path().join("fifo");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(read_file(&fifo, 1 << 20).is_err());
    }
}
