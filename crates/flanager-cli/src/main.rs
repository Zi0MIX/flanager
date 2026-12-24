//! `flanager` entry point: desktop UI by default, plus `agent`, `keygen`,
//! fleet import, diagnostics and platform-specific sensor commands.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};

mod import_fleet;
mod logging;
mod probe;
mod restart;
mod update;

/// Exit codes.
pub const EXIT_RUNTIME: u8 = 1;
pub const EXIT_CONFIG: u8 = 2;
pub const EXIT_TLS: u8 = 3;

#[derive(Parser, Debug)]
#[command(
    name = if cfg!(feature = "gui") { "flanager" } else { "flanager-agent" },
    version,
    about = "Native multi-machine task manager for a Windows + Linux fleet",
    long_about = "Native multi-machine task manager for a Windows + Linux fleet.\n\n\
        Without a command, opens the desktop UI (full build only).\n\
        Exit codes: 0 ok, 1 runtime/network error, 2 invalid arguments or configuration, 3 certificate/TLS failure."
)]
struct Cli {
    /// Client configuration (flanager.toml) for the desktop UI and `probe`.
    #[arg(long, global = false)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Run the monitoring agent in the foreground, or install/uninstall it as a service.
    Agent(AgentCmd),
    /// Read one local CPU sample from PawnIO.
    #[cfg(all(windows, target_arch = "x86_64"))]
    Ryzen,
    /// Serve local CPU power measurements via systemd socket activation.
    #[cfg(target_os = "linux")]
    #[command(subcommand)]
    Sensors(LinuxSensorAction),
    /// Install or remove the local, read-only hardware sensor service.
    #[cfg(all(windows, target_arch = "x86_64"))]
    #[command(subcommand)]
    Sensors(SensorAction),
    #[cfg(all(windows, target_arch = "x86_64"))]
    #[command(hide = true)]
    RyzenWorker,
    /// Read NVIDIA GPUs for a parent flanager process.
    #[command(hide = true, name = flanager_collect::gpu::worker::COMMAND)]
    GpuWorker,
    /// Create the fleet CA and node certificates (Ed25519).
    #[command(subcommand)]
    Keygen(KeygenCmd),
    /// Generate or update the flanager.toml host list from a fleet.json inventory.
    ImportFleet {
        /// fleet.json inventory file.
        #[arg(long)]
        input: PathBuf,
        /// flanager.toml to create or update (other content is preserved).
        #[arg(long)]
        output: PathBuf,
        /// Agent port used for every endpoint (unless a machine sets `flanager_port`).
        #[arg(long, default_value_t = flanager_proto::DEFAULT_PORT)]
        port: u16,
    },
    /// Connect to one agent and print live data (test client).
    Probe(probe::ProbeArgs),
    /// Restart the agent so that changes in its agent.toml take effect.
    Restart(restart::RestartArgs),
    /// Find signed releases and update agents.
    #[cfg_attr(not(feature = "gui"), command(hide = true))]
    #[command(subcommand)]
    Update(update::UpdateCmd),
}

#[cfg(all(windows, target_arch = "x86_64"))]
#[derive(Subcommand, Debug)]
enum SensorAction {
    Install,
    Uninstall,
    /// Bring an installed service to this version (desktop package).
    #[command(hide = true)]
    Upgrade,
    /// Remove the service if there is one (desktop package).
    #[command(hide = true)]
    Cleanup,
    #[command(hide = true)]
    Serve,
}

#[cfg(target_os = "linux")]
#[derive(Subcommand, Debug)]
enum LinuxSensorAction {
    Serve,
}

#[derive(Args, Debug)]
#[command(args_conflicts_with_subcommands = true)]
struct AgentCmd {
    /// Agent configuration (default: C:\ProgramData\flanager\agent.toml or /etc/flanager/agent.toml).
    #[arg(long)]
    config: Option<PathBuf>,
    /// Run under the Windows Service Control Manager (used by `agent install`).
    #[arg(long, hide = true)]
    service: bool,
    #[command(subcommand)]
    action: Option<AgentAction>,
}

#[derive(Subcommand, Debug)]
enum AgentAction {
    /// Register the agent as a Windows Service or systemd unit and start it.
    Install {
        #[arg(long)]
        config: Option<PathBuf>,
        /// Show what would be done without changing anything.
        #[arg(long)]
        dry_run: bool,
        /// Called by the installer package after replacing the program.
        #[arg(long, hide = true, conflicts_with = "dry_run")]
        packaged: bool,
        /// With --packaged: this replaced an earlier version.
        #[arg(long, hide = true, requires = "packaged")]
        upgrade: bool,
    },
    /// Stop and remove the registered service.
    Uninstall {
        #[arg(long)]
        dry_run: bool,
        /// Called by the installer package before removing the program.
        #[arg(long, hide = true, conflicts_with = "dry_run")]
        packaged: bool,
    },
}

