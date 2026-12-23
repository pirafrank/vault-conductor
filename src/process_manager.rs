use crate::{config::Config, file_manager::*};
use anyhow::{Context, Result, anyhow};
use log::{debug, info};
use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

use crate::logging::get_log_file_path;

/// Check if a process with the given PID is running
#[cfg(not(windows))]
fn is_process_running(pid: i32) -> bool {
    // Send signal 0 to check if process exists without actually sending a signal
    // Using kill command which is more portable
    Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Stop the agent process
pub fn stop_agent(paths: &RuntimePaths) -> Result<()> {
    match read_pid(paths)? {
        Some(pid) => {
            if is_process_running(pid) {
                info!("Stopping agent with PID: {}", pid);

                // Try to gracefully terminate with SIGTERM
                let result = Command::new("kill")
                    .arg("-TERM")
                    .arg(pid.to_string())
                    .status();

                match result {
                    Ok(status) if status.success() => {
                        // Wait a bit for graceful shutdown
                        std::thread::sleep(std::time::Duration::from_millis(500));

                        // Check if it's still running
                        if is_process_running(pid) {
                            debug!("Process still running, sending SIGKILL");
                            // Force kill if still running
                            Command::new("kill")
                                .arg("-KILL")
                                .arg(pid.to_string())
                                .status()
                                .context("Failed to force kill agent process")?;
                        }

                        cleanup_files(paths)?;
                        info!("Agent stopped successfully");
                        Ok(())
                    }
                    _ => {
                        // Process might already be dead
                        cleanup_files(paths)?;
                        info!("Agent process not found, cleaned up PID and socket files");
                        Ok(())
                    }
                }
            } else {
                debug!("Agent process with PID {} is not running", pid);
                cleanup_files(paths)?;
                info!("Agent was not running, cleaned up stale PID and socket files");
                Ok(())
            }
        }
        None => {
            info!("Agent is not running (no PID file found)");
            Ok(())
        }
    }
}

/// Start the agent in a background process
pub fn start_agent_background(
    config_file: Option<String>,
    paths: &RuntimePaths,
    runtime_dir_override: Option<&Path>,
    socket_override: Option<&Path>,
) -> Result<()> {
    ensure_runtime_paths(paths)?;

    // Check if agent is already running
    if let Some(pid) = read_pid(paths)? {
        if is_process_running(pid) {
            return Err(anyhow!(
                "Agent is already running with PID: {}. Use 'stop' first.",
                pid
            ));
        } else {
            debug!("Cleaning up stale PID file");
            cleanup_files(paths)?;
        }
    }

    // Try to load configuration and ignore the result.
    // If it fails, we'll get logs to sysout.
    let _ = Config::load(&config_file)
        .context("Failed to load configuration from file or environment variables")?;

    info!("Starting agent in background...");

    // Get the current executable path
    let exe_path = std::env::current_exe().context("Failed to get current executable path")?;

    // Start the agent process in the background
    let mut cmd = Command::new(&exe_path);
    if let Some(dir) = runtime_dir_override {
        cmd.arg("--runtime-dir").arg(dir);
    }
    if let Some(sock) = socket_override {
        cmd.arg("--socket").arg(sock);
    }
    cmd.arg("start").arg("--fg");

    // If config file is provided, add it to the command
    if let Some(config_file) = config_file {
        cmd.arg("--config").arg(config_file);
    }

    cmd.env("VC_DAEMON_CHILD", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let child: Child = cmd.spawn().context("Failed to spawn agent process")?;

    let pid = child.id() as i32;
    write_pid(paths, pid)?;

    info!("Agent started with PID: {}", pid);
    Ok(())
}

/// Open the log file with the default system viewer
pub fn show_log_file() -> Result<()> {
    let log_file_path: PathBuf = get_log_file_path();
    debug!("Log file path: {}", log_file_path.display());
    std::process::Command::new("less")
        .arg(log_file_path)
        .status()
        .context("Failed to show log file")?;
    Ok(())
}
