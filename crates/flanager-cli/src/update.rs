//! `flanager update`: find releases, update this machine's desktop app or
//! remote agents, and run the privileged install steps.

use std::path::PathBuf;

use clap::Subcommand;
#[cfg(feature = "gui")]
use flanager_proto::config::ClientConfig;
use flanager_update::{TRUSTED_KEYS, apply};

use crate::{EXIT_RUNTIME, Failure};

#[derive(Subcommand, Debug)]
pub enum UpdateCmd {
    /// Show the newest signed release and which agents can take it.
    #[cfg(feature = "gui")]
    Check,
    /// Send the newest release to agents, one at a time, stopping at the first failure.
    #[cfg(feature = "gui")]
    Agents {
        /// Only these hosts (default: every agent that accepts updates).
        #[arg(long)]
        host: Vec<String>,
    },
    /// Verify a staged release and install it (runs elevated).
    #[command(hide = true)]
    Apply {
        #[arg(long)]
        spool: PathBuf,
        /// Install only after this process has exited (Windows).
        #[arg(long)]
        wait_pid: Option<u32>,
    },
    /// Install what `apply` prepared (the detached updater).
    #[cfg(windows)]
    #[command(hide = true)]
    Run {
        #[arg(long)]
        wait_pid: Option<u32>,
    },
    /// Open the desktop app again after an update.
    #[cfg(windows)]
    #[command(hide = true)]
    Relaunch {
        #[arg(last = true)]
        args: Vec<String>,
    },
}

pub fn run(config: Option<PathBuf>, cmd: UpdateCmd) -> Result<(), Failure> {
    #[cfg(not(feature = "gui"))]
    let _ = config;
    match cmd {
        #[cfg(feature = "gui")]
        UpdateCmd::Check => viewer(config, None),
        #[cfg(feature = "gui")]
        UpdateCmd::Agents { host } => viewer(config, Some(host)),
        UpdateCmd::Apply { spool, wait_pid } => {
            #[cfg(target_os = "linux")]
            {
                let _ = wait_pid;
                apply::apply(&spool, TRUSTED_KEYS).map_err(|e| (EXIT_RUNTIME, e))
            }
            #[cfg(windows)]
            {
                apply::apply(&spool, TRUSTED_KEYS, wait_pid).map_err(|e| (EXIT_RUNTIME, e))
            }
        }
        #[cfg(windows)]
        UpdateCmd::Run { wait_pid } => {
            apply::run_staged(TRUSTED_KEYS, wait_pid).map_err(|e| (EXIT_RUNTIME, e))
        }
        #[cfg(windows)]
        UpdateCmd::Relaunch { args } => apply::relaunch(&args).map_err(|e| (EXIT_RUNTIME, e)),
    }
}

/// `update` with a host list, otherwise only report.
#[cfg(feature = "gui")]
fn viewer(config: Option<PathBuf>, update: Option<Vec<String>>) -> Result<(), Failure> {
    use crate::{EXIT_CONFIG, EXIT_TLS};
    use flanager_proto::client::Target;
    use flanager_proto::find::Finder;
    use flanager_update::Version;
    use flanager_update::fetch::Source;
    use flanager_update::push::{Step, cache_dir, update_agent};
    use std::sync::Arc;

    let cfg = match config.or_else(flanager_proto::config::default_path) {
        Some(p) if p.exists() => {
            ClientConfig::load(&p).map_err(|e| (EXIT_CONFIG, e.to_string()))?
        }
        _ => ClientConfig::default(),
    };
    let source = Source::parse(cfg.updates.source.as_deref()).map_err(|e| (EXIT_CONFIG, e))?;
    let current = flanager_update::current_version();
    let release = source.latest(TRUSTED_KEYS).map_err(|e| (EXIT_RUNTIME, e))?;
    let Some(release) = release else {
        println!("no release published at {source}");
        return Ok(());
    };
    println!(
        "newest signed release: {} (this is {current})",
        release.version
    );
    let release = Arc::new(release);

    if let Some(wanted) = &update
        && let Some(unknown) = wanted
            .iter()
            .find(|w| !cfg.hosts.iter().any(|h| h.id == **w))
    {
        return Err((
            EXIT_CONFIG,
            format!("host {unknown:?} is not in flanager.toml"),
        ));
    }
    if cfg.hosts.is_empty() {
        return Ok(());
    }
    let tls = cfg
        .tls
        .as_ref()
        .ok_or((EXIT_CONFIG, "no [tls] section in flanager.toml".to_string()))?;
    let finder = Finder::new(&tls.ca_cert, Finder::default_memory());
    let finder = Arc::new(finder.map_err(|e| (EXIT_TLS, e.to_string()))?);
    let tls = flanager_proto::tls::client_config(tls).map_err(|e| (EXIT_TLS, e.to_string()))?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .map_err(|e| (EXIT_RUNTIME, e.to_string()))?;
    rt.block_on(async {
        let mut ready = Vec::new();
        for h in &cfg.hosts {
            let chosen = update
                .as_ref()
                .is_none_or(|w| w.is_empty() || w.contains(&h.id));
            if !chosen {
                continue;
            }
            let named = update.as_ref().is_some_and(|w| w.contains(&h.id));
            let agent = Target {
                host_id: h.id.clone(),
                endpoints: h.endpoints.clone(),
                tls: tls.clone(),
                client_name: format!("flanager-update/{current}"),
                finder: Some(finder.clone()),
            };
            let (status, ok) = match agent.connect().await {
                Err(e) => (format!("unreachable: {e}"), false),
                Ok(c) => {
                    let v = &c.host_info.agent_version;
                    let newer = Version::parse(v).is_ok_and(|v| release.version > v);
                    match &c.host_info.update {
                        _ if !newer => (format!("{v}, up to date"), false),
                        None => (format!("{v}, too old to update itself"), false),
                        Some(u) => match &u.blocked {
                            Some(why) => (format!("{v}, {why}"), false),
                            None => (format!("{v}, can be updated"), true),
                        },
                    }
                }
            };
            say(&format!("{}: {status}", h.id));
            if ok {
                ready.push(agent);
            } else if named && !status.ends_with("up to date") {
                return Err((EXIT_RUNTIME, format!("{} cannot be updated", h.id)));
            }
        }
        if update.is_none() || ready.is_empty() {
            return Ok(());
        }
        let cache = cache_dir(&release.version).map_err(|e| (EXIT_RUNTIME, e))?;
        for agent in ready {
            let id = agent.host_id.clone();
            let label = id.clone();
            update_agent(&agent, &source, &release, &cache, move |s| match s {
                Step::Installing => println!("{label}: installing"),
                Step::Sending(100) => println!("{label}: package sent"),
                _ => {}
            })
            .await
            .map_err(|e| {
                (
                    EXIT_RUNTIME,
                    crate::probe::printable(&format!(
                        "{id}: {e}. Remaining hosts were not touched"
                    )),
                )
            })?;
            println!("{id}: updated to {}", release.version);
        }
        Ok(())
    })
}

/// Agent-supplied text must not reach the terminal raw.
#[cfg(feature = "gui")]
fn say(text: &str) {
    println!("{}", crate::probe::printable(text));
}
