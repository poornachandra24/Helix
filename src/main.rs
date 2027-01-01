use anyhow::Result;
use clap::{Parser, Subcommand};

use helix::tools::{policy, sandbox};
use helix::{cli, config};

#[derive(Parser, Debug)]
#[command(author, version, about = "Helix, an open AI harness: bring any model, run it on your machine, check its work and see what it did", long_about = None)]
struct Args {
    #[command(subcommand)]
    cmd: Option<Command>,

    /// Verbosity: -v = info, -vv = debug
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,

    /// Uninstall Helix CLI and clean up configuration
    #[arg(long)]
    uninstall: bool,

    /// Resume a past session by ID
    #[arg(long, short)]
    resume: Option<String>,

    /// Resume the most recent session of this directory
    #[arg(long = "continue", short = 'c', conflicts_with = "resume")]
    continue_last: bool,

    /// Enable Logfire OpenTelemetry tracing
    #[arg(long, alias = "logfire")]
    trace: bool,

    /// Let file tools read and write outside the current directory (local and worktree sandboxes)
    #[arg(long, global = true)]
    allow_outside_workspace: bool,

    /// Start the MCP servers in this project's mcp_config.json without asking
    #[arg(long, global = true)]
    trust_project_mcp: bool,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Interactive chat REPL (default)
    Chat {
        /// Resume a past session by ID
        #[arg(long, short)]
        resume: Option<String>,
    },
    /// Resume a past session by ID
    Resume {
        /// The session ID to resume
        session_id: String,
    },
    /// Run a single goal and exit
    Run(Box<cli::run::RunOptions>),
    /// Configure models and providers
    Config,
    /// Uninstall Helix CLI and clean up configuration files
    Uninstall,
}

fn perform_uninstall() -> Result<()> {
    println!("This will delete the Helix configuration, databases, and the executable.");
    print!("Are you sure you want to uninstall Helix? (y/N): ");
    use std::io::{BufRead, Write};
    std::io::stdout().flush()?;
    let mut line = String::new();
    let stdin = std::io::stdin();
    stdin.lock().read_line(&mut line)?;
    if line.trim().eq_ignore_ascii_case("y") {
        // 1. Delete config dir (helix)
        if let Some(config_dir) = config::get_config_dir().ok().filter(|p| p.exists()) {
            println!("Removing config directory: {:?}", config_dir);
            let _ = std::fs::remove_dir_all(&config_dir);
        }

        // 2. Delete data dir (helix)
        if let Some(data_dir) = config::get_data_dir().ok().filter(|p| p.exists()) {
            println!("Removing data directory: {:?}", data_dir);
            let _ = std::fs::remove_dir_all(&data_dir);
        }

        // 3. Delete state dir (helix)
        if let Some(state_dir) = config::get_state_dir().ok().filter(|p| p.exists()) {
            println!("Removing state directory: {:?}", state_dir);
            let _ = std::fs::remove_dir_all(&state_dir);
        }

        // 4. Delete the executable
        if let Ok(exe_path) = std::env::current_exe() {
            println!("Removing executable: {:?}", exe_path);
            let _ = std::fs::remove_file(&exe_path);
        }
        println!("✓ Helix has been successfully uninstalled.");
    } else {
        println!("Uninstall cancelled.");
    }
    Ok(())
}

/// `helix "fix the failing test"` means `helix run "fix the failing test"`.
fn with_implied_run(mut args: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let is_goal = args
        .get(1)
        .and_then(|a| a.to_str())
        .is_some_and(|a| !a.starts_with('-') && a.trim().contains(char::is_whitespace));
    if is_goal {
        args.insert(1, "run".into());
    }
    args
}

fn main() -> Result<()> {
    helix::return_freed_memory();
    run()
}

#[tokio::main]
async fn run() -> Result<()> {
    let args = Args::parse_from(with_implied_run(std::env::args_os().collect()));

    // Check for uninstall flag or subcommand first before loading config
    let is_uninstall = args.uninstall || matches!(args.cmd, Some(Command::Uninstall));
    if is_uninstall {
        perform_uninstall()?;
        return Ok(());
    }

    let mut app_config = config::load_config()?;
    policy::set_config_rules(app_config.permissions.clone());
    helix::tools::confine::set_config(app_config.confine.clone());
    if args.allow_outside_workspace || cli::helpers::env_flag("HELIX_ALLOW_OUTSIDE_WORKSPACE") {
        sandbox::set_allow_outside_workspace(true);
    }
    if args.trust_project_mcp {
        cli::helpers::trust_project_mcp();
    }

    // Check if --trace was set on CLI
    let trace_cli = args.trace || matches!(&args.cmd, Some(Command::Run(run)) if run.trace);
    if trace_cli {
        app_config.enable_telemetry = true;
    }

    let log_level = match args.verbose {
        0 => "off",
        1 => "warn",
        2 => "info",
        _ => "debug",
    };

    let _telemetry = helix::core::TelemetryManager::init(
        log_level,
        app_config.enable_telemetry,
        app_config.logfire_token.clone(),
    )?;

    let resume_id = args.resume.clone().or_else(|| match &args.cmd {
        Some(Command::Chat { resume }) => resume.clone(),
        Some(Command::Resume { session_id }) => Some(session_id.clone()),
        None if args.continue_last => {
            let last = std::env::current_dir()
                .ok()
                .and_then(|dir| helix::core::last_session_in(&dir).ok().flatten());
            if last.is_none() {
                println!("There is no earlier session in this directory; starting a new one.");
            }
            last.map(|session| session.id)
        }
        _ => None,
    });

    let mut succeeded = true;
    let res: Result<()> = match &args.cmd {
        Some(Command::Config) => {
            println!(
                "Current: {} / {}",
                app_config.active_provider, app_config.active_model
            );
            match config::interactive_setup(Some(app_config)) {
                Ok(new_config) => {
                    println!(
                        "Now using: {} / {}",
                        new_config.active_provider, new_config.active_model
                    );
                }
                Err(_) => {
                    println!("\nConfiguration cancelled.");
                }
            }
            Ok(())
        }

        Some(Command::Run(options)) => cli::run::run_single(app_config, options)
            .await
            .map(|ok| succeeded = ok),

        Some(Command::Chat { .. }) | Some(Command::Resume { .. }) | None => {
            cli::repl::run_repl(app_config, resume_id).await
        }

        Some(Command::Uninstall) => {
            // Already handled above
            Ok(())
        }
    };

    if let Some(telemetry) = helix::core::TelemetryManager::global() {
        telemetry.shutdown().await;
    }

    helix::tools::process::kill_all();
    if !succeeded {
        std::process::exit(1);
    }
    res
}
