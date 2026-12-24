//! Restarts the agent for a viewer, so that changed settings take effect on a
//! machine nobody has at hand.
//!
//! A restart that fails would leave that machine unmonitored, so the agent
//! checks the new configuration while it still runs with the old one. It
//! refuses what it could not start with, and what would keep the viewer that
//! asks from connecting again.
//!
//! The restart itself is `flanager restart`, which sets the service up anew:
//! some settings decide about its privileges and the firewall. On Linux the
//! agent may not do that and asks a root helper, as for updates.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use flanager_proto::tls::{self, TlsError};
use flanager_proto::tokio_rustls::rustls::pki_types::CertificateDer;
use flanager_proto::{AgentRestart, find};

use crate::AgentConfig;

/// Starts the restart and returns; the agent is stopped from outside.
pub type Launch = Arc<dyn Fn(&AgentConfig) -> Result<(), String> + Send + Sync>;

/// The connection a request came over.
#[derive(Debug, Clone, Default)]
pub struct Viewer {
    /// The address of this machine it reached.
    pub reached: Option<SocketAddr>,
    pub certs: Vec<CertificateDer<'static>>,
}

pub struct Restarter {
    pub config: PathBuf,
    pub host_id: String,
    pub started_unix_ms: u64,
    pub blocked: Option<String>,
    pub launch: Launch,
}

impl Restarter {
    /// `service`: this process was started by the service manager.
    pub fn system(cfg: &AgentConfig, service: bool) -> Self {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        Self {
            config: cfg.path.clone(),
            host_id: cfg.host_id.clone(),
            started_unix_ms: now.map_or(0, |d| d.as_millis() as u64),
            blocked: if service {
                crate::service::restart_blocked()
            } else {
                Some("this agent was started by hand, not as a service; restart it there".into())
            },
            launch: Arc::new(crate::service::launch_restart),
        }
    }

    pub fn describe(&self) -> AgentRestart {
        AgentRestart {
            started_unix_ms: self.started_unix_ms,
            blocked: self.blocked.clone(),
        }
    }

    /// Check the configuration file as it is now and restart with it.
    pub fn request(&self, viewer: &Viewer) -> Result<(), String> {
        if let Some(why) = &self.blocked {
            return Err(why.clone());
        }
        let new = AgentConfig::load(&self.config).map_err(|e| e.to_string())?;
        match tls::server_config(&new.tls) {
            // A key only root can read is normal after it was replaced. The
            // helper checks it, and corrects this, before it stops anything.
            Err(TlsError::Read { path, source })
                if path == new.tls.key && source.kind() == std::io::ErrorKind::PermissionDenied => {
            }
            r => drop(r.map_err(|e| format!("TLS files unusable: {e}"))?),
        }
        tls::check_own_cert(&new.tls, &new.host_id)
            .map_err(|e| format!("agent certificate is unusable: {e}"))?;
        if let Some(what) = self.cuts_off(&new, viewer) {
            return Err(format!(
                "{what}, so this viewer could not connect again. To apply it anyway, run `flanager-agent restart` on that machine"
            ));
        }
        (self.launch)(&new)
    }

    fn cuts_off(&self, new: &AgentConfig, viewer: &Viewer) -> Option<String> {
        if new.host_id != self.host_id {
            return Some(format!("host_id changes to {:?}", new.host_id));
        }
        if !viewer.reached.is_some_and(|at| serves(new.listen, at)) {
            return Some(format!("listen is {:?}", new.listen.to_string()));
        }
        let e = tls::check_client(&new.tls, &viewer.certs).err()?;
        Some(format!("ca_cert does not match its certificate ({e})"))
    }
}

/// Whether a listener on `listen` accepts connections to the address `at`.
fn serves(listen: SocketAddr, at: SocketAddr) -> bool {
    let ip = at.ip().to_canonical();
    listen.port() == at.port()
        && (listen.ip().to_canonical() == ip
            || if ip.is_ipv4() {
                find::serves_all_ipv4(listen)
            } else {
                listen.is_ipv6() && listen.ip().is_unspecified()
            })
}

#[test]
fn a_listener_serves_its_own_addresses_only() {
    let serves = |listen: &str, at: &str| serves(listen.parse().unwrap(), at.parse().unwrap());
    assert!(serves("0.0.0.0:9420", "192.0.2.15:9420"));
    assert!(serves("192.0.2.15:9420", "[::ffff:192.0.2.15]:9420"));
    assert!(serves("[::]:9420", "[2001:db8::1]:9420"));
    assert!(serves("127.0.0.1:9420", "127.0.0.1:9420"));
    assert!(!serves("127.0.0.1:9420", "192.0.2.15:9420"));
    assert!(!serves("0.0.0.0:9421", "192.0.2.15:9420"));
    assert!(!serves("0.0.0.0:9420", "[2001:db8::1]:9420"));
}
