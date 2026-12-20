//! Fleet CA and node certificate generation (Ed25519).

use std::path::{Path, PathBuf};

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, PKCS_ED25519,
};

#[derive(Debug, thiserror::Error)]
pub enum KeygenError {
    #[error("{0} already exists; refusing to overwrite (use --force to replace it)")]
    Exists(PathBuf),
    #[error("cannot read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("cannot write {path}: {source}")]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("invalid host id {0:?}: use lowercase letters, digits, '-' and '.', like a DNS name")]
    InvalidName(String),
    #[error("certificate error: {0}")]
    Rcgen(#[from] rcgen::Error),
}

pub const CA_CERT_FILE: &str = "ca.crt";
pub const CA_KEY_FILE: &str = "ca.key";

/// Files written by a keygen command.
#[derive(Debug)]
pub struct Written {
    pub cert: PathBuf,
    pub key: PathBuf,
}

pub fn validate_host_id(name: &str) -> Result<(), KeygenError> {
    crate::tls::validate_host_id(name).map_err(|_| KeygenError::InvalidName(name.to_string()))
}

fn validity(params: &mut CertificateParams, years: i64) {
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::days(1);
    params.not_after = now + time::Duration::days(365 * years);
}

fn write_new(path: &Path, contents: &str, force: bool, secret: bool) -> Result<(), KeygenError> {
    if path.exists() && !force {
        return Err(KeygenError::Exists(path.to_path_buf()));
    }
    let werr = |source| KeygenError::Write {
        path: path.to_path_buf(),
        source,
    };
    use std::io::Write;
    // Replace the inode on rotation so old modes and links cannot expose the key.
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let output = if force { tmp.as_path() } else { path };
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(if secret { 0o600 } else { 0o644 });
    }
    #[cfg(not(unix))]
    let _ = secret;
    let mut file = options
        .write(true)
        .create_new(true)
        .open(output)
        .map_err(werr)?;
    let result = file.write_all(contents.as_bytes());
    drop(file);
    if let Err(e) = result.and_then(|_| {
        if force {
            std::fs::rename(output, path)
        } else {
            Ok(())
        }
    }) {
        let _ = std::fs::remove_file(output);
        return Err(werr(e));
    }
    Ok(())
}

// Replace the public certificate first. Preserve the previous certificate
// until the key is in place, so a failed rotation never loses the old key.
// A backup left by an interrupted rotation must be reviewed before retrying.
fn write_pair(paths: Written, cert: &str, key: &str, force: bool) -> Result<Written, KeygenError> {
    let backup = paths.cert.with_extension("crt.previous");
    let preserve = force && paths.cert.exists();
    let backup_error = |source| KeygenError::Write {
        path: backup.clone(),
        source,
    };
    if preserve {
        std::fs::hard_link(&paths.cert, &backup).map_err(backup_error)?;
    }
    if let Err(e) = write_new(&paths.cert, cert, force, false) {
        if preserve {
            std::fs::remove_file(&backup).map_err(backup_error)?;
        }
        return Err(e);
    }
    if let Err(e) = write_new(&paths.key, key, force, true) {
        if preserve {
            std::fs::rename(&backup, &paths.cert).map_err(backup_error)?;
        } else {
            std::fs::remove_file(&paths.cert).map_err(|source| KeygenError::Write {
                path: paths.cert.clone(),
                source,
            })?;
        }
        return Err(e);
    }
    if preserve {
        std::fs::remove_file(&backup).map_err(backup_error)?;
    }
    Ok(paths)
}

fn ensure_dir(dir: &Path) -> Result<(), KeygenError> {
    std::fs::create_dir_all(dir).map_err(|source| KeygenError::Write {
        path: dir.to_path_buf(),
        source,
    })
}

/// `flanager keygen init --out <dir>`: create `ca.crt` and `ca.key`.
pub fn init_ca(out: &Path, force: bool) -> Result<Written, KeygenError> {
    ensure_dir(out)?;
    let cert_path = out.join(CA_CERT_FILE);
    let key_path = out.join(CA_KEY_FILE);
    if !force {
        for p in [&cert_path, &key_path] {
            if p.exists() {
                return Err(KeygenError::Exists(p.clone()));
            }
        }
    }
    let key = KeyPair::generate_for(&PKCS_ED25519)?;
    let mut params = CertificateParams::new(Vec::<String>::new())?;
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params
        .distinguished_name
        .push(DnType::CommonName, "flanager fleet CA");
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    validity(&mut params, 20);
    let cert = params.self_signed(&key)?;
    write_pair(
        Written {
            cert: cert_path,
            key: key_path,
        },
        &cert.pem(),
        &key.serialize_pem(),
        force,
    )
}

