use crate::{config::Config, file_manager::*};
use anyhow::{Context, Result, anyhow, bail};
use log::{debug, info, warn};
use serde::Serialize;
use ssh_agent_lib::blocking::Client as AgentClient;
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use crate::logging::get_log_file_path;

/// Maximum time the parent waits for a spawned child to publish ready `state.json`.
const READINESS_TIMEOUT: Duration = Duration::from_secs(30);
/// Poll interval used while waiting for child readiness.
const READINESS_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// Grace period between `SIGTERM` and `SIGKILL` when stopping an agent.
const STOP_GRACE_PERIOD: Duration = Duration::from_millis(500);
/// Poll interval while waiting for a stopping agent to exit.
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// I/O timeout for the SSH agent liveness probe.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Result of probing the SSH agent Unix socket for liveness.
///
/// This is strictly a liveness check, not an authentication check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeResult {
    /// Socket responded with a valid `SSH2_AGENT_IDENTITIES_ANSWER` (type 12).
    Alive,
    /// Socket accepted a connection but returned failure, an unexpected frame, or timed out.
    Failure,
    /// Socket could not be connected to (missing or refused).
    Unreachable,
}

/// High-level lifecycle state reported by the `status` command.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AgentStatusKind {
    /// Lock is held and PID matches the recorded process-instance identity.
    Running,
    /// State or socket exists without a verified running agent.
    Stale,
    /// No state, lock, or socket is present.
    Stopped,
}

/// Structured status output for human and `--json` reporting.
#[derive(Debug, Clone, Serialize)]
pub struct AgentStatusReport {
    /// Current lifecycle status.
    pub status: AgentStatusKind,
    /// PID recorded in `state.json`, when present.
    pub pid: Option<i32>,
    /// Effective Unix socket path.
    pub socket_path: PathBuf,
    /// Effective session runtime directory.
    pub runtime_dir: PathBuf,
    /// Uptime in seconds derived from `started_at` when running.
    pub uptime_secs: Option<u64>,
    /// Whether the socket answered `SSH2_AGENTC_REQUEST_IDENTITIES` with type 12.
    pub socket_responds: bool,
    /// Whether `agent.lock` is currently held.
    pub lock_held: bool,
    /// Human-readable diagnostic summary.
    pub message: String,
}

/// OS-level identity of a specific process instance, used to guard against PID reuse.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessIdentity {
    /// OS start-time token (`starttime` ticks on Linux, epoch microseconds on macOS).
    pub start_time: u64,
    /// Executable fingerprint (`dev:ino` on Linux, executable path on macOS).
    pub executable_id: String,
}

/// Parses Linux `/proc/<pid>/stat` field 22 (`starttime`) safely even if `comm` contains
/// spaces or parentheses.
#[cfg(any(target_os = "linux", test))]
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
    let executable_id = exe_path.to_string();

    Ok(Some(ProcessIdentity {
        start_time,
        executable_id,
    }))
}

/// Returns the process-instance identity of the current process.
pub fn current_process_identity() -> Result<ProcessIdentity> {
    let pid = std::process::id() as i32;
    read_process_identity(pid)?
        .ok_or_else(|| anyhow!("Failed to determine process identity for current PID {pid}"))
}

/// Verifies that `pid` currently matches the expected `start_time` and `executable_id`.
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

/// Sends `signal` to `pid` via `libc::kill` after rejecting non-positive PIDs.
/// Returns `Ok(true)` if delivered, `Ok(false)` if the process does not exist (`ESRCH`).
fn send_signal(pid: i32, signal: i32) -> Result<bool> {
    if pid <= 0 {
        bail!("Refusing to signal invalid PID {pid} (must be > 0)");
    }
    let rc = unsafe { libc::kill(pid, signal) };
    if rc == 0 {
        Ok(true)
    } else {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            Ok(false)
        } else {
            Err(err).with_context(|| format!("Failed to send signal {signal} to PID {pid}"))
        }
    }
}

/// Verifies process-instance identity immediately before sending `signal`.
///
/// Returns `Ok(false)` when the process has already exited, and fails closed (`Err`) when
/// identity cannot be established or does not match the recorded state.
fn signal_if_verified(
    pid: i32,
    expected_start_time: u64,
    expected_executable_id: &str,
    signal: i32,
) -> Result<bool> {
    match read_process_identity(pid)? {
        None => Ok(false),
        Some(actual) => {
            if actual.start_time != expected_start_time
                || actual.executable_id != expected_executable_id
            {
                bail!(
                    "Refusing to signal PID {pid}: process identity does not match state.json (possible PID reuse)"
                );
            }
            send_signal(pid, signal)
        }
    }
}

