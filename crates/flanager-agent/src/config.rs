//! `agent.toml` parsing and validation.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use flanager_collect::DockerEndpoint;
use flanager_proto::tls::TlsPaths;

pub const DEFAULT_RING_SECS: u32 = 1800;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{path}: {message}")]
    Parse { path: PathBuf, message: String },
    #[error("{path}: {message}")]
    Invalid { path: PathBuf, message: String },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    agent: RawAgent,
    tls: RawTls,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAgent {
    host_id: String,
    #[serde(default = "default_listen")]
    listen: String,
    #[serde(default = "default_ring")]
    ring_buffer_secs: u32,
    #[serde(default)]
    allow_actions: bool,
    #[serde(default)]
    full_process_visibility: bool,
    #[serde(default)]
    allow_updates: bool,
    #[serde(default = "default_discoverable")]
    discoverable: bool,
    docker_endpoint: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTls {
    ca_cert: PathBuf,
    server_cert: PathBuf,
    server_key: PathBuf,
}

fn default_listen() -> String {
    format!("0.0.0.0:{}", flanager_proto::DEFAULT_PORT)
}

fn default_ring() -> u32 {
    DEFAULT_RING_SECS
}

fn default_discoverable() -> bool {
    true
}

/// Validated agent configuration with paths resolved against the config
/// file's directory.
#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub path: PathBuf,
    pub host_id: String,
    pub listen: SocketAddr,
    pub ring_buffer_secs: u32,
    pub allow_actions: bool,
    /// Linux service install only: also grant `CAP_DAC_READ_SEARCH`, so
    /// per-process disk I/O and GPU usage of other users' processes is
    /// visible. Off by default because it lets the agent read any file.
    pub full_process_visibility: bool,
    /// Accept newer signed releases from viewers. Only for agents installed
    /// from a package.
    pub allow_updates: bool,
    /// Answer viewers of this fleet that look for this host on the local
    /// network. Always off when `listen` names a single address: viewers need
    /// that one in their configuration anyway.
    pub discoverable: bool,
    pub docker: DockerEndpoint,
    pub tls: TlsPaths,
}

/// Default config location: `C:\ProgramData\flanager\agent.toml` on Windows,
/// `/etc/flanager/agent.toml` elsewhere.
pub fn default_path() -> PathBuf {
    #[cfg(windows)]
    {
        let base = std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
        base.join("flanager").join("agent.toml")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("/etc/flanager/agent.toml")
    }
}

pub fn resolve(base: &Path, p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    }
}

