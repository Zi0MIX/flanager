//! Client configuration (`flanager.toml`): UI settings, client TLS files and
//! the fleet host list.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::msg::DEFAULT_PORT;
use crate::tls::TlsPaths;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    #[default]
    Dark,
    Light,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UiConfig {
    pub refresh_detail_ms: u32,
    pub history_window_secs: u32,
    pub theme: Theme,
    pub show_local_host: bool,
    pub local_display_name: Option<String>,
    /// Upper bound on redraws per second while the window is being used.
    pub max_fps: u32,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            refresh_detail_ms: 1000,
            history_window_secs: 1800,
            theme: Theme::Dark,
            show_local_host: true,
            local_display_name: None,
            max_fps: 60,
        }
    }
}

/// `[updates]`: how the desktop app looks for new releases.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct UpdatesConfig {
    /// Look for a new release at startup and once a day. Installing always
    /// needs a click.
    pub check: bool,
    /// An `https://` address or a directory to use instead of the official
    /// GitHub releases. Releases must carry the official signature either way.
    pub source: Option<String>,
}

impl Default for UpdatesConfig {
    fn default() -> Self {
        Self {
            check: true,
            source: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct HostEntry {
    pub id: String,
    pub display: String,
    pub tags: Vec<String>,
    /// `host:port` in priority order, tried when the host is not found by its
    /// ID. Optional.
    pub endpoints: Vec<String>,
    /// Host IDs of in-guest agents (e.g. WSL2 distros) linked to this host.
    pub linked_guests: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ClientConfig {
    pub path: Option<PathBuf>,
    pub ui: UiConfig,
    pub updates: UpdatesConfig,
    pub tls: Option<TlsPaths>,
    pub hosts: Vec<HostEntry>,
    /// Non-fatal problems worth showing to the user.
    pub warnings: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    #[serde(default)]
    ui: RawUi,
    #[serde(default)]
    updates: UpdatesConfig,
    tls: Option<RawTls>,
    #[serde(default)]
    hosts: Vec<RawHost>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawUi {
    refresh_detail_ms: Option<u32>,
    history_window_secs: Option<u32>,
    theme: Option<Theme>,
    show_local_host: Option<bool>,
    local_display_name: Option<String>,
    max_fps: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTls {
    ca_cert: PathBuf,
    client_cert: PathBuf,
    client_key: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHost {
    id: String,
    display: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    endpoints: Vec<String>,
    #[serde(default)]
    linked_guests: Vec<String>,
}

/// `%APPDATA%\flanager\flanager.toml` on Windows,
/// `$XDG_CONFIG_HOME/flanager/flanager.toml` (or `~/.config/...`) elsewhere.
pub fn default_path() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("flanager").join("flanager.toml"))
    }
    #[cfg(not(windows))]
    {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
        Some(base.join("flanager").join("flanager.toml"))
    }
}

/// This user's cache directory for flanager.
pub fn cache_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")));
    Some(base?.join("flanager"))
}

/// Append the default port when an endpoint has none.
pub fn normalize_endpoint(ep: &str) -> String {
    endpoint_with_port(ep, DEFAULT_PORT)
}

/// Use the inventory port only when the endpoint has no explicit port.
pub fn endpoint_with_port(ep: &str, default_port: u16) -> String {
    let ep = ep.trim();
    if ep.parse::<std::net::SocketAddr>().is_ok() {
        return ep.to_string();
    }
    // Bracketed IPv6 without port, or a bare IPv6 address.
    if ep.starts_with('[') && ep.ends_with(']') {
        return format!("{ep}:{default_port}");
    }
    if ep.parse::<std::net::Ipv6Addr>().is_ok() {
        return format!("[{ep}]:{default_port}");
    }
    match ep.rsplit_once(':') {
        Some((_, port)) if port.parse::<u16>().is_ok() => ep.to_string(),
        _ => format!("{ep}:{default_port}"),
    }
}

impl ClientConfig {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text =
            crate::fsutil::read_text(path, crate::fsutil::MAX_SMALL_FILE).map_err(|source| {
                ConfigError::Read {
                    path: path.to_path_buf(),
                    source,
                }
            })?;
        Self::parse(&text, path)
    }

    pub fn parse(text: &str, path: &Path) -> Result<Self, ConfigError> {
        let raw: Raw = toml::from_str(text).map_err(|e| ConfigError::Parse {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?;
        let invalid = |message: String| ConfigError::Invalid {
            path: path.to_path_buf(),
            message,
        };
        let base = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        };
        let resolve = |p: &Path| {
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                base.join(p)
            }
        };

        let d = UiConfig::default();
        let refresh = raw.ui.refresh_detail_ms.unwrap_or(d.refresh_detail_ms);
        if !(250..=5000).contains(&refresh) {
            return Err(invalid(format!(
                "ui.refresh_detail_ms = {refresh} is outside 250..=5000"
            )));
        }
        let history = raw.ui.history_window_secs.unwrap_or(d.history_window_secs);
        if !(60..=86_400).contains(&history) {
            return Err(invalid(format!(
                "ui.history_window_secs = {history} is outside 60..=86400"
            )));
        }
        let max_fps = raw.ui.max_fps.unwrap_or(d.max_fps);
        if !(10..=240).contains(&max_fps) {
            return Err(invalid(format!(
                "ui.max_fps = {max_fps} is outside 10..=240"
            )));
        }
        let ui = UiConfig {
            max_fps,
            refresh_detail_ms: refresh,
            history_window_secs: history,
            theme: raw.ui.theme.unwrap_or_default(),
            show_local_host: raw.ui.show_local_host.unwrap_or(true),
            local_display_name: raw.ui.local_display_name.filter(|s| !s.trim().is_empty()),
        };

        let tls = raw.tls.map(|t| TlsPaths {
            ca_cert: resolve(&t.ca_cert),
            cert: resolve(&t.client_cert),
            key: resolve(&t.client_key),
        });

        let mut warnings = Vec::new();
        let mut hosts: Vec<HostEntry> = Vec::new();
        for h in raw.hosts {
            crate::tls::validate_host_id(&h.id).map_err(|e| invalid(format!("[[hosts]] {e}")))?;
            if hosts.iter().any(|x| x.id == h.id) {
                return Err(invalid(format!(
                    "[[hosts]] id {:?} appears more than once",
                    h.id
                )));
            }
            hosts.push(HostEntry {
                display: h
                    .display
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| h.id.clone()),
                id: h.id,
                tags: h.tags.into_iter().map(|t| t.to_lowercase()).collect(),
                endpoints: h.endpoints.iter().map(|e| normalize_endpoint(e)).collect(),
                linked_guests: h.linked_guests,
            });
        }
        for h in &hosts {
            for g in &h.linked_guests {
                if !hosts.iter().any(|x| &x.id == g) {
                    warnings.push(format!(
                        "host {:?} links guest {g:?}, which is not in [[hosts]]",
                        h.id
                    ));
                }
            }
        }
        if tls.is_none() && !hosts.is_empty() {
            warnings.push(
                "no [tls] section: remote hosts cannot be reached until client certificates are configured".into(),
            );
        }

        Ok(Self {
            path: Some(path.to_path_buf()),
            ui,
            updates: raw.updates,
            tls,
            hosts,
            warnings,
        })
    }

    /// All tags used by hosts, sorted and deduplicated.
    pub fn all_tags(&self) -> Vec<String> {
        let mut t: Vec<String> = self
            .hosts
            .iter()
            .flat_map(|h| h.tags.iter().cloned())
            .collect();
        t.sort();
        t.dedup();
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC: &str = r#"
[ui]
refresh_detail_ms = 1000       # 250..5000
history_window_secs = 1800     # 30 minutes
theme = "dark"                 # "dark" | "light"
show_local_host = true
local_display_name = "Workstation"

[tls]
ca_cert = "certs/ca.crt"
client_cert = "certs/client.crt"
client_key = "certs/client.key"

[[hosts]]
id = "build-server"
display = "Build-Server"
tags = ["executor", "linux"]
endpoints = ["192.0.2.15:9420", "100.64.0.15:9420"]

[[hosts]]
id = "win-server"
display = "Win-Server"
tags = ["executor", "windows"]
endpoints = ["192.0.2.92:9420", "100.64.0.92"]
linked_guests = ["win-server-wsl"]
"#;

    #[test]
    fn parses_spec_example() {
        let c = ClientConfig::parse(SPEC, Path::new("/home/me/.config/flanager/flanager.toml"))
            .unwrap();
        assert_eq!(c.ui.local_display_name.as_deref(), Some("Workstation"));
        assert_eq!(c.ui.theme, Theme::Dark);
        assert_eq!(c.hosts.len(), 2);
        assert_eq!(
            c.hosts[0].endpoints,
            vec!["192.0.2.15:9420", "100.64.0.15:9420"]
        );
        assert_eq!(
            c.hosts[1].endpoints[1], "100.64.0.92:9420",
            "default port added"
        );
        assert!(c.tls.as_ref().unwrap().ca_cert.ends_with("certs/ca.crt"));
        assert_eq!(c.all_tags(), vec!["executor", "linux", "windows"]);
        let by_id = ClientConfig::parse("[[hosts]]\nid = \"a\"\n", Path::new("f.toml")).unwrap();
        assert!(by_id.hosts[0].endpoints.is_empty());
        assert_eq!(c.warnings.len(), 1, "{:?}", c.warnings); // unknown linked guest
    }

    #[test]
    fn empty_config_is_valid() {
        let c = ClientConfig::parse("", Path::new("f.toml")).unwrap();
        assert!(c.hosts.is_empty());
        assert_eq!(c.ui, UiConfig::default());
        assert!(c.updates.check && c.updates.source.is_none());
        let off = ClientConfig::parse("[updates]\ncheck = false\n", Path::new("f.toml")).unwrap();
        assert!(!off.updates.check);
    }

    #[test]
    fn rejects_invalid() {
        let dup = "[[hosts]]\nid=\"a\"\n[[hosts]]\nid=\"a\"\n";
        assert!(ClientConfig::parse(dup, Path::new("f.toml")).is_err());
        let bad_refresh = "[ui]\nrefresh_detail_ms = 10\n";
        assert!(ClientConfig::parse(bad_refresh, Path::new("f.toml")).is_err());
        for fps in ["0", "9", "241"] {
            let bad_fps = format!("[ui]\nmax_fps = {fps}\n");
            assert!(
                ClientConfig::parse(&bad_fps, Path::new("f.toml")).is_err(),
                "{fps}"
            );
        }
        let ok_fps = ClientConfig::parse("[ui]\nmax_fps = 144\n", Path::new("f.toml")).unwrap();
        assert_eq!(ok_fps.ui.max_fps, 144);
        let bad_id = "[[hosts]]\nid=\"Bad_Id\"\n";
        assert!(ClientConfig::parse(bad_id, Path::new("f.toml")).is_err());
    }

    #[test]
    fn endpoint_normalization() {
        assert_eq!(normalize_endpoint("10.0.0.1"), "10.0.0.1:9420");
        assert_eq!(normalize_endpoint("10.0.0.1:1"), "10.0.0.1:1");
        assert_eq!(normalize_endpoint("box.lan"), "box.lan:9420");
        assert_eq!(normalize_endpoint("box.lan:9000"), "box.lan:9000");
        assert_eq!(normalize_endpoint("fe80::1"), "[fe80::1]:9420");
        assert_eq!(normalize_endpoint("[fe80::1]:5"), "[fe80::1]:5");
    }

    #[test]
    fn shipped_example_parses() {
        let text = include_str!("../../../examples/flanager.toml");
        let c = ClientConfig::parse(text, Path::new("flanager.toml")).unwrap();
        assert!(c.warnings.is_empty(), "{:?}", c.warnings);
        assert_eq!(c.hosts.len(), 3);
        assert!(c.hosts[0].endpoints.is_empty());
        assert!(c.tls.is_some());
    }
}