/// Probes `socket_path` with `SSH2_AGENTC_REQUEST_IDENTITIES` using `ssh-agent-lib`'s blocking
/// codec/client so length-prefixed framing and response codes (12 vs 5 vs 13 vs 14) are handled
/// strictly according to the SSH agent protocol.
pub fn probe_ssh_agent(socket_path: &Path) -> ProbeResult {
    let stream = match connect_unix_with_timeout(socket_path, PROBE_TIMEOUT) {
        Ok(stream) => stream,
        Err(_) => return ProbeResult::Unreachable,
    };
    let _ = stream.set_read_timeout(Some(PROBE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(PROBE_TIMEOUT));

    let mut client = AgentClient::new(stream);
    match client.request_identities() {
        Ok(_) => ProbeResult::Alive,
        Err(_) => ProbeResult::Failure,
    }
}

/// Waits for a spawned foreground child to publish a fresh `state.json` matching its PID and
/// process-instance identity, failing promptly if the child exits early or times out.
fn wait_for_child_ready(
    child: &mut Child,
    paths: &RuntimePaths,
    timeout: Duration,
) -> Result<AgentState> {
    let expected_pid = child.id() as i32;
    let deadline = Instant::now() + timeout;
    let log_path = get_log_file_path();

    loop {
        if let Some(status) = child
            .try_wait()
            .context("Failed to poll spawned agent child status")?
        {
            bail!(
                "Agent exited before becoming ready (status: {status}). Check logs at {}",
                log_path.display()
            );
        }

        if let Ok(Some(state)) = read_state(paths)
            && state.pid == expected_pid
            && state.socket_path == paths.socket_path
            && matches_process_identity(state.pid, state.process_start_time, &state.executable_id)
                .unwrap_or(false)
            && let Ok(meta) = std::fs::symlink_metadata(&paths.socket_path)
            && meta.file_type().is_socket()
            && meta.uid() == current_uid()
        {
            return Ok(state);
        }

        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "Timed out after {}s waiting for agent (PID {expected_pid}) to bind {}. Check logs at {}",
                timeout.as_secs(),
                paths.socket_path.display(),
                log_path.display()
            );
        }

        std::thread::sleep(READINESS_POLL_INTERVAL);
    }
}

/// Stop the agent process idempotently, verifying process-instance identity immediately before
/// both `SIGTERM` and `SIGKILL`. Never unlinks `agent.lock`.
pub fn stop_agent(paths: &RuntimePaths) -> Result<()> {
    if let Some(legacy) = detect_legacy_agent() {
        warn!("{}", legacy.message);
    }
    match std::fs::symlink_metadata(&paths.runtime_dir) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            info!("Agent is not running (runtime directory does not exist)");
            return Ok(());
        }
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "Failed to inspect runtime directory: {}",
                    paths.runtime_dir.display()
                )
            });
        }
    }
    ensure_runtime_paths(paths)?;

    match read_state(paths)? {
        Some(state) => {
            let pid = state.pid;
            let signaled = signal_if_verified(
                pid,
                state.process_start_time,
                &state.executable_id,
                libc::SIGTERM,
            )?;

            if signaled {
                info!("Stopping agent with PID: {pid}");
                let deadline = Instant::now() + STOP_GRACE_PERIOD;
                let mut still_ours = true;
                while Instant::now() < deadline {
                    match read_process_identity(pid)? {
                        None => {
                            still_ours = false;
                            break;
                        }
                        Some(actual)
                            if actual.start_time != state.process_start_time
                                || actual.executable_id != state.executable_id =>
                        {
                            // PID was reused by a different process during graceful shutdown.
                            still_ours = false;
                            break;
                        }
                        Some(_) => std::thread::sleep(STOP_POLL_INTERVAL),
                    }
                }

                if still_ours {
                    debug!("Process still running after grace period, sending SIGKILL");
                    let _ = signal_if_verified(
                        pid,
                        state.process_start_time,
                        &state.executable_id,
                        libc::SIGKILL,
                    )?;
                    std::thread::sleep(STOP_POLL_INTERVAL);
                }
            } else {
                debug!("Agent process with PID {pid} is no longer running");
            }

            // Only clean up state and socket once no process holds agent.lock.
            if let Some(_lock) = AgentLock::try_acquire_with_retry(paths, STOP_GRACE_PERIOD)? {
                remove_state_if_owned(paths, &state)?;
                remove_dead_socket_safe(&state.socket_path)?;
                info!("Agent stopped cleanly");
            } else {
                bail!(
                    "Agent lock {} is still held; refusing to remove state or socket",
                    paths.lock_path.display()
                );
            }
            Ok(())
        }
        None => {
            if let Some(_lock) = AgentLock::try_acquire_with_retry(paths, STOP_GRACE_PERIOD)? {
                if is_socket_live(&paths.socket_path)? {
                    bail!(
                        "Live agent socket exists at {} without state.json; refusing to unlink",
                        paths.socket_path.display()
                    );
                }
                remove_dead_socket_safe(&paths.socket_path)?;
                info!("Agent is not running");
                Ok(())
            } else {
                bail!(
                    "Agent lock {} is held but state.json is missing; cannot safely stop",
                    paths.lock_path.display()
                );
            }
        }
    }
}

