//! Release tool: create a release key, describe a set of packages in
//! `release.json`, sign it, and check the result. Used by CI, never shipped.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Parser;
use flanager_update::manifest::{
    MANIFEST_NAME, MAX_MANIFEST, MAX_PACKAGE, SIGNATURE_NAME, signed_bytes,
};
use flanager_update::{Asset, Component, Manifest, SignedManifest, TRUSTED_KEYS, Version};
use ring::signature::{Ed25519KeyPair, KeyPair};

#[derive(Parser)]
#[command(version, about = "Prepare and sign flanager releases")]
enum Cli {
    /// Create an Ed25519 release key and print its public half.
    Keygen {
        /// Private key file to create. Keep it private and backed up.
        #[arg(long)]
        out: PathBuf,
    },
    /// Write release.json for the packages in a directory.
    Manifest {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        version: Version,
    },
    /// Check release.json against the packages next to it and sign it.
    Sign {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        key: PathBuf,
    },
    /// Check signature and packages the way an updater would.
    Verify {
        #[arg(long)]
        dir: PathBuf,
    },
}

fn main() -> ExitCode {
    let result = match Cli::parse() {
        Cli::Keygen { out } => keygen(&out),
        Cli::Manifest { dir, version } => manifest(&dir, version),
        Cli::Sign { dir, key } => sign(&dir, &key),
        Cli::Verify { dir } => verify(&dir),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn keygen(out: &Path) -> Result<(), String> {
    use std::io::Write;
    let doc = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
        .map_err(|_| "cannot generate a key")?;
    let key = Ed25519KeyPair::from_pkcs8(doc.as_ref()).map_err(|e| e.to_string())?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
        .open(out)
        .and_then(|mut f| writeln!(f, "{}", flanager_update::hex(doc.as_ref())))
        .map_err(|e| format!("cannot create {}: {e}", out.display()))?;
    println!("{}", flanager_update::hex(key.public_key().as_ref()));
    eprintln!(
        "Add the public key above to TRUSTED_KEYS. Keep {} private: whoever holds it can update every installation.",
        out.display()
    );
    Ok(())
}

fn load_key(path: &Path) -> Result<Ed25519KeyPair, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let text = text.trim();
    let der = (0..text.len())
        .step_by(2)
        .map(|i| {
            text.get(i..i + 2)
                .and_then(|p| u8::from_str_radix(p, 16).ok())
        })
        .collect::<Option<Vec<u8>>>()
        .ok_or("the key file is damaged")?;
    Ed25519KeyPair::from_pkcs8(&der).map_err(|e| format!("the key file is unusable: {e}"))
}

/// `flanager[-agent]-v<version>-<os>-<arch>.<format>` to component and target.
fn classify(name: &str, version: &Version) -> Option<(Component, String)> {
    let (stem, format) = name.rsplit_once('.')?;
    if !matches!(format, "msi" | "deb" | "rpm") {
        return None;
    }
    let (package, platform) = stem.split_once(&format!("-v{version}-"))?;
    let component = Component::ALL
        .into_iter()
        .find(|c| c.package() == package)?;
    Some((component, format!("{platform}-{format}")))
}

fn describe(dir: &Path, version: &Version) -> Result<Vec<Asset>, String> {
    let mut assets = Vec::new();
    let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for entry in entries {
        let name = entry.map_err(|e| e.to_string())?.file_name();
        let name = name.to_string_lossy().into_owned();
        let Some((component, target)) = classify(&name, version) else {
            continue;
        };
        let bytes = std::fs::read(dir.join(&name)).map_err(|e| format!("{name}: {e}"))?;
        if bytes.len() as u64 > MAX_PACKAGE {
            return Err(format!("{name} is too large"));
        }
        let digest = ring::digest::digest(&ring::digest::SHA256, &bytes);
        assets.push(Asset {
            name,
            component,
            target,
            size: bytes.len() as u64,
            sha256: flanager_update::hex(digest.as_ref()),
        });
    }
    assets.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(assets)
}

fn manifest(dir: &Path, version: Version) -> Result<(), String> {
    let assets = describe(dir, &version)?;
    if assets.is_empty() {
        return Err(format!("no v{version} packages in {}", dir.display()));
    }
    let m = Manifest::new(version, flanager_update::now_unix(), assets);
    m.check()?;
    let text = serde_json::to_string_pretty(&m).map_err(|e| e.to_string())? + "\n";
    if text.len() as u64 > MAX_MANIFEST {
        return Err("the manifest is too large".into());
    }
    std::fs::write(dir.join(MANIFEST_NAME), text).map_err(|e| e.to_string())?;
    print(&m);
    Ok(())
}

fn sign(dir: &Path, key: &Path) -> Result<(), String> {
    let key = load_key(key)?;
    let public = flanager_update::hex(key.public_key().as_ref());
    if !TRUSTED_KEYS.contains(&public.as_str()) {
        return Err(format!(
            "{public} is not in TRUSTED_KEYS; no installation would accept it"
        ));
    }
    let raw =
        std::fs::read(dir.join(MANIFEST_NAME)).map_err(|e| format!("{MANIFEST_NAME}: {e}"))?;
    let m: Manifest = serde_json::from_slice(&raw).map_err(|e| format!("{MANIFEST_NAME}: {e}"))?;
    m.check()?;
    // Never sign for files that are missing or differ.
    if describe(dir, &m.version)? != m.assets {
        return Err("release.json does not match the packages in this directory".into());
    }
    let signature = flanager_update::hex(key.sign(&signed_bytes(&raw)).as_ref());
    std::fs::write(dir.join(SIGNATURE_NAME), format!("{signature}\n"))
        .map_err(|e| e.to_string())?;
    verify(dir)
}

fn verify(dir: &Path) -> Result<(), String> {
    let release: SignedManifest = flanager_update::manifest::read_signed(dir, TRUSTED_KEYS)?;
    for a in &release.assets {
        a.read_verified(dir)
            .map_err(|e| format!("{}: {e}", a.name))?;
    }
    print(&release);
    println!("signature and packages are good");
    Ok(())
}

fn print(m: &Manifest) {
    println!("flanager {}", m.version);
    for a in &m.assets {
        println!("  {}  {:>9}  {}", a.sha256, a.size, a.name);
    }
}

#[test]
fn package_names_map_to_targets() {
    let v: Version = "0.2.0-rc.1".parse().unwrap();
    assert_eq!(
        classify("flanager-agent-v0.2.0-rc.1-linux-x86_64.rpm", &v),
        Some((Component::Agent, "linux-x86_64-rpm".into()))
    );
    assert_eq!(
        classify("flanager-v0.2.0-rc.1-windows-x86_64.msi", &v),
        Some((Component::Desktop, "windows-x86_64-msi".into()))
    );
    for other in [
        "flanager-v0.2.0-windows-x86_64.msi",
        "flanager-v0.2.0-rc.1-windows-x86_64.exe",
        "SHA256SUMS",
        "evil-v0.2.0-rc.1-linux-x86_64.deb",
    ] {
        assert_eq!(classify(other, &v), None, "{other}");
    }
}
