//! Viewer side of an agent update: fetch the right package, hand it over,
//! and wait until the agent is back on the new version.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use flanager_proto::client::{Connection, connect_any, push_update};
use flanager_proto::tokio_rustls::rustls::ClientConfig;

use crate::fetch::Source;
use crate::{Component, SignedManifest, Version};

/// Package managers on slow machines take a while; a failed update normally
/// reports back much sooner.
const RETURN_LIMIT: Duration = Duration::from_secs(300);
const RETRY_EVERY: Duration = Duration::from_secs(2);

/// How to reach one agent.
#[derive(Clone)]
pub struct AgentAddress {
    pub host_id: String,
    pub endpoints: Vec<String>,
    pub tls: Arc<ClientConfig>,
    pub client_name: String,
}

impl AgentAddress {
    async fn connect(&self) -> Result<Connection, String> {
        connect_any(
            &self.endpoints,
            &self.host_id,
            self.tls.clone(),
            &self.client_name,
        )
        .await
        .map_err(|e| e.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Connecting,
    /// Percent done.
    Downloading(u8),
    Sending(u8),
    /// The agent accepted the package; waiting for it to come back.
    Installing,
}

pub(crate) fn percent(done: u64, total: u64) -> u8 {
    (done.min(total) * 100 / total.max(1)) as u8
}

/// Downloaded packages of one release, in the user's cache. Contents are
/// verified whenever they are used, so the directory needs no protection.
pub fn cache_dir(version: &Version) -> Result<PathBuf, String> {
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")));
    let updates = base
        .ok_or("cannot find a cache directory for this user")?
        .join("flanager")
        .join("updates");
    let dir = updates.join(version.to_string());
    // Drop packages of other releases; nothing else lives here.
    for old in std::fs::read_dir(&updates).into_iter().flatten().flatten() {
        let name = old.file_name();
        if old.path() != dir && name.to_str().is_some_and(|n| Version::parse(n).is_ok()) {
            let _ = std::fs::remove_dir_all(old.path());
        }
    }
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    Ok(dir)
}

/// Update one agent and confirm the result.
pub async fn update_agent(
    agent: &AgentAddress,
    source: &Source,
    release: &Arc<SignedManifest>,
    cache: &Path,
    step: impl Fn(Step) + Send + Sync + 'static,
) -> Result<(), String> {
    let step = Arc::new(step);
    step(Step::Connecting);
    let conn = agent.connect().await?;
    let support =
        conn.host_info.update.clone().ok_or(
            "this agent is too old to update itself; install the new package by hand once",
        )?;
    if let Some(why) = support.blocked {
        return Err(why);
    }
    // Downloading can outlast the agent's patience with a silent client.
    drop(conn);
    let target = support.target.unwrap_or_default();
    let asset = release
        .asset(Component::Agent, &target)
        .ok_or_else(|| format!("release {} has no {target} package", release.version))?
        .clone();
    let package = {
        let (source, release, cache, step) = (
            source.clone(),
            release.clone(),
            cache.to_owned(),
            step.clone(),
        );
        let total = asset.size;
        tokio::task::spawn_blocking(move || {
            source.download(&release, &asset, &cache, |n| {
                step(Step::Downloading(percent(n, total)))
            })?;
            asset.read_verified(&cache)
        })
        .await
        .map_err(|e| format!("internal error: {e}"))??
    };
    let mut conn = agent.connect().await?;
    let before = conn.host_info.update.clone().and_then(|u| u.last);
    let total = package.len() as u64;
    push_update(
        &mut conn,
        release.raw(),
        release.signature(),
        &package,
        |n| step(Step::Sending(percent(n, total))),
    )
    .await?;
    drop(conn);
    step(Step::Installing);

    let wanted = release.version.to_string();
    let deadline = Instant::now() + RETURN_LIMIT;
    loop {
        tokio::time::sleep(RETRY_EVERY).await;
        // While it restarts, the agent is unreachable; that is expected.
        if let Ok(conn) = agent.connect().await {
            if conn.host_info.agent_version == wanted {
                return Ok(());
            }
            if let Some(last) = conn.host_info.update.and_then(|u| u.last)
                && Some(&last) != before.as_ref()
                && !last.ok
            {
                return Err(last.message);
            }
        }
        if Instant::now() > deadline {
            return Err(format!(
                "the agent did not come back with version {wanted} within {} minutes",
                RETURN_LIMIT.as_secs() / 60
            ));
        }
    }
}

#[test]
fn percentages_stay_in_range() {
    assert_eq!(percent(0, 0), 0);
    assert_eq!(percent(1, 3), 33);
    assert_eq!(percent(5, 3), 100);
}
