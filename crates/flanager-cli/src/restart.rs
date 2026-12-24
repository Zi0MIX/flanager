//! `flanager restart`: have an agent, here or on another machine, start again
//! with its current settings.

use std::path::PathBuf;

use clap::Args;

use crate::probe::Access;
use crate::{EXIT_CONFIG, EXIT_RUNTIME, Failure};

#[derive(Args, Debug)]
pub struct RestartArgs {
    /// Restart the agent on this host over its viewer connection (default: the
    /// agent service on this machine, which needs administrator rights).
    #[arg(long)]
    host: Option<String>,
    #[command(flatten)]
    access: Access,
}

pub fn run(config: Option<PathBuf>, args: RestartArgs) -> Result<(), Failure> {
    let Some(host) = args.host else {
        if args.access.given() {
            return Err((EXIT_CONFIG, "these options need --host".into()));
        }
        return flanager_agent::service::restart()
            .map_err(|e| (e.exit_code() as u8, e.to_string()));
    };
    let target = args.access.target(config, &host, "flanager-restart")?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| (EXIT_RUNTIME, e.to_string()))?;
    rt.block_on(flanager_proto::client::restart_agent(&target))
        .map_err(|e| {
            // Errors in a configuration file point at the place, over lines.
            let lines: Vec<String> = e.lines().map(crate::probe::printable).collect();
            (EXIT_RUNTIME, lines.join("\n"))
        })?;
    println!("{host}: restarted with its current settings");
    Ok(())
}
