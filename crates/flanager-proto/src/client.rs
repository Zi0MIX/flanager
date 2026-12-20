//! Client side of the protocol: connect over mTLS, handshake, then read and
//! write messages. Used by the desktop UI and `flanager probe`.

use std::sync::Arc;
use std::time::Duration;

use rustls::ClientConfig;
use tokio::io::{ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use crate::codec::{self, CodecError};
use crate::msg::{ClientMsg, PROTOCOL_VERSION, ServerMsg};
use crate::tls;
use crate::types::HostStaticInfo;

/// TCP connect timeout per endpoint (1.5 s, then next endpoint).
pub const CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);
/// Upper bound for the TLS handshake plus `Hello`/`Welcome` exchange.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("{endpoint}: connection timed out")]
    Timeout { endpoint: String },
    #[error("{endpoint}: {source}")]
    Io {
        endpoint: String,
        source: std::io::Error,
    },
    #[error("{endpoint}: authentication failed: {source}")]
    Auth {
        endpoint: String,
        source: std::io::Error,
    },
    #[error("{endpoint}: agent speaks protocol {agent}, this client speaks {PROTOCOL_VERSION}")]
    VersionMismatch { endpoint: String, agent: u16 },
    #[error("{endpoint}: agent error {code}: {message}")]
    Agent {
        endpoint: String,
        code: u16,
        message: String,
    },
    #[error("{endpoint}: protocol error: {source}")]
    Codec {
        endpoint: String,
        source: CodecError,
    },
    #[error("{endpoint}: unexpected first message from agent")]
    Unexpected { endpoint: String },
    #[error("{0}")]
    Tls(#[from] tls::TlsError),
    #[error("no endpoints configured")]
    NoEndpoints,
}

impl ConnectError {
    pub fn is_auth(&self) -> bool {
        matches!(self, ConnectError::Auth { .. })
    }
}

pub type Reader = ReadHalf<TlsStream<TcpStream>>;
pub type Writer = WriteHalf<TlsStream<TcpStream>>;

/// An established, handshaken agent connection.
pub struct Connection {
    pub endpoint: String,
    pub host_info: HostStaticInfo,
    pub allow_actions: bool,
    pub reader: Reader,
    pub writer: Writer,
}

impl Connection {
    pub async fn send(&mut self, msg: &ClientMsg) -> Result<(), CodecError> {
        codec::write_client(&mut self.writer, msg).await
    }

    pub async fn recv(&mut self) -> Result<ServerMsg, CodecError> {
        codec::read_server(&mut self.reader).await
    }
}

/// Connect to one endpoint, verify the agent's certificate names `host_id`,
/// and complete `Hello` / `Welcome`.
pub async fn connect_one(
    endpoint: &str,
    host_id: &str,
    config: Arc<ClientConfig>,
    client_name: &str,
) -> Result<Connection, ConnectError> {
    let ep = endpoint.to_string();
    let tcp = match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(endpoint)).await {
        Err(_) => return Err(ConnectError::Timeout { endpoint: ep }),
        Ok(Err(source)) => {
            return Err(ConnectError::Io {
                endpoint: ep,
                source,
            });
        }
        Ok(Ok(s)) => s,
    };
    let _ = tcp.set_nodelay(true);
    let name = tls::server_name(host_id)?;
    let handshake = async {
        let stream = TlsConnector::from(config)
            .connect(name, tcp)
            .await
            .map_err(|source| {
                if tls::is_auth_failure(&source) {
                    ConnectError::Auth {
                        endpoint: ep.clone(),
                        source,
                    }
                } else {
                    ConnectError::Io {
                        endpoint: ep.clone(),
                        source,
                    }
                }
            })?;
        let (mut reader, mut writer) = tokio::io::split(stream);
        let codec_err = |source: CodecError| {
            // A rejected client certificate often surfaces only on first read.
            if let CodecError::Io(io) = &source
                && tls::is_auth_failure(io)
            {
                return ConnectError::Auth {
                    endpoint: ep.clone(),
                    source: std::io::Error::new(io.kind(), io.to_string()),
                };
            }
            ConnectError::Codec {
                endpoint: ep.clone(),
                source,
            }
        };
        codec::write_client(
            &mut writer,
            &ClientMsg::Hello {
                protocol_version: PROTOCOL_VERSION,
                client_name: client_name.to_string(),
            },
        )
        .await
        .map_err(codec_err)?;
        let first: ServerMsg = codec::read_server(&mut reader).await.map_err(codec_err)?;
        match first {
            ServerMsg::Welcome {
                protocol_version,
                host_info,
                allow_actions,
            } => {
                if protocol_version != PROTOCOL_VERSION {
                    return Err(ConnectError::VersionMismatch {
                        endpoint: ep.clone(),
                        agent: protocol_version,
                    });
                }
                // The certificate proves the DNS name. Also require the agent
                // configuration to name that host before exposing actions.
                if host_info.host_id != host_id {
                    return Err(ConnectError::Auth {
                        endpoint: ep.clone(),
                        source: std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!(
                                "expected host {host_id}, agent announced {:?}",
                                host_info.host_id
                            ),
                        ),
                    });
                }
                Ok(Connection {
                    endpoint: ep.clone(),
                    host_info,
                    allow_actions,
                    reader,
                    writer,
                })
            }
            ServerMsg::Error { code, message } => Err(ConnectError::Agent {
                endpoint: ep.clone(),
                code,
                message,
            }),
            _ => Err(ConnectError::Unexpected {
                endpoint: ep.clone(),
            }),
        }
    };
    match tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake).await {
        Ok(r) => r,
        Err(_) => Err(ConnectError::Timeout {
            endpoint: endpoint.to_string(),
        }),
    }
}

/// Try `endpoints` in priority order (LAN first, Tailscale second) and return
/// the first successful connection. An authentication failure is returned
/// immediately: a different route will not fix a certificate problem.
pub async fn connect_any(
    endpoints: &[String],
    host_id: &str,
    config: Arc<ClientConfig>,
    client_name: &str,
) -> Result<Connection, ConnectError> {
    let mut last = ConnectError::NoEndpoints;
    for ep in endpoints {
        match connect_one(ep, host_id, config.clone(), client_name).await {
            Ok(c) => return Ok(c),
            Err(e) if e.is_auth() => return Err(e),
            Err(e) => last = e,
        }
    }
    Err(last)
}