impl AgentConfig {
    /// Whether only programs on this computer can connect.
    pub fn local_only(&self) -> bool {
        self.listen.ip().is_loopback()
    }

    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = flanager_proto::fsutil::read_text(path, flanager_proto::fsutil::MAX_SMALL_FILE)
            .map_err(|source| ConfigError::Read {
                path: path.to_path_buf(),
                source,
            })?;
        Self::parse(&text, path)
    }

    pub fn parse(text: &str, path: &Path) -> Result<Self, ConfigError> {
        let raw: RawConfig = toml::from_str(text).map_err(|e| ConfigError::Parse {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?;
        let invalid = |message: String| ConfigError::Invalid {
            path: path.to_path_buf(),
            message,
        };
        let a = raw.agent;
        if let Err(e) = flanager_proto::tls::validate_host_id(&a.host_id) {
            return Err(invalid(format!(
                "agent.host_id: {e} (it must match the SAN of the agent certificate)"
            )));
        }
        let listen: SocketAddr = a.listen.parse().map_err(|_| {
            invalid(format!(
                "agent.listen {:?} must be an IP:port such as \"0.0.0.0:9420\"",
                a.listen
            ))
        })?;
        if listen.port() == 0 {
            return Err(invalid(format!(
                "agent.listen {:?} needs a fixed port; clients cannot find port 0",
                a.listen
            )));
        }
        if !(60..=86_400).contains(&a.ring_buffer_secs) {
            return Err(invalid(format!(
                "agent.ring_buffer_secs = {} is outside 60..=86400",
                a.ring_buffer_secs
            )));
        }
        let base = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let base = if base.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            base
        };
        Ok(Self {
            path: path.to_path_buf(),
            host_id: a.host_id,
            listen,
            ring_buffer_secs: a.ring_buffer_secs,
            allow_actions: a.allow_actions,
            full_process_visibility: a.full_process_visibility,
            allow_updates: a.allow_updates,
            discoverable: a.discoverable && flanager_proto::find::serves_all_ipv4(listen),
            docker: DockerEndpoint::from_config(a.docker_endpoint.as_deref()),
            tls: TlsPaths {
                ca_cert: resolve(&base, &raw.tls.ca_cert),
                cert: resolve(&base, &raw.tls.server_cert),
                key: resolve(&base, &raw.tls.server_key),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
[agent]
host_id = "build-server"
listen = "0.0.0.0:9420"
ring_buffer_secs = 1800
allow_actions = false
docker_endpoint = "/var/run/docker.sock"

[tls]
ca_cert = "certs/ca.crt"
server_cert = "certs/node.crt"
server_key = "/abs/node.key"
"#;

    #[test]
    fn parses_spec_example() {
        let c = AgentConfig::parse(SAMPLE, Path::new("/etc/flanager/agent.toml")).unwrap();
        assert_eq!(c.host_id, "build-server");
        assert_eq!(c.listen.port(), 9420);
        assert!(!c.allow_actions);
        assert_eq!(
            c.docker,
            DockerEndpoint::Custom("/var/run/docker.sock".into())
        );
        assert_eq!(
            c.tls.ca_cert,
            Path::new("/etc/flanager").join("certs/ca.crt")
        );
        assert!(c.tls.key.ends_with("node.key"));
    }

    #[test]
    fn defaults_and_disabled_docker() {
        let text = r#"
[agent]
host_id = "box"
docker_endpoint = ""
[tls]
ca_cert = "ca.crt"
server_cert = "node.crt"
server_key = "node.key"
"#;
        let c = AgentConfig::parse(text, Path::new("agent.toml")).unwrap();
        assert_eq!(c.listen.to_string(), "0.0.0.0:9420");
        assert_eq!(c.ring_buffer_secs, 1800);
        assert!(c.discoverable && !c.local_only());
        for (setting, local_only) in [
            ("discoverable = false", false),
            ("listen = \"192.0.2.15:9420\"", false),
            ("listen = \"127.0.0.1:9420\"", true),
            ("listen = \"[::1]:9420\"", true),
        ] {
            let text = text.replace("[tls]", &format!("{setting}\n[tls]"));
            let c = AgentConfig::parse(&text, Path::new("a.toml")).unwrap();
            assert!(!c.discoverable, "{setting}");
            assert_eq!(c.local_only(), local_only, "{setting}");
        }
        assert_eq!(c.docker, DockerEndpoint::Disabled);
        assert_eq!(c.tls.ca_cert, Path::new(".").join("ca.crt"));
    }

    #[test]
    fn rejects_bad_values() {
        for (needle, bad) in [
            ("host_id", SAMPLE.replace("build-server", "Bad_Id")),
            ("listen", SAMPLE.replace("0.0.0.0:9420", "nowhere")),
            ("port 0", SAMPLE.replace("0.0.0.0:9420", "0.0.0.0:0")),
            ("...", SAMPLE.replace("build-server", &"a".repeat(300))),
            ("ring_buffer_secs", SAMPLE.replace("1800", "5")),
        ] {
            let err = AgentConfig::parse(&bad, Path::new("a.toml")).unwrap_err();
            assert!(err.to_string().contains(needle), "{err}");
        }
        let unknown = SAMPLE.replace("allow_actions", "allow_actionz");
        assert!(AgentConfig::parse(&unknown, Path::new("a.toml")).is_err());
    }

    #[test]
    fn shipped_example_parses() {
        let text = include_str!("../../../examples/agent.toml");
        let c = AgentConfig::parse(text, Path::new("/etc/flanager/agent.toml")).unwrap();
        assert_eq!(c.host_id, "build-server");
        assert!(!c.allow_actions && !c.full_process_visibility && !c.allow_updates);
        assert_eq!(c.docker, DockerEndpoint::Default);
    }
}