/// Queries the current agent lifecycle status without mutating runtime state.
pub fn query_agent_status(paths: &RuntimePaths) -> Result<AgentStatusReport> {
    match std::fs::symlink_metadata(&paths.runtime_dir) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(AgentStatusReport {
                status: AgentStatusKind::Stopped,
                pid: None,
                socket_path: paths.socket_path.clone(),
                runtime_dir: paths.runtime_dir.clone(),
                uptime_secs: None,
                socket_responds: false,
                lock_held: false,
                message: "Agent is stopped".to_string(),
            });
        }
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "Failed to inspect runtime directory: {}",
                    paths.runtime_dir.display()
                )
            });
        }
    }

    // Verify existing directory permissions strictly without creating anything.
    ensure_runtime_dir(&paths.runtime_dir)?;

    let lock_held = if paths.lock_path.exists() {
        AgentLock::is_locked(paths)?
    } else {
        false
    };

    match read_state(paths) {
        Ok(Some(state)) => {
            let probe = probe_ssh_agent(&state.socket_path);
            let socket_responds = probe == ProbeResult::Alive;
            match matches_process_identity(
                state.pid,
                state.process_start_time,
                &state.executable_id,
            ) {
                Ok(true) if lock_held => Ok(AgentStatusReport {
                    status: AgentStatusKind::Running,
                    pid: Some(state.pid),
                    socket_path: state.socket_path,
                    runtime_dir: state.runtime_dir,
                    uptime_secs: Some(current_unix_timestamp().saturating_sub(state.started_at)),
                    socket_responds,
                    lock_held,
                    message: if socket_responds {
                        "Agent is running".to_string()
                    } else {
                        "Agent process is running but socket did not answer probe".to_string()
                    },
                }),
                Ok(true) => Ok(AgentStatusReport {
                    status: AgentStatusKind::Stale,
                    pid: Some(state.pid),
                    socket_path: state.socket_path,
                    runtime_dir: state.runtime_dir,
                    uptime_secs: None,
                    socket_responds,
                    lock_held,
                    message: "Process matches state.json but agent.lock is not held".to_string(),
                }),
                Ok(false) => Ok(AgentStatusReport {
                    status: AgentStatusKind::Stale,
                    pid: Some(state.pid),
                    socket_path: state.socket_path,
                    runtime_dir: state.runtime_dir,
                    uptime_secs: None,
                    socket_responds,
                    lock_held,
                    message: "State file is stale (process exited or PID reused)".to_string(),
                }),
                Err(err) => Ok(AgentStatusReport {
                    status: AgentStatusKind::Stale,
                    pid: Some(state.pid),
                    socket_path: state.socket_path,
                    runtime_dir: state.runtime_dir,
                    uptime_secs: None,
                    socket_responds,
                    lock_held,
                    message: format!("Unable to verify agent process identity: {err}"),
                }),
            }
        }
        Ok(None) => {
            let sock_exists = std::fs::symlink_metadata(&paths.socket_path).is_ok();
            let probe = if sock_exists {
                probe_ssh_agent(&paths.socket_path)
            } else {
                ProbeResult::Unreachable
            };
            let socket_responds = probe == ProbeResult::Alive;
            if lock_held || sock_exists {
                Ok(AgentStatusReport {
                    status: AgentStatusKind::Stale,
                    pid: None,
                    socket_path: paths.socket_path.clone(),
                    runtime_dir: paths.runtime_dir.clone(),
                    uptime_secs: None,
                    socket_responds,
                    lock_held,
                    message: "state.json is missing while lock or socket is present".to_string(),
                })
            } else {
                Ok(AgentStatusReport {
                    status: AgentStatusKind::Stopped,
                    pid: None,
                    socket_path: paths.socket_path.clone(),
                    runtime_dir: paths.runtime_dir.clone(),
                    uptime_secs: None,
                    socket_responds: false,
                    lock_held: false,
                    message: "Agent is stopped".to_string(),
                })
            }
        }
        Err(err) => Ok(AgentStatusReport {
            status: AgentStatusKind::Stale,
            pid: None,
            socket_path: paths.socket_path.clone(),
            runtime_dir: paths.runtime_dir.clone(),
            uptime_secs: None,
            socket_responds: false,
            lock_held,
            message: format!("State file is unreadable or invalid: {err}"),
        }),
    }
}

