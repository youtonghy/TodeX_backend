mod admin_cli;
mod agent_browser;
mod agent_calls;
mod agent_desktop;
mod agent_mcp;
mod agent_presets;
mod agent_providers;
mod api_keys;
mod app_state;
mod auto_title;
mod autostart;
mod camera;
mod catalog;
mod checkpoints;
mod cli_instructions;
mod cli_settings;
mod codex_gateway;
mod computer;
mod config;
mod conversation;
mod daemon;
mod device_auth;
mod device_pairing;
mod devices;
mod dsh_config;
mod dsh_mcp;
mod dsh_plugins;
mod error;
mod event;
mod external_command;
mod history_cleanup;
mod history_crypto;
mod history_keys;
mod ipc;
mod kanban_scheduler;
mod kanban_store;
mod keep_awake;
mod listen_addrs;
mod local_terminal;
mod mcp;
mod mesh;
mod native_history;
mod pi_agent_templates;
mod pi_mcp;
mod pi_plugins;
mod privacy_filter;
mod private_dirs;
mod prompt_uploads;
mod provider;
mod quota_store;
mod remote_fs;
mod secure_fs;
mod server;
mod server_runner;
mod shell_integration;
mod ssh;
mod terminal_mirror;
mod transcription;
mod transport_crypto;
use crate::time::TimestampExt;

mod time;
mod tui;
mod update;
mod version;
mod workspace_paths;
mod workspace_store;

use anyhow::Context;
use clap::{Args, Parser, Subcommand};

use crate::config::{Config, ServeArgs};
use crate::server_runner::{ManagedServer, ProviderProcessTracking};

