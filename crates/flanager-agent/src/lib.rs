//! flanager background agent.

use std::net::Ipv4Addr;
use std::sync::Arc;

use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::Notify;
use tracing::{info, warn};

pub mod config;
pub mod restart;
pub mod server;
pub mod service;
pub mod update;

pub use config::{AgentConfig, ConfigError};

use flanager_collect::{CollectorConfig, SystemCollector};
use flanager_proto::find::{self, FleetKeys};

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("TLS setup failed: {0}")]
    Tls(#[from] flanager_proto::tls::TlsError),
    #[error("cannot listen on {addr}: {source}")]
    Bind {
        addr: std::net::SocketAddr,
        source: std::io::Error,
    },
    #[error("{0}")]
    Runtime(String),
}

impl AgentError {
    /// Process exit code: 1 runtime/network, 2 config, 3 TLS.
    pub fn exit_code(&self) -> i32 {
        match self {
            AgentError::Config(_) => 2,
            AgentError::Tls(_) => 3,
            AgentError::Bind { .. } | AgentError::Runtime(_) => 1,
        }
    }
}

/// Run the agent until Ctrl+C, SIGTERM or `stop` is notified.
pub fn run_blocking(cfg: AgentConfig, stop: Option<Arc<Notify>>) -> Result<(), AgentError> {
    run_with_ready(cfg, stop, || {
        #[cfg(target_os = "linux")]
        if let Some(socket) = std::env::var_os("NOTIFY_SOCKET") {
            service::systemd::notify_ready(&socket)
                .map_err(|e| AgentError::Runtime(format!("cannot notify systemd: {e}")))?;
        }
        Ok(())
    })
}

fn run_with_ready(
    cfg: AgentConfig,
    stop: Option<Arc<Notify>>,
    ready: impl FnOnce() -> Result<(), AgentError>,
) -> Result<(), AgentError> {
    // Validate TLS material before spawning anything.
    let tls = flanager_proto::tls::server_config(&cfg.tls)?;
    if let Err(e) = flanager_proto::tls::check_own_cert(&cfg.tls, &cfg.host_id) {
        warn!("clients will reject this agent's certificate: {e}");
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        // Blocking work is rare (kill requests); keep the thread count well
        // below the service's TasksMax.
        .max_blocking_threads(8)
        .thread_name("flanager-agent")
        .enable_all()
        .build()
        .map_err(|e| AgentError::Runtime(format!("cannot start runtime: {e}")))?;
    #[cfg(target_os = "linux")]
    let service = std::env::var_os("NOTIFY_SOCKET").is_some();
    #[cfg(not(target_os = "linux"))]
    let service = stop.is_some();
    rt.block_on(async move {
        let listener = TcpListener::bind(cfg.listen)
            .await
            .map_err(|source| AgentError::Bind {
                addr: cfg.listen,
                source,
            })?;
        let collector = SystemCollector::new(CollectorConfig {
            host_id: cfg.host_id.clone(),
            docker: cfg.docker.clone(),
        });
        let mut core =
            server::AgentCore::start(Box::new(collector), cfg.ring_buffer_secs, cfg.allow_actions);
        core.shared
            .accept_updates(update::Receiver::system(cfg.allow_updates));
        core.shared.report_addresses(cfg.listen);
        core.shared
            .accept_restarts(restart::Restarter::system(&cfg, service));
        if cfg.discoverable {
            // Viewers can still use a fixed address, so this is never fatal.
            let port = cfg.listen.port();
            let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).await;
            match (FleetKeys::load(&cfg.tls.ca_cert), socket) {
                (Ok(keys), Ok(socket)) => {
                    drop(tokio::spawn(find::serve(socket, keys, cfg.host_id.clone())))
                }
                (Err(e), _) => warn!("viewers cannot find this host by its ID: {e}"),
                (_, Err(e)) => warn!(
                    "viewers cannot find this host by its ID: cannot listen on UDP {port}: {e}"
                ),
            }
        }
        info!(
            "flanager agent {} serving {} on {} (actions {})",
            env!("CARGO_PKG_VERSION"),
            cfg.host_id,
            cfg.listen,
            if cfg.allow_actions {
                "enabled"
            } else {
                "disabled"
            }
        );
        let acceptor = tokio_rustls_acceptor(tls);
        ready()?;
        #[cfg(target_os = "linux")]
        if service && service::systemd::unit_outdated(&cfg) {
            // Started by hand or at boot with settings this unit lacks the
            // privileges for.
            info!("setting up the service again: settings that decide about it have changed");
            if let Err(e) = service::launch_restart(&cfg) {
                warn!("some changed settings have no effect yet: {e}");
            }
        }
        let shutdown = shutdown_signal(stop);
        let r = server::serve(listener, acceptor, core.shared.clone(), shutdown).await;
        core.stop();
        r.map_err(|e| AgentError::Runtime(e.to_string()))
    })
}

fn tokio_rustls_acceptor(
    cfg: Arc<flanager_proto::tokio_rustls::rustls::ServerConfig>,
) -> flanager_proto::tokio_rustls::TlsAcceptor {
    flanager_proto::tokio_rustls::TlsAcceptor::from(cfg)
}

async fn shutdown_signal(stop: Option<Arc<Notify>>) {
    let notified = async {
        match stop {
            Some(n) => n.notified().await,
            None => std::future::pending().await,
        }
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term => {}
        _ = notified => {}
    }
}