/// Prints agent status in human-readable form or as JSON.
pub fn show_status(paths: &RuntimePaths, json: bool) -> Result<()> {
    if let Some(legacy) = detect_legacy_agent() {
        eprintln!("Warning: {}", legacy.message);
    }
    let report = query_agent_status(paths)?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).context("Failed to serialize status report")?
        );
    } else {
        let label = match report.status {
            AgentStatusKind::Running => "running",
            AgentStatusKind::Stale => "stale",
            AgentStatusKind::Stopped => "stopped",
        };
        println!("Status: {label}");
        if let Some(pid) = report.pid {
            println!("PID: {pid}");
        }
        println!("Socket: {}", report.socket_path.display());
        if let Some(uptime) = report.uptime_secs {
            println!("Uptime: {uptime}s");
        }
        println!(
            "Socket responds: {}",
            if report.socket_responds { "yes" } else { "no" }
        );
        if report.status != AgentStatusKind::Stopped && report.status != AgentStatusKind::Running {
            println!("Detail: {}", report.message);
        }
    }
    Ok(())
}

/// Single-quotes a string safely for POSIX shells.
fn shell_quote_single(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Returns the effective socket path from `state.json` when present, or the resolved
/// default/overridden socket path when the runtime directory or state file does not yet exist.
///
/// Validates the runtime directory when it exists and validates the selected socket path (type,
/// owner, and parent directory) when the socket exists, propagating inspection and state errors.
pub fn resolve_effective_socket_path(paths: &RuntimePaths) -> Result<PathBuf> {
    match std::fs::symlink_metadata(&paths.runtime_dir) {
        Ok(_) => ensure_runtime_dir(&paths.runtime_dir)?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(paths.socket_path.clone());
        }
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "Failed to inspect runtime directory: {}",
                    paths.runtime_dir.display()
                )
            });
        }
    }

    let socket_path = match read_state(paths)? {
        Some(state) => state.socket_path,
        None => paths.socket_path.clone(),
    };

    match std::fs::symlink_metadata(&socket_path) {
        Ok(meta) => {
            if !meta.file_type().is_socket() {
                bail!(
                    "Socket path is not a Unix domain socket (or is a symlink): {}",
                    socket_path.display()
                );
            }
            let uid = current_uid();
            if meta.uid() != uid {
                bail!(
                    "Socket {} is owned by UID {}, expected UID {}",
                    socket_path.display(),
                    meta.uid(),
                    uid
                );
            }
            verify_socket_parent(&socket_path)?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| {
                format!("Failed to inspect socket path: {}", socket_path.display())
            });
        }
    }

    Ok(socket_path)
}

/// Prints the effective SSH agent socket path to stdout.
pub fn print_socket_path(paths: &RuntimePaths) -> Result<()> {
    println!("{}", resolve_effective_socket_path(paths)?.display());
    Ok(())
}

/// Formats `export SSH_AUTH_SOCK='...'` using the active state's socket path when present, or the
/// resolved default/overridden socket path otherwise.
pub fn format_env_export(paths: &RuntimePaths) -> Result<String> {
    let socket_path = resolve_effective_socket_path(paths)?;
    Ok(format!(
        "export SSH_AUTH_SOCK={}",
        shell_quote_single(&socket_path.to_string_lossy())
    ))
}