#[derive(Debug, Parser)]
#[command(
    name = "todex-agentd",
    version = crate::version::APP_VERSION,
    about = "TodeX agent daemon backend"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    #[command(about = "Run the backend server without an interactive UI")]
    Serve(ServeArgs),
    #[command(about = "Open the interactive terminal UI for starting and stopping the server")]
    Tui(ServeArgs),
    #[command(about = "Control the persistent backend daemon")]
    Daemon {
        #[command(subcommand)]
        command: DaemonCommand,
    },
    #[command(about = "Run read-only backend diagnostics")]
    Doctor {
        #[command(subcommand)]
        command: DoctorCommand,
    },
    #[command(about = "Check or install the latest packaged backend release")]
    Update {
        #[arg(long)]
        check: bool,
        #[command(flatten)]
        args: ServeArgs,
    },
    #[command(about = "Show the backend repository, version, and update status")]
    About,
    #[command(about = "List, approve or reject device pairing requests without the TUI")]
    Pair {
        #[command(subcommand)]
        command: admin_cli::PairCommand,
    },
    #[command(about = "List or revoke paired devices without the TUI")]
    Devices {
        #[command(subcommand)]
        command: admin_cli::DevicesCommand,
    },
    #[command(about = "Show this node's device groups or its join code")]
    Mesh {
        #[command(subcommand)]
        command: admin_cli::MeshCommand,
    },
    #[command(about = "Install Agent CLIs")]
    Providers {
        #[command(subcommand)]
        command: admin_cli::ProvidersCommand,
    },
    #[command(about = "Manage the agent browser's Chromium")]
    Browser {
        #[command(subcommand)]
        command: BrowserCommand,
    },
    #[command(name = "daemon-run", hide = true)]
    DaemonRun(ServeArgs),
    /// Stdio MCP bridge TodeX injects into agents for its tools.
    #[command(
        name = agent_mcp::BRIDGE_SUBCOMMAND,
        alias = agent_mcp::LEGACY_BRIDGE_SUBCOMMAND,
        hide = true
    )]
    AgentMcpBridge {
        /// Route of a static entry earlier versions wrote into agy's
        /// global config; such an entry serves no tools.
        #[arg(long)]
        route: Option<String>,
    },
    /// Checks a release's `SHA256SUMS.sig` with this binary's release keys,
    /// so `install.sh update` needs no Ed25519-capable OpenSSL. Exit 0:
    /// verified; 3: not signed by a release key; 1: unusable input (clap's
    /// own usage errors exit 2).
    #[command(name = "verify-release", hide = true)]
    VerifyRelease {
        /// The release tag, e.g. `v1.2.3`.
        #[arg(long)]
        tag: String,
        /// `SHA256SUMS` as downloaded.
        #[arg(long)]
        manifest: std::path::PathBuf,
        /// `SHA256SUMS.sig` as downloaded.
        #[arg(long)]
        signature: std::path::PathBuf,
    },
    /// `SSH_ASKPASS` helper for password-authenticated SFTP sessions.
    #[command(name = "ssh-askpass", hide = true)]
    SshAskpass {
        #[arg(allow_hyphen_values = true)]
        prompt: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum DaemonCommand {
    #[command(about = "Start the backend as a detached daemon")]
    Start(ServeArgs),
    #[command(about = "Stop the running backend daemon")]
    Stop(ServeArgs),
    #[command(about = "Restart the backend daemon")]
    Restart(ServeArgs),
    #[command(about = "Show backend daemon status")]
    Status(DaemonStatusArgs),
    #[command(about = "Manage launching the daemon automatically at login")]
    Autostart {
        #[command(subcommand)]
        command: AutostartCommand,
    },
}

#[derive(Debug, Args)]
struct DaemonStatusArgs {
    /// `json` prints one object (exit 0 whether or not the daemon runs).
    #[arg(long, value_enum, default_value_t)]
    format: admin_cli::OutputFormat,
    #[command(flatten)]
    args: ServeArgs,
}

#[derive(Debug, Subcommand)]
enum AutostartCommand {
    #[command(about = "Start the daemon automatically when you log in")]
    Enable(ServeArgs),
    #[command(about = "Stop the daemon from launching at login")]
    Disable,
    #[command(about = "Show whether the daemon launches at login")]
    Status,
    #[command(about = "Migrate or harden an existing login autostart entry in place")]
    Refresh(ServeArgs),
}

#[derive(Debug, Subcommand)]
enum BrowserCommand {
    #[command(about = "Download and verify the Chromium this release pins")]
    Install {
        #[arg(long)]
        data_dir: Option<std::path::PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
enum DoctorCommand {
    #[command(about = "Check Codex, Pi, OpenCode and omp installation, login, and RPC discovery")]
    Providers(ProviderDoctorArgs),
}

#[derive(Debug, Args)]
struct ProviderDoctorArgs {
    #[arg(long, value_delimiter = ',', default_value = "codex,pi")]
    provider: Vec<String>,
    #[arg(long)]
    data_dir: Option<std::path::PathBuf>,
    #[arg(long)]
    workspace_root: Vec<std::path::PathBuf>,
    #[arg(long, default_value = "json")]
    format: String,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse_from(remote_fs::askpass::rewrite_args(
        std::env::args_os().collect(),
    ));
    // Processes that serve agents host Computer Use: they take their own
    // macOS permission identity (before any thread exists) and leave the
    // main thread to the host UI.
    let hosts_computer_use = matches!(
        cli.command,
        Command::Serve(_) | Command::Tui(_) | Command::DaemonRun(_)
    );
    if hosts_computer_use {
        computer::platform::adopt_own_permission_identity();
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    if hosts_computer_use {
        computer::host_ui::run_with_main_loop(move || runtime.block_on(run(cli)));
    }
    runtime.block_on(run(cli))
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    match &cli.command {
        Command::Serve(args) | Command::Tui(args) => {
            let config = Config::load_read_only(args.clone())?;
            if daemon::recover(&config)?.is_none() {
                update::before_start().await?;
            }
        }
        _ => {}
    }

    match cli.command {
        Command::Serve(args) => {
            init_serve_logging();
            serve(args).await
        }
        Command::Tui(args) => {
            init_tui_logging();
            tui::run(args).await
        }
        Command::Daemon { command } => {
            if matches!(
                &command,
                DaemonCommand::Status(DaemonStatusArgs {
                    format: admin_cli::OutputFormat::Json,
                    ..
                })
            ) {
                // stdout carries the JSON.
                init_stderr_logging();
            } else {
                init_serve_logging();
            }
            daemon_command(command).await
        }
        Command::Doctor { command } => doctor_command(command).await,
        Command::Browser {
            command: BrowserCommand::Install { data_dir },
        } => {
            let config = Config::load_read_only(ServeArgs {
                host: None,
                port: None,
                data_dir,
                workspace_root: Vec::new(),
                history_retention_days: None,
                ..Default::default()
            })?;
            agent_browser::install_cli(&config.data_dir).await
        }
        Command::Update { check, args } => {
            let refresh_data_dir = args.data_dir.clone();
            if !check {
                let config = Config::load_read_only(args)?;
                // The container image is the update unit: change nothing.
                if config.deployment.kind == config::Deployment::Container {
                    println!("{}", update::MANAGED_BY_IMAGE_MESSAGE);
                    return Ok(());
                }
                if update::enabled() && daemon::recover(&config)?.is_some() {
                    anyhow::bail!(
                        "stop the daemon before installing an update (or use daemon restart)"
                    );
                }
            }
            let status = update::run(check).await?;
            if let Some(executable) = status.installed_executable_path() {
                refresh_autostart_after_update(executable, refresh_data_dir.as_deref());
            }
            println!("{}", serde_json::to_string_pretty(&status)?);
            Ok(())
        }
        Command::About => {
            // For `[update] auto_update` and the deployment; `about` still
            // answers when the configuration does not load.
            if let Err(error) = Config::load_read_only(ServeArgs::default()) {
                eprintln!("warning: failed to load configuration: {error:#}");
            }
            println!("{}", serde_json::to_string_pretty(&update::about().await)?);
            Ok(())
        }
        Command::Pair { command } => exit_on_failure(admin_cli::pair(command)),
        Command::Devices { command } => exit_on_failure(admin_cli::devices(command)),
        Command::Mesh { command } => exit_on_failure(admin_cli::mesh(command)),
        Command::Providers { command } => exit_on_failure(admin_cli::providers(command).await),
        Command::DaemonRun(args) => {
            init_serve_logging();
            daemon_run(args).await
        }
        // No logging: stdout carries the MCP protocol.
        Command::AgentMcpBridge { route } => agent_mcp::run_bridge(route).await,
        Command::VerifyRelease {
            tag,
            manifest,
            signature,
        } => std::process::exit(update::verify_release_files(&tag, &manifest, &signature)),
        Command::SshAskpass { prompt } => {
            std::process::exit(remote_fs::askpass::run(prompt.as_deref()))
        }
    }
}

async fn doctor_command(command: DoctorCommand) -> anyhow::Result<()> {
    match command {
        DoctorCommand::Providers(args) => {
            if args.format != "json" {
                anyhow::bail!("doctor providers currently supports only --format json");
            }
            let config = Config::load_read_only(ServeArgs {
                host: None,
                port: None,
                data_dir: args.data_dir,
                workspace_root: args.workspace_root,
                history_retention_days: None,
                ..Default::default()
            })
            .context("failed to read configuration")?;
            let report = provider::inspect_providers(&config, &args.provider).await?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            if !report.success {
                anyhow::bail!("one or more provider checks failed");
            }
        }
    }
    Ok(())
}

/// Admin commands report their own exit codes (2: not found, 3: wrong user).
fn exit_on_failure(result: Result<(), admin_cli::CommandFailure>) -> anyhow::Result<()> {
    if let Err(failure) = result {
        eprintln!("error: {}", failure.message);
        std::process::exit(failure.code);
    }
    Ok(())
}

fn init_serve_logging() {
    use std::io::IsTerminal;
    // A detached daemon writes into its log file; keep escape codes out.
    tracing_subscriber::fmt()
        .with_env_filter(default_env_filter())
        .with_ansi(std::io::stdout().is_terminal())
        .init();
}

fn init_stderr_logging() {
    use std::io::IsTerminal;
    tracing_subscriber::fmt()
        .with_env_filter(default_env_filter())
        .with_ansi(std::io::stderr().is_terminal())
        .with_writer(std::io::stderr)
        .init();
}

fn init_tui_logging() {
    tracing_subscriber::fmt()
        .with_env_filter(default_env_filter())
        .with_writer(std::io::sink)
        .init();
}

fn default_env_filter() -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "todex_agentd=info,tower_http=info".into())
}

async fn serve(args: ServeArgs) -> anyhow::Result<()> {
    let config = Config::load(args).context("failed to load configuration")?;
    // Ctrl-C / SIGTERM stop the server like the daemon, so batched audit
    // records and pending device activity are written before exiting.
    ManagedServer::start(config, ProviderProcessTracking::Enabled)
        .await?
        .run_until(daemon::shutdown_signal())
        .await
}

async fn daemon_run(args: ServeArgs) -> anyhow::Result<()> {
    let config = Config::load(args).context("failed to load configuration")?;
    daemon::run(config).await
}

async fn daemon_command(command: DaemonCommand) -> anyhow::Result<()> {
    match command {
        DaemonCommand::Start(args) => {
            let config = Config::load(args).context("failed to load configuration")?;
            if daemon::recover(&config)?.is_none() {
                update::before_start().await?;
            }
            let process = daemon::start(config).await?;
            println!(
                "Daemon running: pid={} listen={}",
                process.pid,
                process.listen_addr()
            );
            print_connect_addresses(&process);
        }
        DaemonCommand::Stop(args) => {
            let config = Config::load(args).context("failed to load configuration")?;
            match daemon::stop(&config).await? {
                Some(process) => println!("Daemon stopped: pid={}", process.pid),
                None => println!("Daemon is already stopped."),
            }
        }
        DaemonCommand::Restart(args) => {
            let config = Config::load(args).context("failed to load configuration")?;
            // The user explicitly requested a restart; update only after the old
            // daemon is stopped so its executable identity remains verifiable.
            daemon::stop(&config).await?;
            update::before_start().await?;
            let process = daemon::start(config).await?;
            println!(
                "Daemon restarted: pid={} listen={}",
                process.pid,
                process.listen_addr()
            );
            print_connect_addresses(&process);
        }
        DaemonCommand::Status(DaemonStatusArgs {
            format: admin_cli::OutputFormat::Json,
            args,
        }) => {
            let config = Config::load(args).context("failed to load configuration")?;
            let process = daemon::recover(&config)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&daemon::StatusReport::new(process.as_ref()))?
            );
        }
        DaemonCommand::Status(DaemonStatusArgs { args, .. }) => {
            let config = Config::load(args).context("failed to load configuration")?;
            match daemon::recover(&config)? {
                Some(process) => {
                    println!(
                        "Daemon running: pid={} listen={} started_at={}",
                        process.pid,
                        process.listen_addr(),
                        process.started_at.to_rfc3339()
                    );
                    if process.outdated {
                        println!(
                            "Restart recommended: {} changed since the daemon started (daemon restart)",
                            process.executable.display()
                        );
                    }
                    if let Some(api) = &process.api_listen {
                        println!("API listening: http://{api}/api/v1");
                    }
                    if let Some(ipc) = &process.ipc_path {
                        println!("IPC listening: {}", ipc.display());
                    }
                    print_connect_addresses(&process);
                }
                None => println!("Daemon stopped."),
            }
        }
        DaemonCommand::Autostart { command } => autostart_command(command)?,
    }

    Ok(())
}

