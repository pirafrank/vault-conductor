use crate::{config::Config, file_manager::*};
use anyhow::{Context, Result, anyhow};
use log::{debug, info};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

use crate::logging::get_log_file_path;

/// OS-level identity of a specific process instance, used to guard against PID reuse.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessIdentity {
    /// OS start-time token (`starttime` ticks on Linux, epoch microseconds on macOS).
    pub start_time: u64,
    /// Executable fingerprint (`dev:ino` when readable, otherwise canonical path).
    pub executable_id: String,
}

/// Parses Linux `/proc/<pid>/stat` field 22 (`starttime`) safely even if `comm` contains
/// spaces or parentheses.
#[cfg(any(target_os = "linux", test))]
#[allow(dead_code)]
fn parse_linux_proc_stat_start_time(stat_content: &str) -> Result<u64> {
    let close_paren = stat_content
        .rfind(')')
        .context("Malformed /proc/<pid>/stat: missing closing parenthesis")?;
    let after_comm = stat_content
        .get(close_paren + 1..)
        .context("Malformed /proc/<pid>/stat: missing fields after comm")?;
    // Field 3 (state) is index 0 after ')'; field 22 (starttime) is index 19.
    let start_field = after_comm
        .split_whitespace()
        .nth(19)
        .context("Malformed /proc/<pid>/stat: missing starttime field")?;
    start_field
        .parse::<u64>()
        .with_context(|| format!("Invalid starttime value in /proc/<pid>/stat: {start_field}"))
}

/// Reads the process-instance identity of `pid`.
/// Returns `Ok(None)` when the process does not exist; returns `Err` when identity cannot be
/// established (so callers can fail closed and refuse to signal).
#[cfg(target_os = "linux")]
#[allow(dead_code)]
pub fn read_process_identity(pid: i32) -> Result<Option<ProcessIdentity>> {
    if pid <= 0 {
        return Err(anyhow!("Invalid PID {pid}: must be > 0"));
    }

    let stat_path = format!("/proc/{pid}/stat");
    let stat_content = match std::fs::read_to_string(&stat_path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("Failed to read {stat_path}"));
        }
    };
    let start_time = parse_linux_proc_stat_start_time(&stat_content)?;

    let exe_path = format!("/proc/{pid}/exe");
    let executable_id = match std::fs::metadata(&exe_path) {
        Ok(meta) => format!("{}:{}", meta.dev(), meta.ino()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("Failed to inspect {exe_path}"));
        }
    };

    Ok(Some(ProcessIdentity {
        start_time,
        executable_id,
    }))
}

#[cfg(target_os = "macos")]
#[allow(dead_code)]
pub fn read_process_identity(pid: i32) -> Result<Option<ProcessIdentity>> {
    if pid <= 0 {
        return Err(anyhow!("Invalid PID {pid}: must be > 0"));
    }

    let mut bsd_info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let expected_size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let ret = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut bsd_info as *mut libc::proc_bsdinfo).cast::<libc::c_void>(),
            expected_size,
        )
    };
    if ret <= 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(None);
        }
        return Err(err).with_context(|| format!("Failed to inspect process info for PID {pid}"));
    }
    if ret != expected_size {
        return Err(anyhow!(
            "Short proc_pidinfo read for PID {pid}: got {ret} bytes, expected {expected_size}"
        ));
    }

    let start_time = bsd_info
        .pbi_start_tvsec
        .saturating_mul(1_000_000)
        .saturating_add(bsd_info.pbi_start_tvusec);

    let mut path_buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let path_len = unsafe {
        libc::proc_pidpath(
            pid,
            path_buf.as_mut_ptr().cast::<libc::c_void>(),
            path_buf.len() as u32,
        )
    };
    if path_len <= 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(None);
        }
        return Err(err)
            .with_context(|| format!("Failed to inspect executable path for PID {pid}"));
    }
    let exe_path = std::str::from_utf8(&path_buf[..path_len as usize])
        .with_context(|| format!("Non-UTF-8 executable path for PID {pid}"))?;
    let executable_id = match std::fs::metadata(exe_path) {
        Ok(meta) => format!("{}:{}", meta.dev(), meta.ino()),
        Err(_) => exe_path.to_string(),
    };

    Ok(Some(ProcessIdentity {
        start_time,
        executable_id,
    }))
}

/// Returns the process-instance identity of the current process.
#[allow(dead_code)]
pub fn current_process_identity() -> Result<ProcessIdentity> {
    let pid = std::process::id() as i32;
    read_process_identity(pid)?
        .ok_or_else(|| anyhow!("Failed to determine process identity for current PID {pid}"))
}

/// Verifies that `pid` currently matches the expected `start_time` and `executable_id`.
#[allow(dead_code)]
pub fn matches_process_identity(
    pid: i32,
    expected_start_time: u64,
    expected_executable_id: &str,
) -> Result<bool> {
    match read_process_identity(pid)? {
        Some(actual) => Ok(actual.start_time == expected_start_time
            && actual.executable_id == expected_executable_id),
        None => Ok(false),
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_linux_proc_stat_handles_spaces_and_parens_in_comm() {
        // Fields: 1=pid 2=(comm) 3=state .. 22=starttime
        let stat = "1234 (vault (conductor) v1) S 1 1234 1234 0 -1 4194304 100 0 0 0 10 20 0 0 20 0 4 0 987654321 4096 100";
        assert_eq!(parse_linux_proc_stat_start_time(stat).unwrap(), 987654321);
    }

    #[test]
    fn test_parse_linux_proc_stat_rejects_malformed() {
        assert!(parse_linux_proc_stat_start_time("1234 no parens").is_err());
        assert!(parse_linux_proc_stat_start_time("1234 (short) S 1 2").is_err());
    }

    #[test]
    fn test_current_process_identity_matches_self() {
        let id = current_process_identity().expect("should read current process identity");
        assert!(id.start_time > 0);
        assert!(!id.executable_id.is_empty());

        let pid = std::process::id() as i32;
        assert!(matches_process_identity(pid, id.start_time, &id.executable_id).unwrap());
        assert!(!matches_process_identity(pid, id.start_time + 1, &id.executable_id).unwrap());
        assert!(!matches_process_identity(pid, id.start_time, "0:0").unwrap());
    }
}