#[derive(Subcommand, Debug)]
enum KeygenCmd {
    /// Generate ca.crt and ca.key in <dir>. Keep ca.key private.
    Init {
        #[arg(long)]
        out: PathBuf,
        /// Overwrite existing files.
        #[arg(long)]
        force: bool,
    },
    /// Issue <stem>.crt / <stem>.key for a host, signed by the CA in <dir>.
    Node {
        /// Directory holding ca.crt and ca.key.
        #[arg(long)]
        ca: PathBuf,
        /// Host ID; becomes the certificate SAN (DNS:<host-id>).
        #[arg(long)]
        name: String,
        #[arg(long)]
        out: PathBuf,
        /// Issue a desktop viewer certificate. The default is an agent certificate.
        #[arg(long)]
        client: bool,
        /// Output file name stem (defaults to node for agents, client for viewers).
        #[arg(long)]
        file_stem: Option<String>,
        #[arg(long)]
        force: bool,
    },
}

fn main() -> ExitCode {
    logging::install_panic_hook();
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            let code = if e.use_stderr() { EXIT_CONFIG } else { 0 };
            let _ = e.print();
            return ExitCode::from(code);
        }
    };
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err((code, msg)) => {
            eprintln!("error: {msg}");
            ExitCode::from(code)
        }
    }
}

type Failure = (u8, String);

fn run(cli: Cli) -> Result<(), Failure> {
    flanager_collect::enable_helpers();
    match cli.command {
        None => run_gui(cli.config),
        Some(Command::Agent(a)) => run_agent(a),
        #[cfg(target_os = "linux")]
        Some(Command::Sensors(LinuxSensorAction::Serve)) => {
            flanager_collect::serve_sensors().map_err(|e| (EXIT_RUNTIME, e.to_string()))
        }
        #[cfg(all(windows, target_arch = "x86_64"))]
        Some(Command::Sensors(action)) => {
            use flanager_agent::service::windows::sensors;
            match action {
                SensorAction::Install => {
                    return sensors::install().map_err(|e| (e.exit_code() as u8, e.to_string()));
                }
                SensorAction::Uninstall => sensors::uninstall(),
                SensorAction::Upgrade => sensors::upgrade(),
                SensorAction::Cleanup => sensors::uninstall_if_present(),
                SensorAction::Serve => sensors::dispatch(),
            }
            .map_err(|e| (EXIT_RUNTIME, e))
        }
        #[cfg(all(windows, target_arch = "x86_64"))]
        Some(Command::Ryzen) => flanager_collect::ryzen_worker(true).map_err(|e| (EXIT_RUNTIME, e)),
        #[cfg(all(windows, target_arch = "x86_64"))]
        Some(Command::RyzenWorker) => flanager_collect::ryzen_worker(false).map_err(|e| {
            println!(
                "{}",
                serde_json::to_string(&Result::<(), _>::Err(&e)).unwrap()
            );
            (EXIT_RUNTIME, e)
        }),
        Some(Command::GpuWorker) => {
            flanager_collect::gpu::worker::serve().map_err(|e| (EXIT_RUNTIME, e))
        }
        Some(Command::Keygen(k)) => run_keygen(k),
        Some(Command::ImportFleet {
            input,
            output,
            port,
        }) => import_fleet::run(&input, &output, port).map_err(|e| (EXIT_CONFIG, format!("{e:#}"))),
        Some(Command::Probe(p)) => {
            logging::init_stderr();
            probe::run(cli.config, p)
        }
        Some(Command::Restart(r)) => restart::run(cli.config, r),
        Some(Command::Update(u)) => update::run(cli.config, u),
    }
}

#[cfg(feature = "gui")]
fn run_gui(config: Option<PathBuf>) -> Result<(), Failure> {
    #[cfg(windows)]
    drop_own_console();
    logging::init_stderr();
    flanager_ui::run(config).map_err(|e| (e.exit_code(), e.to_string()))
}

/// Windows before 11 24H2 ignores the manifest's console policy and opens a
/// console window for the desktop app. Close it when nobody else uses it.
#[cfg(all(windows, feature = "gui"))]
fn drop_own_console() {
    use windows::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
    let mut ids = [0u32; 2];
    // SAFETY: the buffer length is passed by the slice; both calls only
    // affect this process's console attachment.
    unsafe {
        if GetConsoleProcessList(&mut ids) == 1 {
            let _ = FreeConsole();
        }
    }
}

#[cfg(not(feature = "gui"))]
fn run_gui(_config: Option<PathBuf>) -> Result<(), Failure> {
    Err((
        EXIT_CONFIG,
        "this is the headless flanager-agent build; it has no desktop UI. \
         Run `flanager-agent agent --config <agent.toml>` to start the agent, \
         or use the full `flanager` binary for the UI."
            .into(),
    ))
}