fn autostart_command(command: AutostartCommand) -> anyhow::Result<()> {
    fn print_note(registration: &autostart::Registration) {
        if let Some(note) = &registration.note {
            println!("note: {note}");
        }
    }

    match command {
        AutostartCommand::Enable(args) => {
            let config = Config::load(args).context("failed to load configuration")?;
            let registration = autostart::enable(&config)?;
            println!("Autostart enabled: {}", registration.location);
            println!("The daemon will launch at your next login.");
            print_note(&registration);
        }
        AutostartCommand::Disable => {
            let registration = autostart::disable()?;
            if registration.enabled {
                println!("Autostart is still enabled: {}", registration.location);
            } else {
                println!("Autostart disabled: {}", registration.location);
            }
            print_note(&registration);
        }
        AutostartCommand::Status => {
            let registration = autostart::status()?;
            if registration.enabled {
                println!("Autostart enabled: {}", registration.location);
            } else {
                println!("Autostart disabled ({}).", registration.location);
            }
        }
        AutostartCommand::Refresh(args) => {
            let config = Config::load(args).context("failed to load configuration")?;
            match autostart::refresh(&config)? {
                autostart::RefreshOutcome::NotEnabled { location } => {
                    println!("Autostart is disabled ({location}); nothing to refresh.");
                }
                autostart::RefreshOutcome::DifferentExecutable {
                    location,
                    registered,
                } => {
                    println!(
                        "Autostart points to a different executable ({}) at {location}; left unchanged.",
                        registered.display()
                    );
                }
                autostart::RefreshOutcome::UpToDate { location } => {
                    println!("Autostart is already up to date: {location}");
                }
                autostart::RefreshOutcome::Updated {
                    location,
                    stopped_loop,
                    note,
                } => {
                    println!("Autostart refreshed: {location}");
                    if stopped_loop {
                        println!("Stopped a failing autostart retry loop.");
                    }
                    if let Some(note) = note {
                        println!("note: {note}");
                    }
                }
            }
        }
    }
    Ok(())
}