/// Prints the shell export command for `SSH_AUTH_SOCK` to stdout.
pub fn print_env(paths: &RuntimePaths) -> Result<()> {
    println!("{}", format_env_export(paths)?);
    Ok(())
}

/// Start the agent in a background process using a single-writer readiness protocol.
///
/// The parent acquires `agent.lock`, verifies no live socket exists, hands off the open lock file
/// description to the spawned `start --fg` child via `VC_LOCK_FD`, and waits for the child to
/// publish fresh matching `state.json` after authenticating and binding the socket.
pub fn start_agent_background(
    config_file: Option<String>,
    paths: &RuntimePaths,
    runtime_dir_override: Option<&Path>,
    socket_override: Option<&Path>,
) -> Result<()> {
    ensure_runtime_paths(paths)?;
    if let Some(legacy) = detect_legacy_agent() {
        if legacy.socket_live {
            bail!("{}", legacy.message);
        }
        warn!("{}", legacy.message);
    }

    let lock =
        AgentLock::try_acquire_with_retry(paths, Duration::from_millis(200))?.ok_or_else(|| {
            anyhow!(
                "Agent is already running or starting (lock held on {}). Use 'stop' first.",
                paths.lock_path.display()
            )
        })?;

    if is_socket_live(&paths.socket_path)? {
        return Err(anyhow!(
            "Agent socket {} already has a live listener. Use 'stop' first.",
            paths.socket_path.display()
        ));
    }

    // Fail fast on invalid configuration before spawning the background child.
    let _ = Config::load(&config_file)
        .context("Failed to load configuration from file or environment variables")?;

    info!("Starting agent in background...");

    let exe_path = std::env::current_exe().context("Failed to get current executable path")?;
    let lock_fd = lock.prepare_for_exec()?;

    let mut cmd = Command::new(&exe_path);
    if let Some(dir) = runtime_dir_override {
        cmd.arg("--runtime-dir").arg(dir);
    }
    if let Some(sock) = socket_override {
        cmd.arg("--socket").arg(sock);
    }
    cmd.arg("start").arg("--fg");

    if let Some(config_file) = config_file {
        cmd.arg("--config").arg(config_file);
    }

    cmd.env("VC_DAEMON_CHILD", "1")
        .env(LOCK_FD_ENV, lock_fd.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let mut child: Child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            let _ = lock.restore_cloexec();
            return Err(err).context("Failed to spawn agent process");
        }
    };

    // Parent drops its handle; the child holds the inherited open file description for its lifetime.
    drop(lock);

    let state = wait_for_child_ready(&mut child, paths, READINESS_TIMEOUT)?;
    info!(
        "Agent started with PID {} on {}",
        state.pid,
        state.socket_path.display()
    );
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
    use std::os::unix::fs::DirBuilderExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn short_test_dir() -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let tag = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock before epoch")
            .subsec_nanos()
            & 0xfffff;
        // Keep test paths short under /tmp so Unix domain sockets stay well below SUN_LEN on macOS.
        PathBuf::from(format!("/tmp/vc-p-{}-{tag:x}-{seq}", std::process::id()))
    }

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

    #[test]
    fn test_wait_for_child_ready_fails_on_early_exit_and_ignores_stale_state() {
        let base = short_test_dir();
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&base)
            .unwrap();
        let paths = resolve_runtime_paths(Some(&base), None).unwrap();

        // Write stale state with a different PID so it cannot cause a false-ready result.
        let stale = AgentState {
            pid: 999_999,
            process_start_time: 1,
            executable_id: "0:0".to_string(),
            socket_path: paths.socket_path.clone(),
            runtime_dir: paths.runtime_dir.clone(),
            started_at: 1,
            version: "0.0.0".to_string(),
        };
        write_state_atomic(&paths, &stale).unwrap();

        let mut child = Command::new("sh")
            .arg("-c")
            .arg("exit 1")
            .spawn()
            .expect("spawn sh");
        let err = wait_for_child_ready(&mut child, &paths, Duration::from_secs(2))
            .expect_err("early child exit must fail readiness check");
        assert!(err.to_string().contains("exited before becoming ready"));

        let _ = std::fs::remove_dir_all(&base);
    }

    fn spawn_fake_agent(response: Option<&'static [u8]>, delay: Duration) -> (PathBuf, PathBuf) {
        let base = short_test_dir();
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&base)
            .unwrap();
        let sock = base.join("agent.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req = [0u8; 5];
                let _ = stream.read_exact(&mut req);
                if !delay.is_zero() {
                    std::thread::sleep(delay);
                }
                if let Some(bytes) = response {
                    let _ = stream.write_all(bytes);
                }
            }
        });
        (base, sock)
    }

    #[test]
    fn test_probe_ssh_agent_parses_protocol_responses() {
        // SSH2_AGENT_IDENTITIES_ANSWER (type 12) with 0 identities: len=5, type=12, count=0.
        let (b1, s1) = spawn_fake_agent(
            Some(&[0x00, 0x00, 0x00, 0x05, 12, 0x00, 0x00, 0x00, 0x00]),
            Duration::ZERO,
        );
        assert_eq!(probe_ssh_agent(&s1), ProbeResult::Alive);
        let _ = std::fs::remove_dir_all(&b1);

        // SSH_AGENT_FAILURE (type 5): len=1, type=5.
        let (b2, s2) = spawn_fake_agent(Some(&[0x00, 0x00, 0x00, 0x01, 5]), Duration::ZERO);
        assert_eq!(probe_ssh_agent(&s2), ProbeResult::Failure);
        let _ = std::fs::remove_dir_all(&b2);

        // SSH2_AGENTC_SIGN_REQUEST (type 13) is a client request, not a valid identities answer.
        let (b3, s3) = spawn_fake_agent(Some(&[0x00, 0x00, 0x00, 0x01, 13]), Duration::ZERO);
        assert_eq!(probe_ssh_agent(&s3), ProbeResult::Failure);
        let _ = std::fs::remove_dir_all(&b3);

        // Immediate EOF without response.
        let (b4, s4) = spawn_fake_agent(None, Duration::ZERO);
        assert_eq!(probe_ssh_agent(&s4), ProbeResult::Failure);
        let _ = std::fs::remove_dir_all(&b4);

        // Hanging listener times out cleanly.
        let (b5, s5) = spawn_fake_agent(
            Some(&[0x00, 0x00, 0x00, 0x05, 12, 0x00, 0x00, 0x00, 0x00]),
            PROBE_TIMEOUT + Duration::from_millis(400),
        );
        assert_eq!(probe_ssh_agent(&s5), ProbeResult::Failure);
        let _ = std::fs::remove_dir_all(&b5);

        // Missing socket.
        assert_eq!(
            probe_ssh_agent(Path::new("/tmp/vc-nonexistent-probe.sock")),
            ProbeResult::Unreachable
        );
    }

    #[test]
    fn test_signal_if_verified_refuses_mismatched_identity_and_invalid_pid() {
        assert!(send_signal(0, libc::SIGTERM).is_err());
        assert!(send_signal(-1, libc::SIGTERM).is_err());

        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id() as i32;
        let real_id = read_process_identity(pid).unwrap().unwrap();

        // Wrong start time must refuse to signal.
        let err = signal_if_verified(pid, real_id.start_time + 1, &real_id.executable_id, 0)
            .expect_err("mismatched identity must fail closed");
        assert!(err.to_string().contains("possible PID reuse"));

        // Matching identity succeeds with signal 0 (no-op liveness probe).
        assert!(signal_if_verified(pid, real_id.start_time, &real_id.executable_id, 0).unwrap());

        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn test_status_reports_stopped_stale_and_running() {
        let base = short_test_dir();
        let paths = resolve_runtime_paths(Some(&base), None).unwrap();

        // Stopped when runtime dir does not exist.
        assert_eq!(
            query_agent_status(&paths).unwrap().status,
            AgentStatusKind::Stopped
        );

        // Stale when dead state.json exists.
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&base)
            .unwrap();
        let stale = AgentState {
            pid: 999_999,
            process_start_time: 1,
            executable_id: "0:0".to_string(),
            socket_path: paths.socket_path.clone(),
            runtime_dir: paths.runtime_dir.clone(),
            started_at: 1,
            version: "0.0.0".to_string(),
        };
        write_state_atomic(&paths, &stale).unwrap();
        assert_eq!(
            query_agent_status(&paths).unwrap().status,
            AgentStatusKind::Stale
        );

        // Running when lock is held, identity matches, and fake agent responds to probe.
        let _lock = AgentLock::try_acquire(&paths).unwrap().unwrap();
        let sock_listener = std::os::unix::net::UnixListener::bind(&paths.socket_path).unwrap();
        let probe_thread = std::thread::spawn(move || {
            use std::io::{Read, Write};
            if let Ok((mut stream, _)) = sock_listener.accept() {
                let mut req = [0u8; 5];
                let _ = stream.read_exact(&mut req);
                let _ = stream.write_all(&[0x00, 0x00, 0x00, 0x05, 12, 0x00, 0x00, 0x00, 0x00]);
            }
        });
        let id = current_process_identity().unwrap();
        let live = AgentState {
            pid: std::process::id() as i32,
            process_start_time: id.start_time,
            executable_id: id.executable_id,
            socket_path: paths.socket_path.clone(),
            runtime_dir: paths.runtime_dir.clone(),
            started_at: current_unix_timestamp(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        };
        write_state_atomic(&paths, &live).unwrap();
        let report = query_agent_status(&paths).unwrap();
        probe_thread.join().unwrap();
        assert_eq!(report.status, AgentStatusKind::Running);
        assert_eq!(report.pid, Some(live.pid));
        assert!(report.lock_held);
        assert!(report.socket_responds);

        // Corrupt state.json reports Stale.
        std::fs::write(&paths.state_path, "{not json").unwrap();
        assert_eq!(
            query_agent_status(&paths).unwrap().status,
            AgentStatusKind::Stale
        );

        // Missing state.json with held lock / socket reports Stale.
        std::fs::remove_file(&paths.state_path).unwrap();
        assert_eq!(
            query_agent_status(&paths).unwrap().status,
            AgentStatusKind::Stale
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_wait_for_child_ready_succeeds_and_times_out() {
        let base = short_test_dir();
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&base)
            .unwrap();
        let paths = resolve_runtime_paths(Some(&base), None).unwrap();

        // Happy path: child is alive, socket exists, state matches child PID and identity.
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let child_pid = child.id() as i32;
        let child_id = read_process_identity(child_pid).unwrap().unwrap();
        let _listener = std::os::unix::net::UnixListener::bind(&paths.socket_path).unwrap();
        let state = AgentState {
            pid: child_pid,
            process_start_time: child_id.start_time,
            executable_id: child_id.executable_id,
            socket_path: paths.socket_path.clone(),
            runtime_dir: paths.runtime_dir.clone(),
            started_at: current_unix_timestamp(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        };
        write_state_atomic(&paths, &state).unwrap();
        let ready = wait_for_child_ready(&mut child, &paths, Duration::from_secs(2))
            .expect("matching live state should pass readiness check");
        assert_eq!(ready, state);
        child.kill().unwrap();
        child.wait().unwrap();

        // Timeout path: hung child never publishes state and is killed on timeout.
        std::fs::remove_file(&paths.state_path).unwrap();
        let mut hung = Command::new("sleep").arg("30").spawn().unwrap();
        let err = wait_for_child_ready(&mut hung, &paths, Duration::from_millis(120))
            .expect_err("hung child should time out");
        assert!(err.to_string().contains("Timed out"));
        assert!(hung.try_wait().unwrap().is_some());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_stop_agent_lifecycle_and_safety_guards() {
        let base = short_test_dir();
        let paths = resolve_runtime_paths(Some(&base), None).unwrap();

        // Idempotent when runtime dir does not exist.
        stop_agent(&paths).expect("stop with missing runtime dir should succeed");

        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&base)
            .unwrap();
        // Idempotent when empty/stopped.
        stop_agent(&paths).expect("stop when already stopped should succeed");

        // Refuses to unlink a live socket when state.json is missing.
        let listener = std::os::unix::net::UnixListener::bind(&paths.socket_path).unwrap();
        assert!(stop_agent(&paths).is_err());
        assert!(paths.socket_path.exists());
        drop(listener);

        // Refuses to signal on mismatched process identity (leaves state intact).
        let mut decoy = Command::new("sleep").arg("30").spawn().unwrap();
        let decoy_pid = decoy.id() as i32;
        let decoy_id = read_process_identity(decoy_pid).unwrap().unwrap();
        let wrong_state = AgentState {
            pid: decoy_pid,
            process_start_time: decoy_id.start_time + 1,
            executable_id: decoy_id.executable_id.clone(),
            socket_path: paths.socket_path.clone(),
            runtime_dir: paths.runtime_dir.clone(),
            started_at: current_unix_timestamp(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        };
        write_state_atomic(&paths, &wrong_state).unwrap();
        assert!(stop_agent(&paths).is_err());
        assert!(read_state(&paths).unwrap().is_some());
        assert!(decoy.try_wait().unwrap().is_none());

        // Refuses to clean up state/socket while agent.lock is held.
        let lock = AgentLock::try_acquire(&paths).unwrap().unwrap();
        let dead_state = AgentState {
            pid: 999_999,
            process_start_time: 1,
            executable_id: "0:0".to_string(),
            socket_path: paths.socket_path.clone(),
            runtime_dir: paths.runtime_dir.clone(),
            started_at: 1,
            version: "0.0.0".to_string(),
        };
        write_state_atomic(&paths, &dead_state).unwrap();
        assert!(stop_agent(&paths).is_err());
        assert!(read_state(&paths).unwrap().is_some());
        drop(lock);

        // Cleanly stops verified child, removes state.json and dead socket, keeps agent.lock.
        let real_state = AgentState {
            pid: decoy_pid,
            process_start_time: decoy_id.start_time,
            executable_id: decoy_id.executable_id,
            socket_path: paths.socket_path.clone(),
            runtime_dir: paths.runtime_dir.clone(),
            started_at: current_unix_timestamp(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        };
        write_state_atomic(&paths, &real_state).unwrap();
        stop_agent(&paths).expect("stop on verified child should succeed");
        assert!(decoy.wait().is_ok());
        assert!(!paths.state_path.exists());
        assert!(!paths.socket_path.exists());
        assert!(paths.lock_path.exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_format_env_export_quotes_paths() {
        let paths = resolve_runtime_paths(
            Some(Path::new("/tmp/vc-dir")),
            Some(Path::new("/tmp/it's a dir/agent.sock")),
        )
        .unwrap();
        assert_eq!(
            format_env_export(&paths).unwrap(),
            "export SSH_AUTH_SOCK='/tmp/it'\\''s a dir/agent.sock'"
        );
    }

    #[test]
    fn test_resolve_effective_socket_path_prefers_state() {
        let base = short_test_dir();
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&base)
            .unwrap();
        let paths = resolve_runtime_paths(Some(&base), None).unwrap();

        // Falls back to resolved default when state.json is absent.
        assert_eq!(
            resolve_effective_socket_path(&paths).unwrap(),
            paths.socket_path
        );

        // Prefers socket_path recorded in state.json when present.
        let custom_sock = base.join("custom.sock");
        let state = AgentState {
            pid: std::process::id() as i32,
            process_start_time: 1,
            executable_id: "1:1".to_string(),
            socket_path: custom_sock.clone(),
            runtime_dir: paths.runtime_dir.clone(),
            started_at: 1,
            version: env!("CARGO_PKG_VERSION").to_string(),
        };
        write_state_atomic(&paths, &state).unwrap();
        assert_eq!(resolve_effective_socket_path(&paths).unwrap(), custom_sock);

        // Fails closed when state.json is invalid instead of falling back.
        std::fs::write(&paths.state_path, "{ invalid json").unwrap();
        assert!(resolve_effective_socket_path(&paths).is_err());

        // Fails closed when the selected path is not a Unix domain socket.
        std::fs::remove_file(&paths.state_path).unwrap();
        std::fs::write(&paths.socket_path, "not a socket").unwrap();
        assert!(resolve_effective_socket_path(&paths).is_err());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_stop_agent_removes_recorded_custom_socket() {
        let base = short_test_dir();
        let paths = resolve_runtime_paths(Some(&base), None).unwrap();
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&base)
            .unwrap();

        let custom_sock = base.join("custom.sock");
        let listener = std::os::unix::net::UnixListener::bind(&custom_sock).unwrap();
        drop(listener);
        assert!(custom_sock.exists());

        let state = AgentState {
            pid: 999_999,
            process_start_time: 1,
            executable_id: "0:0".to_string(),
            socket_path: custom_sock.clone(),
            runtime_dir: paths.runtime_dir.clone(),
            started_at: 1,
            version: env!("CARGO_PKG_VERSION").to_string(),
        };
        write_state_atomic(&paths, &state).unwrap();

        stop_agent(&paths).expect("stop should clean up state and recorded custom socket");
        assert!(!paths.state_path.exists());
        assert!(!custom_sock.exists());
        assert!(paths.lock_path.exists());

        let _ = std::fs::remove_dir_all(&base);
    }
}
