//! Client side of the protocol: connect over mTLS, handshake, then read and
//! write messages. Used by the desktop UI and `flanager probe`.

use std::sync::Arc;
use std::time::Duration;

use rustls::ClientConfig;
use tokio::io::{ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use crate::codec::{self, CodecError};
use crate::find::Finder;
use crate::msg::{ClientMsg, DEFAULT_PORT, PROTOCOL_VERSION, ServerMsg, UPDATE_CHUNK, UpdateReply};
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
    #[error("{endpoint}: another host has this address: {source}")]
    OtherHost {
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
    #[error("not found on the local network, and none of its known addresses answers")]
    NotFound,
}

impl ConnectError {
    pub fn is_auth(&self) -> bool {
        matches!(self, ConnectError::Auth { .. })
    }

    /// Something of ours answered, so the address was right and this is what
    /// keeps the host from being shown.
    fn is_from_agent(&self) -> bool {
        matches!(
            self,
            ConnectError::Auth { .. }
                | ConnectError::VersionMismatch { .. }
                | ConnectError::Agent { .. }
        )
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
                if tls::is_other_host(&source) {
                    ConnectError::OtherHost {
                        endpoint: ep.clone(),
                        source,
                    }
                } else if tls::is_auth_failure(&source) {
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

/// Try `endpoints` in priority order (LAN first, VPN second) and return the
/// first successful connection. An authentication failure does not end the
/// search, because an address may meanwhile belong to another host, but it is
/// the error to report if nothing else works.
pub async fn connect_any(
    endpoints: &[String],
    host_id: &str,
    config: Arc<ClientConfig>,
    client_name: &str,
) -> Result<Connection, ConnectError> {
    let mut error = ConnectError::NoEndpoints;
    for ep in endpoints {
        match connect_one(ep, host_id, config.clone(), client_name).await {
            Ok(c) => return Ok(c),
            Err(e) => error = worse(error, e),
        }
    }
    Err(error)
}

/// The error worth showing: the first authentication failure, else the last.
fn worse(old: ConnectError, new: ConnectError) -> ConnectError {
    if old.is_auth() { old } else { new }
}

/// Head start of each address over the next when several are tried at once.
const STAGGER: Duration = Duration::from_millis(200);

/// One agent, and every way to reach it.
#[derive(Clone)]
pub struct Target {
    pub host_id: String,
    /// Fixed addresses, tried when the host is not found by its ID.
    pub endpoints: Vec<String>,
    pub tls: Arc<ClientConfig>,
    pub client_name: String,
    /// `None` uses `endpoints` only.
    pub finder: Option<Arc<Finder>>,
}

impl Target {
    /// Connect to the host wherever it is: at the address it answers from on
    /// the local network, at a configured endpoint, or at an address it
    /// reported earlier, for example its VPN address.
    pub async fn connect(&self) -> Result<Connection, ConnectError> {
        let Some(finder) = &self.finder else {
            return connect_any(
                &self.endpoints,
                &self.host_id,
                self.tls.clone(),
                &self.client_name,
            )
            .await;
        };
        let conn = self.search(finder).await?;
        finder.remember(&self.host_id, &conn.host_info.addresses);
        Ok(conn)
    }

    async fn search(&self, finder: &Finder) -> Result<Connection, ConnectError> {
        // Agents answer on the port they serve, so ask on every likely one.
        let mut ports = vec![DEFAULT_PORT];
        for ep in &self.endpoints {
            if let Some(port) = ep.rsplit_once(':').and_then(|(_, p)| p.parse().ok())
                && !ports.contains(&port)
            {
                ports.push(port);
            }
        }
        let mut tried: Vec<String> = Vec::new();
        if let Some(found) = finder.ask(&self.host_id, &ports).await {
            tried.push(found.to_string());
        }
        for ep in &self.endpoints {
            if !tried.contains(ep) {
                tried.push(ep.clone());
            }
        }
        let mut error =
            match connect_any(&tried, &self.host_id, self.tls.clone(), &self.client_name).await {
                Ok(conn) => return Ok(conn),
                Err(ConnectError::NoEndpoints) => ConnectError::NotFound,
                Err(e) => e,
            };

        // Addresses from the last visit, and the ID as a name, which many VPNs
        // and routers resolve. These are guesses: that nobody or somebody else
        // is there says nothing.
        let mut guesses = finder.remembered(&self.host_id);
        guesses.push(format!("{}:{DEFAULT_PORT}", self.host_id));
        guesses.retain(|g| !tried.contains(g));
        let mut trying = JoinSet::new();
        for (guess, delay) in guesses.into_iter().zip(0u32..) {
            let me = self.clone();
            trying.spawn(async move {
                tokio::time::sleep(STAGGER * delay).await;
                connect_one(&guess, &me.host_id, me.tls, &me.client_name).await
            });
        }
        while let Some(result) = trying.join_next().await {
            match result {
                Ok(Ok(conn)) => return Ok(conn),
                Ok(Err(e)) if e.is_from_agent() => error = worse(error, e),
                _ => {}
            }
        }
        Err(error)
    }
}

/// The agent answers a verified package within this time.
const UPDATE_REPLY_TIMEOUT: Duration = Duration::from_secs(60);
/// A package part that cannot be written in this time means a dead link.
const UPDATE_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// Hand a signed release to an agent over a fresh connection and return once
/// its installer is starting. `package` is the asset for the agent's own
/// target. The agent checks everything again, so nothing here is a security
/// decision.
pub async fn push_update(
    conn: &mut Connection,
    manifest: &[u8],
    signature: &str,
    package: &[u8],
    mut progress: impl FnMut(u64),
) -> Result<(), String> {
    async fn send(conn: &mut Connection, msg: ClientMsg) -> Result<(), String> {
        match tokio::time::timeout(UPDATE_WRITE_TIMEOUT, conn.send(&msg)).await {
            Ok(Ok(())) => Ok(()),
            // The agent closes the session after refusing; its reason is
            // still queued for reading.
            Ok(Err(e)) => Err(match reply(conn).await {
                Err(reason) => reason,
                Ok(_) => e.to_string(),
            }),
            Err(_) => Err("the agent stopped reading".into()),
        }
    }
    async fn reply(conn: &mut Connection) -> Result<UpdateReply, String> {
        let next = async {
            loop {
                match conn.recv().await.map_err(|e| e.to_string())? {
                    ServerMsg::Update(r) => return r,
                    ServerMsg::Error { message, .. } => return Err(message),
                    _ => {}
                }
            }
        };
        tokio::time::timeout(UPDATE_REPLY_TIMEOUT, next)
            .await
            .unwrap_or_else(|_| Err("the agent did not answer".into()))
    }

    match &conn.host_info.update {
        None => return Err("this agent is too old to update itself".into()),
        Some(u) => {
            if let Some(why) = &u.blocked {
                return Err(why.clone());
            }
        }
    }
    send(
        conn,
        ClientMsg::UpdateBegin {
            manifest: manifest.to_vec(),
            signature: signature.to_string(),
        },
    )
    .await?;
    match reply(conn).await? {
        UpdateReply::Send { size, .. } if size == package.len() as u64 => {}
        UpdateReply::Send { asset, .. } => {
            return Err(format!("the agent asked for a different package ({asset})"));
        }
        UpdateReply::Installing => return Err("unexpected reply from the agent".into()),
    }
    let mut sent = 0u64;
    for part in package.chunks(UPDATE_CHUNK) {
        send(conn, ClientMsg::UpdateChunk(part.to_vec())).await?;
        sent += part.len() as u64;
        progress(sent);
    }
    send(conn, ClientMsg::UpdateFinish).await?;
    match reply(conn).await? {
        UpdateReply::Installing => Ok(()),
        UpdateReply::Send { .. } => Err("unexpected reply from the agent".into()),
    }
}

/// An agent that has agreed to restart ends the connection within this time,
/// or says that it is still running.
const RESTART_LEAVE: Duration = Duration::from_secs(40);
/// After that it must be back within this time.
const RESTART_RETURN: Duration = Duration::from_secs(60);

/// Have an agent restart with its current configuration file, and return once
/// it is back. An agent that could not start with that file, or that this
/// viewer could not reach afterwards, refuses and keeps running.
pub async fn restart_agent(agent: &Target) -> Result<(), String> {
    let mut conn = agent.connect().await.map_err(|e| e.to_string())?;
    let before = conn
        .host_info
        .restart
        .take()
        .ok_or("this agent is too old to be restarted from here; update it first")?;
    if let Some(why) = before.blocked {
        return Err(why);
    }
    conn.send(&ClientMsg::RestartAgent)
        .await
        .map_err(|e| e.to_string())?;
    let mut agreed = false;
    let ended = async {
        loop {
            match conn.recv().await {
                Ok(ServerMsg::ActionResult { ok: true, .. }) => agreed = true,
                Ok(ServerMsg::ActionResult { message, .. } | ServerMsg::Error { message, .. }) => {
                    return Err(message);
                }
                Ok(_) => {}
                Err(_) if agreed => return Ok(()),
                Err(e) => return Err(e.to_string()),
            }
        }
    };
    tokio::time::timeout(RESTART_LEAVE, ended)
        .await
        .unwrap_or_else(|_| Err("the agent did not restart".into()))?;

    let deadline = tokio::time::Instant::now() + RESTART_RETURN;
    let mut last = "it is still running with its old settings".to_string();
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_secs(1)).await;
        match agent.connect().await {
            Ok(conn) => match conn.host_info.restart {
                Some(now) if now.started_unix_ms == before.started_unix_ms => {}
                _ => return Ok(()),
            },
            Err(e) => last = e.to_string(),
        }
    }
    Err(format!(
        "the agent did not come back within {} seconds: {last}",
        RESTART_RETURN.as_secs()
    ))
}
