//! Viewer side: find the newest release and download packages.
//!
//! Nothing fetched is trusted until its signature or digest checks out, so
//! the source can be a mirror or a plain directory without weakening
//! anything. TLS here only hides what is being downloaded.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::manifest::{
    Asset, Checker, MANIFEST_NAME, MAX_MANIFEST, MAX_SIGNATURE, SIGNATURE_NAME, SignedManifest,
};

/// Releases of the official repository.
pub const GITHUB: &str = "https://github.com/Zi0MIX/flanager/releases";

/// Where releases come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A GitHub releases page: `latest/download/<file>` names the newest
    /// published release, `download/v<version>/<file>` a specific one.
    GitHub(String),
    /// One release's files under an HTTPS prefix.
    Url(String),
    /// One release's files in a local or network directory.
    Dir(PathBuf),
}

impl Default for Source {
    fn default() -> Self {
        Source::GitHub(GITHUB.into())
    }
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Source::GitHub(u) | Source::Url(u) => f.write_str(u),
            Source::Dir(d) => write!(f, "{}", d.display()),
        }
    }
}

impl Source {
    /// `None` or an empty string means the official repository.
    pub fn parse(text: Option<&str>) -> Result<Self, String> {
        let Some(text) = text.map(str::trim).filter(|t| !t.is_empty()) else {
            return Ok(Self::default());
        };
        let url = text.trim_end_matches('/');
        if let Some(rest) = url.strip_prefix("https://") {
            return Ok(
                if rest.starts_with("github.com/") && rest.ends_with("/releases") {
                    Source::GitHub(url.into())
                } else {
                    Source::Url(url.into())
                },
            );
        }
        let dir = PathBuf::from(text);
        if text.contains("://") || !dir.is_absolute() {
            return Err(format!(
                "update source {text:?} must be an https:// address or an absolute directory"
            ));
        }
        Ok(Source::Dir(dir))
    }

    /// The newest release, or `None` when the source has not published any.
    pub fn latest(&self, keys: &[&str]) -> Result<Option<SignedManifest>, String> {
        let Some(raw) = self.small(MANIFEST_NAME, MAX_MANIFEST)? else {
            return Ok(None);
        };
        let sig = self
            .small(SIGNATURE_NAME, MAX_SIGNATURE)?
            .ok_or("the newest release is not signed")?;
        let sig = String::from_utf8(sig).unwrap_or_default();
        SignedManifest::verify(&raw, &sig, keys)
            .map(Some)
            .map_err(|e| e.to_string())
    }

    fn small(&self, name: &str, max: u64) -> Result<Option<Vec<u8>>, String> {
        let url = match self {
            Source::GitHub(base) => format!("{base}/latest/download/{name}"),
            Source::Url(base) => format!("{base}/{name}"),
            Source::Dir(dir) => {
                let path = dir.join(name);
                return match std::fs::metadata(&path) {
                    Ok(_) => crate::manifest::read_file(&path, max).map(Some),
                    // An unreachable share is an error, an empty one is not.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound && dir.is_dir() => Ok(None),
                    Err(e) => Err(format!("cannot read {}: {e}", path.display())),
                };
            }
        };
        let Some(body) = get(&url, Duration::from_secs(30))? else {
            return Ok(None);
        };
        let mut out = Vec::new();
        body.take(max + 1)
            .read_to_end(&mut out)
            .map_err(|e| format!("{url}: {e}"))?;
        if out.len() as u64 > max {
            return Err(format!("{url} is larger than expected"));
        }
        Ok(Some(out))
    }

    /// Download `asset` of `release` into `dir` and verify it. The file only
    /// gets its final name once it is complete and matches the release.
    pub fn download(
        &self,
        release: &SignedManifest,
        asset: &Asset,
        dir: &Path,
        mut progress: impl FnMut(u64),
    ) -> Result<PathBuf, String> {
        let dest = dir.join(&asset.name);
        if asset.read_verified(dir).is_ok() {
            progress(asset.size);
            return Ok(dest);
        }
        let mut input: Box<dyn Read> = match self {
            Source::Dir(d) => {
                let path = d.join(&asset.name);
                let file = std::fs::File::open(&path)
                    .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
                Box::new(file)
            }
            Source::GitHub(base) => open(&format!(
                "{base}/download/v{}/{}",
                release.version, asset.name
            ))?,
            Source::Url(base) => open(&format!("{base}/{}", asset.name))?,
        };
        let fail = |e: std::io::Error| format!("downloading {}: {e}", asset.name);
        let part = dir.join(format!("{}.part", asset.name));
        let mut output = std::fs::File::create(&part).map_err(fail)?;
        let mut check = Checker::new(asset);
        let mut buf = vec![0u8; 64 * 1024];
        let mut done = 0u64;
        let result = loop {
            let n = match input.read(&mut buf) {
                Ok(0) => break check.finish(),
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => break Err(fail(e)),
            };
            if let Err(e) = check.update(&buf[..n]) {
                break Err(e);
            }
            if let Err(e) = output.write_all(&buf[..n]) {
                break Err(fail(e));
            }
            done += n as u64;
            progress(done);
        };
        drop(output);
        let result = result.and_then(|()| std::fs::rename(&part, &dest).map_err(fail));
        if let Err(e) = result {
            let _ = std::fs::remove_file(&part);
            return Err(e);
        }
        Ok(dest)
    }
}

/// Write the signed manifest pair next to downloaded packages.
pub fn write_signed(dir: &Path, release: &SignedManifest) -> Result<(), String> {
    std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(dir.join(MANIFEST_NAME), release.raw()))
        .and_then(|()| std::fs::write(dir.join(SIGNATURE_NAME), release.signature()))
        .map_err(|e| format!("cannot write to {}: {e}", dir.display()))
}

