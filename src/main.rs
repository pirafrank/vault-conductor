use std::io;

use anyhow::{Context, Result};
use clap::{CommandFactory, Parser};
use clap_complete::generate;
use log::{debug, info};

/// Bitwarden Secrets Manager SSH agent integration.
mod bitwarden;
/// CLI argument definitions and subcommands.
mod cli;
/// Application configuration loading and validation.
mod config;
/// PID and Unix socket file management.
mod file_manager;
/// Logging initialization and log file path helpers.
mod logging;
/// Man page generation.
mod man;
/// Background daemon process management and log viewing.
mod process_manager;
use crate::bitwarden::client_wrapper::start_agent_foreground;
use crate::cli::{Cli, Commands};
use crate::file_manager::resolve_runtime_paths;
use crate::logging::setup_logging;
use crate::man::generate_man_page;
use crate::process_manager::{
    print_env, print_socket_path, show_log_file, show_status, start_agent_background, stop_agent,
};

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    if let Some(output_dir) = cli.generate_man {
        return generate_man_page(&Cli::command(), &output_dir);
    }

    let command = match cli.command {
        Some(command) => command,
        None => {
            Cli::command().print_help()?;
            println!();
            return Ok(());
        }
    };

    match command {
        Commands::Completions(args) => {
            let mut cmd = Cli::command();
            generate(
                args.shell,
                &mut cmd,
                env!("CARGO_PKG_NAME"),
                &mut io::stdout(),
            );
            return Ok(());
        }
        Commands::Status(args) => {
            let paths = resolve_runtime_paths(cli.runtime_dir.as_deref(), cli.socket.as_deref())
                .context("Failed to resolve runtime paths")?;
            return show_status(&paths, args.json).context("Failed to query agent status");
        }
        Commands::SocketPath => {
            let paths = resolve_runtime_paths(cli.runtime_dir.as_deref(), cli.socket.as_deref())
                .context("Failed to resolve runtime paths")?;
            return print_socket_path(&paths).context("Failed to resolve socket path");
        }
        Commands::Env => {
            let paths = resolve_runtime_paths(cli.runtime_dir.as_deref(), cli.socket.as_deref())
                .context("Failed to resolve runtime paths")?;
            return print_env(&paths).context("Failed to resolve SSH_AUTH_SOCK");
        }
        _ => {}
    }

    // Determine if we're running in foreground mode
    // note: using 'ref' to avoid consuming the args and have to clone it
    let is_child = std::env::var("VC_DAEMON_CHILD").is_ok();

    // Set up logging to stdout if foreground, to file if background
    setup_logging(cli.verbose.log_level_filter(), !is_child)?;

    debug!("*** Debug logging enabled ***");
    info!("Starting application");

    // Handle subcommands
    match command {
        Commands::Start(args) => {
            let paths = resolve_runtime_paths(cli.runtime_dir.as_deref(), cli.socket.as_deref())
                .context("Failed to resolve runtime paths")?;
            if args.start_in_foreground {
                start_agent_foreground(args.config_file, &paths)
                    .await
                    .context("Failed to start agent in foreground")?;
            } else {
                start_agent_background(
                    args.config_file,
                    &paths,
                    cli.runtime_dir.as_deref(),
                    cli.socket.as_deref(),
                )
                .context("Failed to start agent in background")?;
            }
        }
        Commands::Stop => {
            let paths = resolve_runtime_paths(cli.runtime_dir.as_deref(), cli.socket.as_deref())
                .context("Failed to resolve runtime paths")?;
            stop_agent(&paths).context("Failed to stop agent")?;
        }
        Commands::Logs => {
            show_log_file().context("Failed to open log file")?;
        }
        Commands::Status(_) | Commands::SocketPath | Commands::Env | Commands::Completions(_) => {
            unreachable!("handled before logging initialization")
        }
    }

    Ok(())
}