fn run_agent(a: AgentCmd) -> Result<(), Failure> {
    use flanager_agent::service;
    match a.action {
        Some(AgentAction::Install {
            config,
            dry_run,
            packaged,
            upgrade,
        }) => {
            let config = config
                .or(a.config)
                .or_else(|| packaged.then(service::registered_config).flatten())
                .unwrap_or_else(flanager_agent::config::default_path);
            let exe = std::env::current_exe()
                .map_err(|e| (EXIT_RUNTIME, format!("cannot locate this executable: {e}")))?;
            let opts = service::InstallOptions {
                config: service::absolute(&config),
                exe: service::absolute(&exe),
                dry_run,
            };
            if packaged {
                service::install_packaged(&opts, upgrade)
            } else {
                service::install(&opts)
            }
            .map_err(|e| (e.exit_code() as u8, e.to_string()))
        }
        Some(AgentAction::Uninstall { dry_run, packaged }) => if packaged {
            service::uninstall_packaged()
        } else {
            service::uninstall(dry_run)
        }
        .map_err(|e| (e.exit_code() as u8, e.to_string())),
        None => {
            let path = a
                .config
                .unwrap_or_else(flanager_agent::config::default_path);
            let cfg = flanager_agent::AgentConfig::load(&path)
                .map_err(|e| (EXIT_CONFIG, e.to_string()))?;
            if a.service {
                #[cfg(windows)]
                {
                    logging::init_service_file(&cfg.path);
                    return service::windows::run_as_service(cfg)
                        .map_err(|e| (e.exit_code() as u8, e.to_string()));
                }
                #[cfg(not(windows))]
                {
                    return Err((
                        EXIT_CONFIG,
                        "--service is only meaningful on Windows".into(),
                    ));
                }
            }
            logging::init_stderr();
            flanager_agent::run_blocking(cfg, None)
                .map_err(|e| (e.exit_code() as u8, e.to_string()))
        }
    }
}

fn run_keygen(k: KeygenCmd) -> Result<(), Failure> {
    use flanager_proto::keygen::{self, KeygenError};
    let map = |e: KeygenError| {
        let code = match e {
            KeygenError::Exists(_) | KeygenError::InvalidName(_) => EXIT_CONFIG,
            KeygenError::Rcgen(_) => EXIT_TLS,
            _ => EXIT_RUNTIME,
        };
        (code, e.to_string())
    };
    match k {
        KeygenCmd::Init { out, force } => {
            let w = keygen::init_ca(&out, force).map_err(map)?;
            println!("wrote {} and {}", w.cert.display(), w.key.display());
            println!("keep ca.key private; copy only ca.crt to agents and desktops");
        }
        KeygenCmd::Node {
            ca,
            name,
            out,
            file_stem,
            client,
            force,
        } => {
            let (role, default_stem) = if client {
                (keygen::Role::Client, "client")
            } else {
                (keygen::Role::Agent, "node")
            };
            let stem = file_stem.as_deref().unwrap_or(default_stem);
            if !client && stem.eq_ignore_ascii_case("client") {
                return Err((
                    EXIT_CONFIG,
                    "use --client to issue a desktop certificate".into(),
                ));
            }
            if stem.is_empty()
                || stem.eq_ignore_ascii_case("ca")
                || stem.contains(['/', '\\', ':'])
                || matches!(stem, "." | "..")
            {
                return Err((
                    EXIT_CONFIG,
                    "choose a file stem other than ca, without a path".into(),
                ));
            }
            let w = keygen::issue_node(&ca, &name, &out, stem, role, force).map_err(map)?;
            println!(
                "wrote {} and {} (SAN DNS:{name}, {role:?} authentication)",
                w.cert.display(),
                w.key.display()
            );
        }
    }
    Ok(())
}

#[test]
fn keygen_guards_ca_and_issues_a_viewer_without_a_stem() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().to_owned();
    run_keygen(KeygenCmd::Init {
        out: dir.clone(),
        force: false,
    })
    .unwrap();
    let node = |client, stem: Option<&str>| KeygenCmd::Node {
        ca: dir.clone(),
        out: dir.clone(),
        name: "desk".into(),
        file_stem: stem.map(str::to_owned),
        client,
        force: true,
    };
    for bad in [
        "ca",
        "CA",
        "../other",
        r"..\other",
        "client",
        "Client",
        "drive:key",
    ] {
        assert_eq!(
            run_keygen(node(false, Some(bad))).unwrap_err().0,
            EXIT_CONFIG
        );
    }
    run_keygen(node(true, None)).unwrap();
    let paths = flanager_proto::tls::TlsPaths {
        ca_cert: dir.join("ca.crt"),
        cert: dir.join("client.crt"),
        key: dir.join("client.key"),
    };
    flanager_proto::tls::client_config(&paths).unwrap();
    assert!(flanager_proto::tls::check_own_cert(&paths, "desk").is_err());
}
