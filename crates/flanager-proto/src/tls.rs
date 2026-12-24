//! mTLS configuration helpers (TLS 1.3 only, fleet CA, peer identity in SAN).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustls::crypto::CryptoProvider;

use rustls::server::WebPkiClientVerifier;
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};

#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    #[error("cannot read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{path}: no PEM certificates found")]
    NoCertificates { path: PathBuf },
    #[error("{path}: cannot parse PEM: {message}")]
    Pem { path: PathBuf, message: String },
    #[error("{path}: invalid CA certificate: {message}")]
    BadCa { path: PathBuf, message: String },
    #[error("TLS configuration error: {0}")]
    Config(String),
}

/// Paths of the PEM files one side of a connection needs.
#[derive(Debug, Clone)]
pub struct TlsPaths {
    pub ca_cert: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
}

// The ring backend keeps builds free of cmake/NASM.
#[allow(deprecated)]
pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn read_pem(path: &Path) -> Result<Vec<u8>, TlsError> {
    crate::fsutil::read_bytes(path, crate::fsutil::MAX_SMALL_FILE).map_err(|source| {
        TlsError::Read {
            path: path.to_path_buf(),
            source,
        }
    })
}

pub fn load_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>, TlsError> {
    let pem = read_pem(path)?;
    let certs = CertificateDer::pem_slice_iter(&pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| TlsError::Pem {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?;
    if certs.is_empty() {
        return Err(TlsError::NoCertificates {
            path: path.to_path_buf(),
        });
    }
    Ok(certs)
}

pub fn load_key(path: &Path) -> Result<PrivateKeyDer<'static>, TlsError> {
    let pem = read_pem(path)?;
    PrivateKeyDer::from_pem_slice(&pem).map_err(|e| TlsError::Pem {
        path: path.to_path_buf(),
        message: e.to_string(),
    })
}

pub fn load_roots(path: &Path) -> Result<Arc<RootCertStore>, TlsError> {
    let mut roots = RootCertStore::empty();
    for cert in load_certs(path)? {
        roots.add(cert).map_err(|e| TlsError::BadCa {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?;
    }
    Ok(Arc::new(roots))
}

/// Agent side: present `cert`, require a client certificate issued by `ca_cert`.
pub fn server_config(paths: &TlsPaths) -> Result<Arc<ServerConfig>, TlsError> {
    let roots = load_roots(&paths.ca_cert)?;
    let certs = load_certs(&paths.cert)?;
    let key = load_key(&paths.key)?;
    let provider = provider();
    let verifier = WebPkiClientVerifier::builder_with_provider(roots, provider.clone())
        .build()
        .map_err(|e| TlsError::Config(e.to_string()))?;
    let config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| TlsError::Config(e.to_string()))?
        .with_client_cert_verifier(verifier)
        .with_single_cert(certs, key)
        .map_err(|e| TlsError::Config(format!("{}: {e}", paths.key.display())))?;
    Ok(Arc::new(config))
}

/// Check the agent's own certificate the way clients will: issued by
/// `ca_cert`, valid now, and naming `host_id`. A failure is not fatal (the
/// clock may be off at boot), but clients would reject every connection, so
/// the caller should say why.
pub fn check_own_cert(paths: &TlsPaths, host_id: &str) -> Result<(), String> {
    let roots = load_roots(&paths.ca_cert).map_err(|e| e.to_string())?;
    let certs = load_certs(&paths.cert).map_err(|e| e.to_string())?;
    use rustls::client::danger::ServerCertVerifier;
    let verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(roots, provider())
        .build()
        .map_err(|e| e.to_string())?;
    let name = server_name(host_id).map_err(|e| e.to_string())?;
    verifier
        .verify_server_cert(
            &certs[0],
            &certs[1..],
            &name,
            &[],
            rustls_pki_types::UnixTime::now(),
        )
        .map(|_| ())
        .map_err(|e| format!("{}: {e}", paths.cert.display()))
}

/// Whether an agent with these files would accept a client that shows `certs`.
pub fn check_client(paths: &TlsPaths, certs: &[CertificateDer<'_>]) -> Result<(), String> {
    let roots = load_roots(&paths.ca_cert).map_err(|e| e.to_string())?;
    let verifier = WebPkiClientVerifier::builder_with_provider(roots, provider())
        .build()
        .map_err(|e| e.to_string())?;
    let (own, chain) = certs.split_first().ok_or("no client certificate")?;
    verifier
        .verify_client_cert(own, chain, rustls_pki_types::UnixTime::now())
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Client side: verify the agent against `ca_cert` (name = host ID in SAN),
/// present `cert` for client authentication.
pub fn client_config(paths: &TlsPaths) -> Result<Arc<ClientConfig>, TlsError> {
    let roots = load_roots(&paths.ca_cert)?;
    let certs = load_certs(&paths.cert)?;
    let key = load_key(&paths.key)?;
    let config = ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| TlsError::Config(e.to_string()))?
        .with_root_certificates(roots)
        .with_client_auth_cert(certs, key)
        .map_err(|e| TlsError::Config(format!("{}: {e}", paths.key.display())))?;
    Ok(Arc::new(config))
}

/// Host IDs double as certificate SANs, so they must be lowercase DNS names:
/// labels of `a-z`, `0-9` and `-`, separated by dots.
pub fn validate_host_id(name: &str) -> Result<(), String> {
    let bad = || {
        let shown: String = name.chars().take(64).collect();
        let more = if shown.len() < name.len() { "..." } else { "" };
        format!(
            "invalid host id {shown:?}{more}: use lowercase letters, digits, '-' and '.', like a DNS name"
        )
    };
    if name.is_empty() || name.len() > 253 {
        return Err(bad());
    }
    for label in name.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(bad());
        }
    }
    Ok(())
}

/// Server name used to verify an agent: its logical host ID.
pub fn server_name(host_id: &str) -> Result<rustls_pki_types::ServerName<'static>, TlsError> {
    rustls_pki_types::ServerName::try_from(host_id.to_string())
        .map_err(|e| TlsError::Config(format!("host id {host_id:?} is not a valid DNS name: {e}")))
}