fn open(url: &str) -> Result<Box<dyn Read>, String> {
    // Packages are tens of megabytes; allow for slow links.
    get(url, Duration::from_secs(1800))?.ok_or_else(|| format!("{url}: not found"))
}

/// GET over HTTPS only, redirects included. `None` for 404.
fn get(url: &str, timeout: Duration) -> Result<Option<Box<dyn Read>>, String> {
    use ureq::tls::{RootCerts, TlsConfig};
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .https_only(true)
        .max_redirects(5)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_global(Some(timeout))
        // No machine or user details, just what is asking.
        .user_agent("flanager-updater")
        .tls_config(
            TlsConfig::builder()
                .root_certs(RootCerts::WebPki)
                .unversioned_rustls_crypto_provider(flanager_proto::tls::provider())
                .build(),
        )
        .build()
        .into();
    match agent.get(url).call() {
        Ok(r) => Ok(Some(Box::new(r.into_body().into_reader()))),
        Err(ureq::Error::StatusCode(404)) => Ok(None),
        Err(e) => Err(format!("{url}: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::tests::{asset, keypair, sign};
    use crate::{Component, Manifest};

    #[test]
    fn sources_are_https_or_absolute_directories() {
        assert_eq!(Source::parse(None).unwrap(), Source::default());
        assert_eq!(Source::parse(Some(" ")).unwrap(), Source::default());
        assert_eq!(
            Source::parse(Some("https://github.com/me/fork/releases/")).unwrap(),
            Source::GitHub("https://github.com/me/fork/releases".into())
        );
        assert!(matches!(
            Source::parse(Some("https://mirror.example/flanager")).unwrap(),
            Source::Url(_)
        ));
        for bad in [
            "http://github.com/x/releases",
            "file:///x",
            "relative/dir",
            "ftp://x",
        ] {
            assert!(Source::parse(Some(bad)).is_err(), "{bad}");
        }
        let abs = std::env::temp_dir();
        assert_eq!(
            Source::parse(abs.to_str()).unwrap(),
            Source::Dir(abs.clone())
        );
    }

    #[test]
    fn directory_source_verifies_everything_it_hands_out() {
        let (key, public) = keypair();
        let keys = [public.as_str()];
        let source_dir = tempfile::tempdir().unwrap();
        let spool = tempfile::tempdir().unwrap();
        let source = Source::Dir(source_dir.path().into());
        assert_eq!(source.latest(&keys).unwrap(), None);
        let gone = Source::Dir(source_dir.path().join("missing"));
        assert!(
            gone.latest(&keys).is_err(),
            "an unreachable share is not 'no release'"
        );

        let a = asset("a.deb", Component::Agent, "linux-x86_64-deb", b"package");
        let m = Manifest::new("9.0.0".parse().unwrap(), 1, vec![a.clone()]);
        let (raw, sig) = sign(&key, &m);
        std::fs::write(source_dir.path().join(MANIFEST_NAME), &raw).unwrap();
        assert!(source.latest(&keys).unwrap_err().contains("not signed"));
        std::fs::write(source_dir.path().join(SIGNATURE_NAME), "00").unwrap();
        assert!(source.latest(&keys).is_err());
        std::fs::write(source_dir.path().join(SIGNATURE_NAME), &sig).unwrap();
        let release = source.latest(&keys).unwrap().unwrap();

        for bad in [&b"packagf"[..], b"pack", b"package and more"] {
            std::fs::write(source_dir.path().join("a.deb"), bad).unwrap();
            source
                .download(&release, &a, spool.path(), |_| {})
                .unwrap_err();
            assert_eq!(std::fs::read_dir(spool.path()).unwrap().count(), 0);
        }
        std::fs::write(source_dir.path().join("a.deb"), b"package").unwrap();
        let mut seen = 0;
        let path = source
            .download(&release, &a, spool.path(), |n| seen = n)
            .unwrap();
        assert_eq!(
            (seen, std::fs::read(path).unwrap()),
            (7, b"package".to_vec())
        );
        write_signed(spool.path(), &release).unwrap();
        assert_eq!(
            crate::manifest::read_signed(spool.path(), &keys).unwrap(),
            release
        );
    }

    /// Against another project's public release: redirects, 404 and digests
    /// on real GitHub. Run with `--ignored`.
    #[test]
    #[ignore = "needs internet access"]
    fn github_release_downloads_follow_redirects_and_match() {
        let source = Source::parse(Some("https://github.com/goreleaser/nfpm/releases")).unwrap();
        // That project has no release.json.
        assert_eq!(source.latest(&[]).unwrap(), None);
        let (key, public) = keypair();
        let mut a = asset(
            "nfpm_2.49.2_Linux_x86_64.tar.gz",
            Component::Agent,
            "linux-x86_64-deb",
            b"",
        );
        a.size = 8049626;
        a.sha256 = "494554fc9105c0bcea5c5e8e6cb9b4ac155ff5b22f27501c9e9e8d8803ca1c15".into();
        let m = Manifest::new("2.49.2".parse().unwrap(), 1, vec![a.clone()]);
        let (raw, sig) = sign(&key, &m);
        let release = SignedManifest::verify(&raw, &sig, &[&public]).unwrap();
        let dir = tempfile::tempdir().unwrap();
        source.download(&release, &a, dir.path(), |_| {}).unwrap();
        a.read_verified(dir.path()).unwrap();
        a.sha256 = "0".repeat(64);
        source
            .download(&release, &a, dir.path(), |_| {})
            .unwrap_err();
    }
}
