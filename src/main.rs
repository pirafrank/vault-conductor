use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use clap_verbosity_flag::{InfoLevel, Verbosity};
use log::{debug, info};

/// Bitwarden Secrets Manager SSH agent integration.
mod bitwarden;
/// Application configuration loading and validation.
mod config;
/// PID and Unix socket file management.
mod file_manager;
/// Logging initialization and log file path helpers.
mod logging;
/// Background daemon process management and log viewing.
mod process_manager;
use crate::bitwarden::client_wrapper::start_agent_foreground;
use crate::logging::setup_logging;
use crate::process_manager::{show_log_file, start_agent_background, stop_agent};

/// Returns formatted multi-line version information for `--version`.
fn long_version() -> &'static str {
    Box::leak(
        format!(
            "\nVersion: {}\nCommit: {}\nBuild Date: {}\n{}/releases/tag/{}",
            env!("CARGO_PKG_VERSION"),
            env!("GIT_COMMIT_HASH"),
            env!("BUILD_DATE"),
            env!("CARGO_PKG_REPOSITORY"),
            env!("CARGO_PKG_VERSION")
        )
        .into_boxed_str(),
    )
}

/// Arguments for the `start` subcommand.
#[derive(Parser, Clone)]
struct StartArgs {
    /// Start the agent in foreground
    #[arg(long = "fg", default_value = "false")]
    start_in_foreground: bool,

    /// Path to the configuration file
    #[arg(long = "config", required = false)]
    config_file: Option<String>,
}

/// A Rust CLI boilerplate application
#[derive(Parser)]
#[command(
    name = env!("CARGO_PKG_NAME"),
    version = env!("CARGO_PKG_VERSION"),
    long_version = long_version(),
    author = env!("CARGO_PKG_AUTHORS"),
    about = env!("CARGO_PKG_DESCRIPTION"),
    long_about = None
)]
struct Cli {
    /// Subcommand to execute
    #[command(subcommand)]
    command: Commands,

    /// Control verbosity level (use -v, -vv, -vvv, or -vvvv for more verbose output)
    #[command(flatten)]
    verbose: Verbosity<InfoLevel>,
}

/// Available subcommands
#[derive(Subcommand)]
enum Commands {
    /// Start the SSH Agent in the background
    Start(StartArgs),
    /// Stop the background SSH Agent
    Stop,
    /// Show logs in the terminal
    Logs,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    // Determine if we're running in foreground mode
    // note: using 'ref' to avoid consuming the args and have to clone it
    let is_child = std::env::var("VC_DAEMON_CHILD").is_ok();

    // Set up logging to stdout if foreground, to file if background
    setup_logging(cli.verbose.log_level_filter(), !is_child)?;

    debug!("*** Debug logging enabled ***");
    info!("Starting application");

    // Handle subcommands
    match cli.command {
        Commands::Start(args) => {
            if args.start_in_foreground {
                start_agent_foreground(args.config_file)
                    .await
                    .context("Failed to start agent in foreground")?;
            } else {
                start_agent_background(args.config_file)
                    .context("Failed to start agent in background")?;
            }
        }
        Commands::Stop => {
            stop_agent().context("Failed to stop agent")?;
        }
        Commands::Logs => {
            show_log_file().context("Failed to open log file")?;
        }
    }

    Ok(())
}