/// True when an I/O error from a TLS handshake means the certificates were
/// rejected (by either side), as opposed to a network failure.
pub fn is_auth_failure(err: &std::io::Error) -> bool {
    use rustls::AlertDescription as A;
    let Some(inner) = err.get_ref() else {
        return false;
    };
    let Some(tls) = inner.downcast_ref::<rustls::Error>() else {
        return false;
    };
    match tls {
        rustls::Error::InvalidCertificate(_) | rustls::Error::NoCertificatesPresented => true,
        rustls::Error::AlertReceived(alert) => matches!(
            alert,
            A::BadCertificate
                | A::UnsupportedCertificate
                | A::CertificateRevoked
                | A::CertificateExpired
                | A::CertificateUnknown
                | A::UnknownCA
                | A::AccessDenied
                | A::CertificateRequired
                | A::DecryptError
        ),
        _ => false,
    }
}

/// True when the peer is a genuine member of the fleet, but not the host that
/// was expected at this address.
pub fn is_other_host(err: &std::io::Error) -> bool {
    use rustls::CertificateError as C;
    matches!(
        err.get_ref().and_then(|e| e.downcast_ref()),
        Some(rustls::Error::InvalidCertificate(
            C::NotValidForName | C::NotValidForNameContext { .. }
        ))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    struct Pki {
        dir: PathBuf,
    }

    fn make_ca(dir: &Path, stem: &str) -> (rcgen::CertificateParams, rcgen::KeyPair) {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, format!("{stem} CA"));
        params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::CrlSign,
        ];
        let cert = params.self_signed(&key).unwrap();
        std::fs::write(dir.join(format!("{stem}.crt")), cert.pem()).unwrap();
        (params, key)
    }

    fn make_leaf(dir: &Path, name: &str, ca: &(rcgen::CertificateParams, rcgen::KeyPair)) {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let mut params = rcgen::CertificateParams::new(vec![name.to_string()]).unwrap();
        params.extended_key_usages = vec![
            rcgen::ExtendedKeyUsagePurpose::ServerAuth,
            rcgen::ExtendedKeyUsagePurpose::ClientAuth,
        ];
        let issuer = rcgen::Issuer::from_params(&ca.0, &ca.1);
        let cert = params.signed_by(&key, &issuer).unwrap();
        std::fs::write(dir.join(format!("{name}.crt")), cert.pem()).unwrap();
        std::fs::write(dir.join(format!("{name}.key")), key.serialize_pem()).unwrap();
    }

    fn pki(tag: &str) -> Pki {
        let dir =
            std::env::temp_dir().join(format!("flanager-tls-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ca = make_ca(&dir, "ca");
        make_leaf(&dir, "agent-1", &ca);
        make_leaf(&dir, "client", &ca);
        let rogue = make_ca(&dir, "rogue");
        make_leaf(&dir, "intruder", &rogue);
        Pki { dir }
    }

    impl Pki {
        fn paths(&self, ca: &str, leaf: &str) -> TlsPaths {
            TlsPaths {
                ca_cert: self.dir.join(format!("{ca}.crt")),
                cert: self.dir.join(format!("{leaf}.crt")),
                key: self.dir.join(format!("{leaf}.key")),
            }
        }
    }

    impl Drop for Pki {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    async fn handshake(
        server: Arc<ServerConfig>,
        client: Arc<ClientConfig>,
        name: &str,
    ) -> (Result<(), std::io::Error>, Result<(), std::io::Error>) {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let acceptor = TlsAcceptor::from(server);
        let connector = TlsConnector::from(client);
        let sn = server_name(name).unwrap();
        let srv = tokio::spawn(async move {
            let mut s = acceptor.accept(a).await?;
            s.write_all(b"ok").await?;
            s.flush().await?;
            Ok::<_, std::io::Error>(())
        });
        let cli = async move {
            let mut c = connector.connect(sn, b).await?;
            let mut buf = [0u8; 2];
            c.read_exact(&mut buf).await?;
            assert_eq!(&buf, b"ok");
            Ok::<_, std::io::Error>(())
        }
        .await;
        (srv.await.unwrap(), cli)
    }

    #[tokio::test]
    async fn mutual_tls_succeeds_with_fleet_ca() {
        let p = pki("ok");
        let server = server_config(&p.paths("ca", "agent-1")).unwrap();
        let client = client_config(&p.paths("ca", "client")).unwrap();
        let (s, c) = handshake(server, client, "agent-1").await;
        s.unwrap();
        c.unwrap();
    }

    #[tokio::test]
    async fn rejects_client_from_other_ca() {
        let p = pki("rogue");
        let server = server_config(&p.paths("ca", "agent-1")).unwrap();
        // Trusts the real CA (so it accepts the server) but presents a rogue leaf.
        let client = client_config(&TlsPaths {
            ca_cert: p.dir.join("ca.crt"),
            cert: p.dir.join("intruder.crt"),
            key: p.dir.join("intruder.key"),
        })
        .unwrap();
        let (s, c) = handshake(server, client, "agent-1").await;
        let s = s.unwrap_err();
        assert!(is_auth_failure(&s), "server error: {s:?}");
        assert!(c.is_err());
    }

    #[tokio::test]
    async fn rejects_wrong_host_id() {
        let p = pki("name");
        let server = server_config(&p.paths("ca", "agent-1")).unwrap();
        let client = client_config(&p.paths("ca", "client")).unwrap();
        let (_s, c) = handshake(server, client, "some-other-host").await;
        let c = c.unwrap_err();
        assert!(is_auth_failure(&c), "client error: {c:?}");
        assert!(is_other_host(&c), "client error: {c:?}");
    }

    #[test]
    fn own_certificate_is_checked_like_a_client_would() {
        let p = pki("own");
        check_own_cert(&p.paths("ca", "agent-1"), "agent-1").unwrap();
        let wrong_name = check_own_cert(&p.paths("ca", "agent-1"), "agent-2").unwrap_err();
        assert!(wrong_name.contains("agent-1.crt"), "{wrong_name}");
        assert!(check_own_cert(&p.paths("ca", "intruder"), "intruder").is_err());
        let viewer = load_certs(&p.dir.join("client.crt")).unwrap();
        check_client(&p.paths("ca", "agent-1"), &viewer).unwrap();
        assert!(check_client(&p.paths("rogue", "agent-1"), &viewer).is_err());
        assert!(check_client(&p.paths("ca", "agent-1"), &[]).is_err());
    }

    #[test]
    fn missing_file_is_reported() {
        let err = load_certs(Path::new("definitely/not/here.crt")).unwrap_err();
        assert!(matches!(err, TlsError::Read { .. }));
    }
}
