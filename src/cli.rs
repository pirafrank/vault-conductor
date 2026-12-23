//! CLI definitions: argument parsing, subcommands, and version information.

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use clap_complete::Shell;
use clap_verbosity_flag::{InfoLevel, Verbosity};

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
pub struct StartArgs {
    /// Start the agent in foreground
    #[arg(long = "fg", default_value = "false")]
    pub start_in_foreground: bool,

    /// Path to the configuration file
    #[arg(long = "config", required = false)]
    pub config_file: Option<String>,
}

/// Arguments for the `status` subcommand.
#[derive(Parser, Clone)]
pub struct StatusArgs {
    /// Emit status output as JSON
    #[arg(long = "json", default_value = "false")]
    pub json: bool,
}

/// Arguments for the `completions` subcommand.
#[derive(Parser, Clone)]
pub struct CompletionsArgs {
    /// Target shell for completion script generation
    pub shell: Shell,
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
pub struct Cli {
    /// Subcommand to execute
    #[command(subcommand)]
    pub command: Option<Commands>,

    /// Generate the man page into the specified directory and exit
    #[arg(long = "generate-man", value_name = "DIR", hide = true)]
    pub generate_man: Option<PathBuf>,

    /// Override the runtime directory for state, lock, and default socket
    #[arg(long = "runtime-dir", value_name = "DIR", global = true)]
    pub runtime_dir: Option<PathBuf>,

    /// Override the Unix domain socket path for the SSH agent
    #[arg(long = "socket", value_name = "PATH", global = true)]
    pub socket: Option<PathBuf>,

    /// Control verbosity level (use -v, -vv, -vvv, or -vvvv for more verbose output)
    #[command(flatten)]
    pub verbose: Verbosity<InfoLevel>,
}

/// Available subcommands
#[derive(Subcommand)]
pub enum Commands {
    /// Start the SSH Agent in the background
    Start(StartArgs),
    /// Stop the background SSH Agent
    Stop,
    /// Show the status of the SSH Agent
    Status(StatusArgs),
    /// Print the effective SSH agent socket path
    SocketPath,
    /// Print shell export command for SSH_AUTH_SOCK
    Env,
    /// Show logs in the terminal
    Logs,
    /// Generate shell completion script to stdout
    Completions(CompletionsArgs),
}