/// Runs `daemon autostart refresh` on a newly installed binary without letting
/// its output mix into `todex-agentd update`'s JSON stdout.
fn refresh_autostart_after_update(
    executable: &std::path::Path,
    data_dir: Option<&std::path::Path>,
) {
    let mut command = std::process::Command::new(executable);
    command.args(["daemon", "autostart", "refresh"]);
    if let Some(data_dir) = data_dir {
        command.arg("--data-dir").arg(data_dir);
    }
    match command.output() {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            if detail.is_empty() {
                eprintln!(
                    "warning: could not refresh login autostart with {} (exit {})",
                    executable.display(),
                    output.status
                );
            } else {
                eprintln!("warning: could not refresh login autostart: {detail}");
            }
        }
        Err(error) => {
            eprintln!(
                "warning: could not invoke {} to refresh login autostart: {error}",
                executable.display()
            );
        }
    }
}

fn print_connect_addresses(process: &daemon::DaemonProcess) {
    if !process.network_enabled {
        println!("  network listener off (network_enabled = false); clients connect over IPC only");
        return;
    }
    match listen_addrs::connect_addresses(&process.host) {
        Ok(addresses) => {
            for address in addresses {
                let interface = address
                    .interface
                    .as_deref()
                    .map(|name| format!(" ({name})"))
                    .unwrap_or_default();
                println!("  connect: {}{interface}", address.ws_url(process.port));
            }
        }
        Err(error) => eprintln!("warning: failed to list network interface addresses: {error}"),
    }
}