#[derive(Clone, Copy, Debug)]
pub enum Role {
    Agent,
    Client,
}

/// Issue a single-purpose leaf so an agent cannot act as a viewer.
pub fn issue_node(
    ca_dir: &Path,
    name: &str,
    out: &Path,
    stem: &str,
    role: Role,
    force: bool,
) -> Result<Written, KeygenError> {
    validate_host_id(name)?;
    let read = |p: PathBuf| {
        std::fs::read_to_string(&p).map_err(|source| KeygenError::Read { path: p, source })
    };
    let ca_cert_pem = read(ca_dir.join(CA_CERT_FILE))?;
    let ca_key_pem = read(ca_dir.join(CA_KEY_FILE))?;
    let ca_key = KeyPair::from_pem(&ca_key_pem)?;
    let issuer = Issuer::from_ca_cert_pem(&ca_cert_pem, ca_key)?;

    ensure_dir(out)?;
    let cert_path = out.join(format!("{stem}.crt"));
    let key_path = out.join(format!("{stem}.key"));
    if !force {
        for p in [&cert_path, &key_path] {
            if p.exists() {
                return Err(KeygenError::Exists(p.clone()));
            }
        }
    }

    let key = KeyPair::generate_for(&PKCS_ED25519)?;
    let mut params = CertificateParams::new(vec![name.to_string()])?;
    params.distinguished_name.push(DnType::CommonName, name);
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![match role {
        Role::Agent => ExtendedKeyUsagePurpose::ServerAuth,
        Role::Client => ExtendedKeyUsagePurpose::ClientAuth,
    }];
    params.use_authority_key_identifier_extension = true;
    validity(&mut params, 10);
    let cert = params.signed_by(&key, &issuer)?;
    write_pair(
        Written {
            cert: cert_path,
            key: key_path,
        },
        &cert.pem(),
        &key.serialize_pem(),
        force,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_rotation_preserves_the_working_ca_pair() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_owned();
        let ca = init_ca(&dir, false).unwrap();
        let old_cert = std::fs::read(&ca.cert).unwrap();
        let old_key = std::fs::read(&ca.key).unwrap();
        // Force the key write to fail after the public certificate was replaced.
        let conflict = dir.join(format!("ca.key.{}.tmp", std::process::id()));
        std::fs::write(&conflict, "occupied").unwrap();
        assert!(init_ca(&dir, true).is_err());
        assert_eq!(std::fs::read(&ca.key).unwrap(), old_key);
        assert_eq!(std::fs::read(&ca.cert).unwrap(), old_cert);
        std::fs::remove_file(conflict).unwrap();
        init_ca(&dir, true).unwrap();
        assert_ne!(std::fs::read(&ca.key).unwrap(), old_key);
        assert_ne!(std::fs::read(&ca.cert).unwrap(), old_cert);
    }

    #[test]
    fn host_id_validation() {
        for ok in ["build-server", "win-server-wsl", "a", "node1.lan"] {
            validate_host_id(ok).unwrap();
        }
        for bad in ["", "Build-Server", "-x", "x-", "a_b", "a..b", "with space"] {
            assert!(validate_host_id(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[cfg(unix)]
    #[test]
    fn forced_key_rotation_replaces_permissive_inode() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_owned();
        let path = dir.join("old.key");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_new(&path, "new", true, true).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
    }

    #[tokio::test]
    async fn generated_certs_complete_mtls() {
        use crate::tls::{TlsPaths, client_config, server_config, server_name};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = std::env::temp_dir().join(format!("flanager-keygen-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        init_ca(&dir, false).unwrap();
        assert!(matches!(init_ca(&dir, false), Err(KeygenError::Exists(_))));
        issue_node(&dir, "build-server", &dir, "node", Role::Agent, false).unwrap();
        issue_node(&dir, "workstation", &dir, "client", Role::Client, false).unwrap();

        let server = server_config(&TlsPaths {
            ca_cert: dir.join("ca.crt"),
            cert: dir.join("node.crt"),
            key: dir.join("node.key"),
        })
        .unwrap();
        let client = client_config(&TlsPaths {
            ca_cert: dir.join("ca.crt"),
            cert: dir.join("client.crt"),
            key: dir.join("client.key"),
        })
        .unwrap();
        let (a, b) = tokio::io::duplex(65536);
        let srv = tokio::spawn(async move {
            let mut s = tokio_rustls::TlsAcceptor::from(server)
                .accept(a)
                .await
                .unwrap();
            s.write_all(b"hi").await.unwrap();
            s.flush().await.unwrap();
        });
        let mut c = tokio_rustls::TlsConnector::from(client)
            .connect(server_name("build-server").unwrap(), b)
            .await
            .unwrap();
        let mut buf = [0u8; 2];
        c.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hi");
        srv.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
