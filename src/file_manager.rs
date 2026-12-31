use anyhow::{Context, Result, bail};
use log::debug;
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Socket filename placed inside the session directory by default.
pub const SOCKET_FILENAME: &str = "agent.sock";
/// State filename placed inside the session directory.
pub const STATE_FILENAME: &str = "state.json";
/// Advisory lock filename placed inside the session directory.
pub const LOCK_FILENAME: &str = "agent.lock";
/// Subdirectory name under `$XDG_RUNTIME_DIR`.
pub const RUNTIME_SUBDIR: &str = "vault-conductor";
/// Internal environment variable carrying an inherited `agent.lock` fd from parent to child.
pub const LOCK_FD_ENV: &str = "VC_LOCK_FD";

/// Resolved runtime paths for a single agent instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePaths {
    /// Owner-only (`0700`) directory holding `agent.lock`, `state.json`, and the default socket.
    pub runtime_dir: PathBuf,
    /// Effective Unix domain socket path for the SSH agent.
    pub socket_path: PathBuf,
    /// Path to `state.json` inside `runtime_dir`.
    pub state_path: PathBuf,
    /// Path to `agent.lock` inside `runtime_dir`.
    pub lock_path: PathBuf,
}

/// Returns the effective Unix user ID of the current process.
pub fn current_uid() -> u32 {
    unsafe { libc::geteuid() }
}

/// Verifies with `symlink_metadata` that `path` is a real directory owned by `expected_uid`
/// with permissions matching `required_mode` (or no group/other bits when `exact` is false).
fn verify_dir_permissions(
    path: &Path,
    expected_uid: u32,
    required_mode: u32,
    exact: bool,
    label: &str,
) -> Result<()> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("Failed to inspect {label}: {}", path.display()))?;

    if !metadata.file_type().is_dir() {
        bail!(
            "{label} is not a directory (or is a symlink): {}",
            path.display()
        );
    }

    if metadata.uid() != expected_uid {
        bail!(
            "{label} {} is owned by UID {}, expected UID {}",
            path.display(),
            metadata.uid(),
            expected_uid
        );
    }

    let mode = metadata.permissions().mode() & 0o7777;
    if exact {
        if mode != required_mode {
            bail!(
                "{label} {} has permissions {:04o}; expected {:04o}",
                path.display(),
                mode,
                required_mode
            );
        }
    } else if mode & 0o077 != 0 {
        bail!(
            "{label} {} has permissions {:04o}; group and other permissions must be unset",
            path.display(),
            mode
        );
    }

    Ok(())
}

/// Resolves the default session directory from `xdg_runtime_dir` or falls back to `/tmp/vc-<uid>`.
fn resolve_default_runtime_dir(xdg_runtime_dir: Option<&OsStr>, uid: u32) -> Result<PathBuf> {
    if let Some(xdg) = xdg_runtime_dir
        && !xdg.is_empty()
    {
        let xdg_path = Path::new(xdg);
        if !xdg_path.is_absolute() {
            bail!(
                "XDG_RUNTIME_DIR must be an absolute path, got: {}",
                xdg_path.display()
            );
        }
        verify_dir_permissions(xdg_path, uid, 0o700, false, "XDG_RUNTIME_DIR")?;
        return Ok(xdg_path.join(RUNTIME_SUBDIR));
    }

    Ok(PathBuf::from(format!("/tmp/vc-{uid}")))
}

/// Converts a relative path override into an absolute path using the current working directory.
fn absolutize_path(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()
            .context("Failed to determine current working directory")?
            .join(path))
    }
}

/// Normalizes a path lexically by resolving `.` and `..` components without filesystem access.
fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;

    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Resolves runtime, socket, state, and lock paths using optional CLI overrides.
///
/// Precedence:
/// - `--runtime-dir` overrides the session directory (`agent.lock`, `state.json`, default socket).
/// - `--socket` overrides only the socket path; `agent.lock` and `state.json` remain in the
///   resolved runtime directory.
pub fn resolve_runtime_paths(
    runtime_dir_override: Option<&Path>,
    socket_override: Option<&Path>,
) -> Result<RuntimePaths> {
    let runtime_dir = match runtime_dir_override {
        Some(dir) => {
            if dir.as_os_str().is_empty() {
                bail!("--runtime-dir must not be empty");
            }
            absolutize_path(dir)?
        }
        None => {
            let xdg = std::env::var_os("XDG_RUNTIME_DIR");
            resolve_default_runtime_dir(xdg.as_deref(), current_uid())?
        }
    };

    let socket_path = match socket_override {
        Some(sock) => {
            if sock.as_os_str().is_empty() {
                bail!("--socket must not be empty");
            }
            absolutize_path(sock)?
        }
        None => runtime_dir.join(SOCKET_FILENAME),
    };

    let state_path = runtime_dir.join(STATE_FILENAME);
    let lock_path = runtime_dir.join(LOCK_FILENAME);
    let norm_socket = normalize_lexical(&socket_path);
    if norm_socket == normalize_lexical(&state_path) || norm_socket == normalize_lexical(&lock_path)
    {
        bail!(
            "--socket path {} must not collide with state or lock file",
            socket_path.display()
        );
    }

    Ok(RuntimePaths {
        state_path,
        lock_path,
        runtime_dir,
        socket_path,
    })
}

/// Creates `runtime_dir` with mode `0700` if absent, then verifies it is a non-symlink directory
/// owned by the current effective UID with exact mode `0700`. Fails closed on any mismatch.
pub fn ensure_runtime_dir(runtime_dir: &Path) -> Result<()> {
    match fs::symlink_metadata(runtime_dir) {
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {
            DirBuilder::new()
                .mode(0o700)
                .create(runtime_dir)
                .with_context(|| {
                    format!(
                        "Failed to create runtime directory: {}",
                        runtime_dir.display()
                    )
                })?;
            // Tighten in case process umask masked any owner bit during creation.
            fs::set_permissions(runtime_dir, fs::Permissions::from_mode(0o700)).with_context(
                || {
                    format!(
                        "Failed to set permissions on runtime directory: {}",
                        runtime_dir.display()
                    )
                },
            )?;
        }
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "Failed to inspect runtime directory: {}",
                    runtime_dir.display()
                )
            });
        }
    }

    verify_dir_permissions(runtime_dir, current_uid(), 0o700, true, "runtime directory")
}

/// Verifies that the parent directory of `socket_path` exists, is a real directory owned by the
/// current effective UID, and has no group or other permission bits set.
pub fn verify_socket_parent(socket_path: &Path) -> Result<()> {
    let parent = socket_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .with_context(|| {
            format!(
                "Socket path has no parent directory: {}",
                socket_path.display()
            )
        })?;

    verify_dir_permissions(
        parent,
        current_uid(),
        0o700,
        false,
        "socket parent directory",
    )
}

/// Ensures the runtime directory exists with strict `0700` permissions and verifies the socket's
/// parent directory is owner-only.
pub fn ensure_runtime_paths(paths: &RuntimePaths) -> Result<()> {
    ensure_runtime_dir(&paths.runtime_dir)?;
    verify_socket_parent(&paths.socket_path)?;
    Ok(())
}

/// Maximum allowed size of `state.json` to reject corrupted or hostile files.
pub const MAX_STATE_FILE_BYTES: u64 = 64 * 1024;

/// Monotonic counter to keep temporary state filenames unique within a process.
static STATE_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Serialized runtime state published solely by the active foreground agent process.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentState {
    /// Process ID of the running agent (`> 0`).
    pub pid: i32,
    /// OS process start-time token used to guard against PID reuse.
    pub process_start_time: u64,
    /// Executable identity (`dev:ino` or canonical path) used alongside start time.
    pub executable_id: String,
    /// Effective Unix domain socket path bound by the agent.
    pub socket_path: PathBuf,
    /// Session runtime directory holding `state.json` and `agent.lock`.
    pub runtime_dir: PathBuf,
    /// Unix epoch timestamp (seconds) when the agent published this state.
    pub started_at: u64,
    /// Crate version of the agent binary.
    pub version: String,
}

/// Returns the current Unix timestamp in whole seconds.
pub fn current_unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Validates parsed `AgentState` fields before trusting them for discovery or signaling.
pub fn validate_agent_state(state: &AgentState) -> Result<()> {
    if state.pid <= 0 {
        bail!("Invalid PID in state file: {} (must be > 0)", state.pid);
    }
    if state.process_start_time == 0 {
        bail!("Invalid process_start_time in state file (must be > 0)");
    }
    if state.executable_id.trim().is_empty() {
        bail!("Invalid executable_id in state file (must not be empty)");
    }
    if state.socket_path.as_os_str().is_empty() {
        bail!("Invalid socket_path in state file (must not be empty)");
    }
    if state.runtime_dir.as_os_str().is_empty() {
        bail!("Invalid runtime_dir in state file (must not be empty)");
    }
    Ok(())
}

/// Reads and validates `state.json`, returning `Ok(None)` when absent.
pub fn read_state(paths: &RuntimePaths) -> Result<Option<AgentState>> {
    let state_path = &paths.state_path;
    let metadata = match fs::symlink_metadata(state_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| {
                format!("Failed to inspect state file at {}", state_path.display())
            });
        }
    };

    if !metadata.file_type().is_file() {
        bail!(
            "State file path is not a regular file (or is a symlink): {}",
            state_path.display()
        );
    }
    let uid = current_uid();
    if metadata.uid() != uid {
        bail!(
            "State file {} is owned by UID {}, expected UID {}",
            state_path.display(),
            metadata.uid(),
            uid
        );
    }
    if metadata.len() > MAX_STATE_FILE_BYTES {
        bail!(
            "State file {} exceeds maximum allowed size ({} bytes > {} bytes)",
            state_path.display(),
            metadata.len(),
            MAX_STATE_FILE_BYTES
        );
    }

    let content = fs::read_to_string(state_path)
        .with_context(|| format!("Failed to read state file at {}", state_path.display()))?;
    let state: AgentState = serde_json::from_str(&content)
        .with_context(|| format!("Failed to parse state file at {}", state_path.display()))?;
    validate_agent_state(&state)?;

    Ok(Some(state))
}

/// Atomically writes `state.json` via a uniquely named `0600` temp file, `sync_all`, and `rename`.
pub fn write_state_atomic(paths: &RuntimePaths, state: &AgentState) -> Result<()> {
    validate_agent_state(state)?;
    ensure_runtime_dir(&paths.runtime_dir)?;

    let serialized =
        serde_json::to_vec_pretty(state).context("Failed to serialize agent state to JSON")?;

    let seq = STATE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp_path = paths.runtime_dir.join(format!(
        ".{STATE_FILENAME}.tmp.{}.{nanos}.{seq}",
        std::process::id()
    ));

    let write_result = (|| -> Result<()> {
        let mut tmp_file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp_path)
            .with_context(|| {
                format!(
                    "Failed to create temporary state file at {}",
                    tmp_path.display()
                )
            })?;

        tmp_file
            .write_all(&serialized)
            .with_context(|| format!("Failed to write state data to {}", tmp_path.display()))?;
        tmp_file
            .sync_all()
            .with_context(|| format!("Failed to sync state file {}", tmp_path.display()))?;
        drop(tmp_file);

        fs::rename(&tmp_path, &paths.state_path).with_context(|| {
            format!(
                "Failed to atomically replace state file {}",
                paths.state_path.display()
            )
        })?;
        Ok(())
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }

    write_result?;
    debug!(
        "State file atomically written: {} (PID {})",
        paths.state_path.display(),
        state.pid
    );
    Ok(())
}

/// Removes `state.json` if it exists.
pub fn remove_state_file(paths: &RuntimePaths) -> Result<()> {
    remove_file(&paths.state_path, "state")
}

/// Removes `state.json` only if it matches `owned` (PID, start time, and executable ID).
pub fn remove_state_if_owned(paths: &RuntimePaths, owned: &AgentState) -> Result<()> {
    match read_state(paths)? {
        Some(existing)
            if existing.pid == owned.pid
                && existing.process_start_time == owned.process_start_time
                && existing.executable_id == owned.executable_id =>
        {
            remove_state_file(paths)
        }
        _ => Ok(()),
    }
}

/// Advisory lifetime lock backed by `flock(2)` on `<runtime_dir>/agent.lock`.
///
/// The lock file is intentionally never unlinked so concurrent processes always contend on the
/// same inode. The kernel automatically releases the lock if the holding process exits or crashes.
pub struct AgentLock(File);

impl AgentLock {
    /// Attempts a non-blocking exclusive lock on `agent.lock`.
    /// Returns `Ok(None)` when another process already holds the lock.
    pub fn try_acquire(paths: &RuntimePaths) -> Result<Option<Self>> {
        ensure_runtime_dir(&paths.runtime_dir)?;

        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&paths.lock_path)
            .with_context(|| {
                format!("Failed to open lock file at {}", paths.lock_path.display())
            })?;

        let metadata = file.metadata().with_context(|| {
            format!(
                "Failed to inspect lock file metadata at {}",
                paths.lock_path.display()
            )
        })?;
        if !metadata.file_type().is_file() {
            bail!(
                "Lock file path is not a regular file: {}",
                paths.lock_path.display()
            );
        }
        let uid = current_uid();
        if metadata.uid() != uid {
            bail!(
                "Lock file {} is owned by UID {}, expected UID {}",
                paths.lock_path.display(),
                metadata.uid(),
                uid
            );
        }
        let mode = metadata.permissions().mode() & 0o7777;
        if mode != 0o600 {
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .with_context(|| {
                    format!(
                        "Failed to tighten lock file permissions on {} from {:04o} to 0600",
                        paths.lock_path.display(),
                        mode
                    )
                })?;
        }

        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            Ok(Some(Self(file)))
        } else {
            let err = std::io::Error::last_os_error();
            match err.raw_os_error() {
                Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN => Ok(None),
                _ => Err(err).with_context(|| {
                    format!(
                        "Failed to acquire flock on lock file {}",
                        paths.lock_path.display()
                    )
                }),
            }
        }
    }

    /// Clears `FD_CLOEXEC` so a spawned child inherits the open file description holding the lock.
    pub fn prepare_for_exec(&self) -> Result<RawFd> {
        let fd = self.0.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags < 0 {
            return Err(std::io::Error::last_os_error())
                .context("Failed to read lock file descriptor flags");
        }
        let rc = unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error())
                .context("Failed to clear FD_CLOEXEC on lock file descriptor");
        }
        Ok(fd)
    }

    /// Restores `FD_CLOEXEC` on the lock file descriptor.
    pub fn restore_cloexec(&self) -> Result<()> {
        let fd = self.0.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags < 0 {
            return Err(std::io::Error::last_os_error())
                .context("Failed to read lock file descriptor flags");
        }
        let rc = unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error())
                .context("Failed to set FD_CLOEXEC on lock file descriptor");
        }
        Ok(())
    }

    /// Adopts a lock file descriptor inherited from a spawning parent process after verifying
    /// that its `(dev, ino)` matches `paths.lock_path` and that it is owned by the current UID.
    pub fn try_acquire_from_inherited_fd(paths: &RuntimePaths, fd: RawFd) -> Result<Option<Self>> {
        if fd < 0 {
            bail!("Invalid inherited lock file descriptor: {fd}");
        }
        ensure_runtime_dir(&paths.runtime_dir)?;

        // SAFETY: the caller passes the fd handed off via VC_LOCK_FD; wrapping it ensures it is
        // closed on error or drop.
        let file = unsafe { File::from_raw_fd(fd) };
        let fd_meta = file
            .metadata()
            .context("Failed to inspect inherited lock file descriptor")?;
        if !fd_meta.file_type().is_file() {
            bail!("Inherited lock fd does not refer to a regular file");
        }
        let uid = current_uid();
        if fd_meta.uid() != uid {
            bail!(
                "Inherited lock fd is owned by UID {}, expected UID {}",
                fd_meta.uid(),
                uid
            );
        }

        let path_meta = fs::symlink_metadata(&paths.lock_path).with_context(|| {
            format!(
                "Failed to inspect lock file path {}",
                paths.lock_path.display()
            )
        })?;
        if !path_meta.file_type().is_file()
            || path_meta.dev() != fd_meta.dev()
            || path_meta.ino() != fd_meta.ino()
        {
            bail!(
                "Inherited lock fd does not match lock file {}",
                paths.lock_path.display()
            );
        }

        let lock = Self(file);
        lock.restore_cloexec()?;

        // Confirm the exclusive flock is held on this open file description.
        let rc = unsafe { libc::flock(lock.0.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            Ok(Some(lock))
        } else {
            let err = std::io::Error::last_os_error();
            match err.raw_os_error() {
                Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN => Ok(None),
                _ => Err(err).context("Failed to verify flock on inherited lock fd"),
            }
        }
    }

    /// Attempts to acquire `agent.lock`, retrying briefly if another process (such as a `status`
    /// probe) holds it transiently. Returns `Ok(None)` if the lock remains held past `timeout`.
    pub fn try_acquire_with_retry(
        paths: &RuntimePaths,
        timeout: std::time::Duration,
    ) -> Result<Option<Self>> {
        let deadline = std::time::Instant::now() + timeout;
        let poll_interval = std::time::Duration::from_millis(5);
        loop {
            if let Some(lock) = Self::try_acquire(paths)? {
                return Ok(Some(lock));
            }
            if std::time::Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(poll_interval);
        }
    }

    /// Probes whether another process currently holds `agent.lock` without unlinking it.
    pub fn is_locked(paths: &RuntimePaths) -> Result<bool> {
        Ok(Self::try_acquire(paths)?.is_none())
    }
}

/// Checks whether `socket_path` is a Unix socket owned by the current effective UID with a live
/// listener. Fails closed if the path is not a socket, is a symlink, is foreign-owned, or returns
/// an unexpected connect error.
pub fn is_socket_live(socket_path: &Path) -> Result<bool> {
    let metadata = match fs::symlink_metadata(socket_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "Failed to inspect socket path metadata at {}",
                    socket_path.display()
                )
            });
        }
    };

    if !metadata.file_type().is_socket() {
        bail!(
            "Socket path is not a Unix domain socket (or is a symlink): {}",
            socket_path.display()
        );
    }
    let uid = current_uid();
    if metadata.uid() != uid {
        bail!(
            "Socket {} is owned by UID {}, expected UID {}",
            socket_path.display(),
            metadata.uid(),
            uid
        );
    }

    match connect_unix_with_timeout(socket_path, std::time::Duration::from_secs(2)) {
        Ok(_stream) => Ok(true),
        Err(err) if err.kind() == ErrorKind::ConnectionRefused => Ok(false),
        Err(err) => Err(err).with_context(|| {
            format!(
                "Failed to probe existing socket at {}",
                socket_path.display()
            )
        }),
    }
}

/// Connects to a Unix domain socket with `SO_SNDTIMEO` applied before `connect(2)`.
///
/// On Linux, a blocking `connect(2)` waits when the listener's accept queue is full unless
/// `SO_SNDTIMEO` bounds the wait.
pub fn connect_unix_with_timeout(
    socket_path: &Path,
    timeout: std::time::Duration,
) -> std::io::Result<std::os::unix::net::UnixStream> {
    use std::os::fd::OwnedFd;
    use std::os::unix::ffi::OsStrExt;

    let path_bytes = socket_path.as_os_str().as_bytes();
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if path_bytes.len() >= addr.sun_path.len() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "Socket path exceeds sun_path limit ({} >= {} bytes): {}",
                path_bytes.len(),
                addr.sun_path.len(),
                socket_path.display()
            ),
        ));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (dst, src) in addr.sun_path.iter_mut().zip(path_bytes.iter()) {
        *dst = *src as libc::c_char;
    }

    #[cfg(target_os = "linux")]
    let raw_fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    #[cfg(not(target_os = "linux"))]
    let raw_fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if raw_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `raw_fd` is a newly created, uniquely owned socket descriptor.
    let owned_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    #[cfg(not(target_os = "linux"))]
    {
        let flags = unsafe { libc::fcntl(owned_fd.as_raw_fd(), libc::F_GETFD) };
        if flags < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if unsafe {
            libc::fcntl(
                owned_fd.as_raw_fd(),
                libc::F_SETFD,
                flags | libc::FD_CLOEXEC,
            )
        } < 0
        {
            return Err(std::io::Error::last_os_error());
        }
    }

    let tv = libc::timeval {
        tv_sec: timeout.as_secs() as libc::time_t,
        tv_usec: 0,
    };
    let rc = unsafe {
        libc::setsockopt(
            owned_fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDTIMEO,
            (&tv as *const libc::timeval).cast::<libc::c_void>(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }

    let addr_len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
    let connect_rc = unsafe {
        libc::connect(
            owned_fd.as_raw_fd(),
            (&addr as *const libc::sockaddr_un).cast::<libc::sockaddr>(),
            addr_len,
        )
    };
    if connect_rc < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(std::os::unix::net::UnixStream::from(owned_fd))
    }
}

/// Safely removes a dead Unix socket owned by the current effective UID.
///
/// Refuses to unlink symlinks, non-sockets, foreign-owned paths, or sockets with a live listener.
pub fn remove_dead_socket_safe(socket_path: &Path) -> Result<()> {
    if is_socket_live(socket_path)? {
        bail!(
            "Agent socket {} already has a live listener; refusing to unlink",
            socket_path.display()
        );
    }
    match fs::symlink_metadata(socket_path) {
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
            fs::remove_file(socket_path).with_context(|| {
                format!("Failed to remove dead socket at {}", socket_path.display())
            })?;
            debug!("Dead socket removed: {}", socket_path.display());
            Ok(())
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| {
            format!(
                "Failed to inspect socket path before removal: {}",
                socket_path.display()
            )
        }),
    }
}

/// Transitional paths used by pre-upgrade versions (`/tmp/vc-$USER-ssh-agent.{pid,sock}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyAgentPaths {
    /// Legacy PID file path.
    pub pid_path: PathBuf,
    /// Legacy Unix domain socket path.
    pub socket_path: PathBuf,
}

/// Result of a read-only check for pre-upgrade legacy runtime files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyDetection {
    /// Actionable message describing what was found and how to migrate.
    pub message: String,
    /// Whether the legacy socket accepted a connection (indicating a live pre-upgrade agent).
    pub socket_live: bool,
}

/// Builds legacy `/tmp/vc-<user>-ssh-agent.{pid,sock}` paths when `user` is non-empty and safe.
pub fn legacy_agent_paths_for_user(user: &str) -> Option<LegacyAgentPaths> {
    if user.is_empty() || user.contains('/') || user.contains('\0') {
        return None;
    }
    Some(LegacyAgentPaths {
        pid_path: PathBuf::from(format!("/tmp/vc-{user}-ssh-agent.pid")),
        socket_path: PathBuf::from(format!("/tmp/vc-{user}-ssh-agent.sock")),
    })
}

/// Performs a read-only check for pre-upgrade agent files owned by the current effective UID.
/// Never signals processes or unlinks legacy files.
pub fn detect_legacy_agent_in(legacy: &LegacyAgentPaths) -> Option<LegacyDetection> {
    let uid = current_uid();
    let pid_present = fs::symlink_metadata(&legacy.pid_path)
        .map(|meta| meta.file_type().is_file() && meta.uid() == uid)
        .unwrap_or(false);
    let sock_present = fs::symlink_metadata(&legacy.socket_path)
        .map(|meta| meta.file_type().is_socket() && meta.uid() == uid)
        .unwrap_or(false);

    if !pid_present && !sock_present {
        return None;
    }

    let socket_live = if sock_present {
        is_socket_live(&legacy.socket_path).unwrap_or(false)
    } else {
        false
    };

    let message = if socket_live {
        format!(
            "Detected a live legacy agent socket at {}. Stop the pre-upgrade agent before starting this version.",
            legacy.socket_path.display()
        )
    } else {
        format!(
            "Detected leftover legacy agent file(s) ({}, {}). Remove them after confirming the pre-upgrade agent is stopped.",
            legacy.pid_path.display(),
            legacy.socket_path.display()
        )
    };

    Some(LegacyDetection {
        message,
        socket_live,
    })
}

/// Checks for pre-upgrade `/tmp/vc-$USER-ssh-agent.{pid,sock}` files owned by the current UID.
pub fn detect_legacy_agent() -> Option<LegacyDetection> {
    let user = std::env::var("USER").ok()?;
    let legacy = legacy_agent_paths_for_user(&user)?;
    detect_legacy_agent_in(&legacy)
}

/// Remove file if it exists.
pub fn remove_file(path: &Path, what: &str) -> Result<()> {
    if fs::symlink_metadata(path).is_ok() {
        fs::remove_file(path)
            .with_context(|| format!("Failed to remove {} file at {}", what, path.display()))?;
        debug!("{} file removed: {}", what, path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::os::unix::fs::symlink;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_test_dir(_name: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let tag = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before epoch")
            .subsec_nanos()
            & 0xfffff;
        // Keep test paths short under /tmp so Unix domain sockets stay well below SUN_LEN on macOS.
        PathBuf::from(format!("/tmp/vc-f-{}-{tag:x}-{seq}", std::process::id()))
    }

    #[test]
    fn test_resolve_default_runtime_dir_without_xdg() {
        let uid = current_uid();
        let dir = resolve_default_runtime_dir(None, uid).unwrap();
        assert_eq!(dir, PathBuf::from(format!("/tmp/vc-{uid}")));

        let empty = OsString::new();
        let dir = resolve_default_runtime_dir(Some(empty.as_os_str()), uid).unwrap();
        assert_eq!(dir, PathBuf::from(format!("/tmp/vc-{uid}")));
    }

    #[test]
    fn test_resolve_default_runtime_dir_with_valid_xdg() {
        let xdg = unique_test_dir("xdg");
        DirBuilder::new().mode(0o700).create(&xdg).unwrap();
        let uid = current_uid();

        let dir = resolve_default_runtime_dir(Some(xdg.as_os_str()), uid).unwrap();
        assert_eq!(dir, xdg.join(RUNTIME_SUBDIR));

        let _ = fs::remove_dir_all(&xdg);
    }

    #[test]
    fn test_resolve_default_runtime_dir_rejects_relative_and_loose_xdg() {
        let uid = current_uid();
        assert!(resolve_default_runtime_dir(Some(OsStr::new("relative/dir")), uid).is_err());

        let loose = unique_test_dir("xdg-loose");
        fs::create_dir(&loose).unwrap();
        fs::set_permissions(&loose, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(resolve_default_runtime_dir(Some(loose.as_os_str()), uid).is_err());
        let _ = fs::remove_dir_all(&loose);
    }

    #[test]
    fn test_ensure_runtime_dir_creates_0700_and_rejects_bad_entries() {
        let base = unique_test_dir("runtime");
        fs::create_dir_all(&base).unwrap();

        let good = base.join("good");
        ensure_runtime_dir(&good).expect("should create 0700 runtime dir");
        let mode = fs::symlink_metadata(&good).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o700);
        ensure_runtime_dir(&good).expect("should accept existing 0700 runtime dir");

        let loose = base.join("loose");
        fs::create_dir(&loose).unwrap();
        fs::set_permissions(&loose, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(ensure_runtime_dir(&loose).is_err());

        let link = base.join("link");
        symlink(&good, &link).unwrap();
        assert!(ensure_runtime_dir(&link).is_err());

        let file = base.join("file");
        fs::write(&file, "not a dir").unwrap();
        assert!(ensure_runtime_dir(&file).is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_resolve_runtime_paths_absolutizes_relative_overrides() {
        let cwd = std::env::current_dir().unwrap();
        let rel_dir = Path::new("nonexistent-vc-runtime-dir");
        let rel_sock = Path::new("nested/custom.sock");
        let paths = resolve_runtime_paths(Some(rel_dir), Some(rel_sock)).unwrap();

        assert!(paths.runtime_dir.is_absolute());
        assert_eq!(paths.runtime_dir, cwd.join(rel_dir));
        assert!(paths.socket_path.is_absolute());
        assert_eq!(paths.socket_path, cwd.join(rel_sock));
        assert_eq!(paths.state_path, cwd.join(rel_dir).join(STATE_FILENAME));
        assert_eq!(paths.lock_path, cwd.join(rel_dir).join(LOCK_FILENAME));
    }

    #[test]
    fn test_resolve_runtime_paths_rejects_state_and_lock_collisions() {
        let dir = Path::new("/tmp/vc-collision-test");
        assert!(resolve_runtime_paths(Some(dir), Some(&dir.join(STATE_FILENAME))).is_err());
        assert!(resolve_runtime_paths(Some(dir), Some(&dir.join(LOCK_FILENAME))).is_err());
        assert!(
            resolve_runtime_paths(
                Some(dir),
                Some(Path::new("/tmp/vc-collision-test/./sub/../state.json"))
            )
            .is_err()
        );
        assert!(
            resolve_runtime_paths(
                Some(dir),
                Some(Path::new("/tmp/vc-collision-test/./agent.lock"))
            )
            .is_err()
        );
    }

    #[test]
    fn test_verify_dir_permissions_rejects_foreign_uid() {
        let base = unique_test_dir("foreign-uid");
        DirBuilder::new().mode(0o700).create(&base).unwrap();
        let wrong_uid = current_uid().wrapping_add(1);

        let err = verify_dir_permissions(&base, wrong_uid, 0o700, true, "runtime directory")
            .expect_err("foreign UID must fail closed");
        assert!(err.to_string().contains("owned by UID"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_verify_socket_parent_permissions() {
        let base = unique_test_dir("sock-parent");
        fs::create_dir_all(&base).unwrap();

        let priv_dir = base.join("priv");
        DirBuilder::new().mode(0o700).create(&priv_dir).unwrap();
        verify_socket_parent(&priv_dir.join("custom.sock")).unwrap();

        let loose_dir = base.join("loose");
        fs::create_dir(&loose_dir).unwrap();
        fs::set_permissions(&loose_dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(verify_socket_parent(&loose_dir.join("custom.sock")).is_err());

        assert!(verify_socket_parent(&base.join("missing/custom.sock")).is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_resolve_runtime_paths_override_precedence() {
        let custom_dir = PathBuf::from("/tmp/vc-custom-dir");
        let custom_sock = PathBuf::from("/tmp/vc-other-dir/custom.sock");

        let only_dir = resolve_runtime_paths(Some(&custom_dir), None).unwrap();
        assert_eq!(only_dir.runtime_dir, custom_dir);
        assert_eq!(only_dir.socket_path, custom_dir.join(SOCKET_FILENAME));
        assert_eq!(only_dir.state_path, custom_dir.join(STATE_FILENAME));
        assert_eq!(only_dir.lock_path, custom_dir.join(LOCK_FILENAME));

        let both = resolve_runtime_paths(Some(&custom_dir), Some(&custom_sock)).unwrap();
        assert_eq!(both.runtime_dir, custom_dir);
        assert_eq!(both.socket_path, custom_sock);
        assert_eq!(both.state_path, custom_dir.join(STATE_FILENAME));
        assert_eq!(both.lock_path, custom_dir.join(LOCK_FILENAME));

        let sock_only = resolve_runtime_paths(None, Some(&custom_sock)).unwrap();
        assert_eq!(sock_only.socket_path, custom_sock);
        assert_eq!(
            sock_only.state_path,
            sock_only.runtime_dir.join(STATE_FILENAME)
        );
        assert_eq!(
            sock_only.lock_path,
            sock_only.runtime_dir.join(LOCK_FILENAME)
        );
    }

    #[test]
    fn test_state_atomic_write_read_and_validation() {
        let base = unique_test_dir("state");
        DirBuilder::new().mode(0o700).create(&base).unwrap();
        let paths = resolve_runtime_paths(Some(&base), None).unwrap();

        let state = AgentState {
            pid: std::process::id() as i32,
            process_start_time: 123456,
            executable_id: "1:2".to_string(),
            socket_path: paths.socket_path.clone(),
            runtime_dir: paths.runtime_dir.clone(),
            started_at: current_unix_timestamp(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        };

        write_state_atomic(&paths, &state).expect("write state should succeed");
        let mode = fs::symlink_metadata(&paths.state_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(mode, 0o600);
        assert_eq!(read_state(&paths).unwrap(), Some(state.clone()));

        // No leftover temp files should remain after atomic rename.
        let entries: Vec<_> = fs::read_dir(&base)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec![STATE_FILENAME.to_string()]);

        // Reject invalid PIDs (0 and negative), missing identity fields, and garbage.
        for bad_pid in [0, -1, -42] {
            let mut bad = state.clone();
            bad.pid = bad_pid;
            assert!(validate_agent_state(&bad).is_err());
            fs::write(&paths.state_path, serde_json::to_vec(&bad).unwrap()).unwrap();
            assert!(read_state(&paths).is_err());
        }

        let mut zero_start = state.clone();
        zero_start.process_start_time = 0;
        assert!(validate_agent_state(&zero_start).is_err());

        let mut empty_exe = state.clone();
        empty_exe.executable_id = "  ".to_string();
        assert!(validate_agent_state(&empty_exe).is_err());

        let mut empty_sock = state.clone();
        empty_sock.socket_path = PathBuf::new();
        assert!(validate_agent_state(&empty_sock).is_err());

        let mut empty_dir = state.clone();
        empty_dir.runtime_dir = PathBuf::new();
        assert!(validate_agent_state(&empty_dir).is_err());

        fs::write(&paths.state_path, "not valid json").unwrap();
        assert!(read_state(&paths).is_err());

        // Reject oversized state files.
        let oversized = vec![b' '; (MAX_STATE_FILE_BYTES + 1) as usize];
        fs::write(&paths.state_path, oversized).unwrap();
        assert!(read_state(&paths).is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_state_file_rejects_symlink() {
        let base = unique_test_dir("state-symlink");
        DirBuilder::new().mode(0o700).create(&base).unwrap();
        let paths = resolve_runtime_paths(Some(&base), None).unwrap();

        let target = base.join("real.json");
        fs::write(&target, "{}").unwrap();
        symlink(&target, &paths.state_path).unwrap();

        assert!(read_state(&paths).is_err());
        let _ = fs::remove_dir_all(&base);
    }

    /// Serializes lock tests that spawn child processes so concurrent `fork()` cannot briefly
    /// hold another test's `O_CLOEXEC` lock fd before `exec()`.
    static LOCK_TEST_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn test_agent_lock_prevents_concurrent_acquisition_and_releases_on_drop() {
        let _guard = LOCK_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let base = unique_test_dir("lock");
        DirBuilder::new().mode(0o700).create(&base).unwrap();
        let paths = resolve_runtime_paths(Some(&base), None).unwrap();

        let first = AgentLock::try_acquire(&paths)
            .expect("first lock should not error")
            .expect("first lock should succeed");
        let mode = fs::symlink_metadata(&paths.lock_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(mode, 0o600);

        let second = AgentLock::try_acquire(&paths).expect("second lock check should not error");
        assert!(second.is_none());
        assert!(AgentLock::is_locked(&paths).unwrap());

        drop(first);
        // Lock file remains on disk (never unlinked), but lock is now acquirable.
        // Brief poll guards against another test thread briefly holding the O_CLOEXEC fd across
        // a concurrent fork()/exec().
        assert!(paths.lock_path.exists());
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
        while AgentLock::is_locked(&paths).unwrap() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!AgentLock::is_locked(&paths).unwrap());
        assert!(AgentLock::try_acquire(&paths).unwrap().is_some());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_remove_state_if_owned_keeps_mismatched_state() {
        let base = unique_test_dir("state-owned");
        DirBuilder::new().mode(0o700).create(&base).unwrap();
        let paths = resolve_runtime_paths(Some(&base), None).unwrap();

        let owner = AgentState {
            pid: 1001,
            process_start_time: 10,
            executable_id: "1:1".to_string(),
            socket_path: paths.socket_path.clone(),
            runtime_dir: paths.runtime_dir.clone(),
            started_at: 100,
            version: "0.3.1".to_string(),
        };
        let other = AgentState {
            pid: 1001,
            process_start_time: 99,
            ..owner.clone()
        };

        write_state_atomic(&paths, &owner).unwrap();
        remove_state_if_owned(&paths, &other).unwrap();
        assert_eq!(read_state(&paths).unwrap(), Some(owner.clone()));

        remove_state_if_owned(&paths, &owner).unwrap();
        assert_eq!(read_state(&paths).unwrap(), None);

        // Verify lock acquisition succeeds after a transient holder releases it.
        let transient_lock = AgentLock::try_acquire(&paths).unwrap().unwrap();
        let release_thread = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(25));
            drop(transient_lock);
        });
        let retried =
            AgentLock::try_acquire_with_retry(&paths, std::time::Duration::from_millis(250))
                .expect("retry lock acquisition should not error");
        assert!(retried.is_some());
        release_thread.join().unwrap();
        drop(retried);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_agent_lock_repairs_loose_permissions() {
        let base = unique_test_dir("lock-perms");
        DirBuilder::new().mode(0o700).create(&base).unwrap();
        let paths = resolve_runtime_paths(Some(&base), None).unwrap();

        fs::write(&paths.lock_path, "").unwrap();
        fs::set_permissions(&paths.lock_path, fs::Permissions::from_mode(0o644)).unwrap();

        let _lock = AgentLock::try_acquire(&paths).unwrap().unwrap();
        let mode = fs::symlink_metadata(&paths.lock_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(mode, 0o600);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_agent_lock_try_acquire_from_inherited_fd_validates_inode() {
        let _guard = LOCK_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let base = unique_test_dir("lock-inherit");
        DirBuilder::new().mode(0o700).create(&base).unwrap();
        let paths = resolve_runtime_paths(Some(&base), None).unwrap();

        // Negative fd must fail closed.
        assert!(AgentLock::try_acquire_from_inherited_fd(&paths, -1).is_err());

        // Create lock file so inode comparison runs.
        let initial = AgentLock::try_acquire(&paths).unwrap().unwrap();
        drop(initial);

        // Unrelated file fd with mismatched (dev, ino) must be rejected.
        let other_path = base.join("other.file");
        let other_file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(&other_path)
            .unwrap();
        let other_fd = other_file.as_raw_fd();
        std::mem::forget(other_file); // ownership transfers to try_acquire_from_inherited_fd
        assert!(AgentLock::try_acquire_from_inherited_fd(&paths, other_fd).is_err());

        // Valid duplicated fd matching agent.lock succeeds and restores FD_CLOEXEC.
        let lock = AgentLock::try_acquire(&paths).unwrap().unwrap();
        let fd = lock.prepare_for_exec().unwrap();
        let dup_fd = unsafe { libc::fcntl(fd, libc::F_DUPFD, 0) };
        assert!(dup_fd >= 0);
        drop(lock);

        let adopted = AgentLock::try_acquire_from_inherited_fd(&paths, dup_fd)
            .expect("valid inherited fd should succeed")
            .expect("lock should remain held");
        let flags = unsafe { libc::fcntl(adopted.0.as_raw_fd(), libc::F_GETFD) };
        assert_ne!(flags & libc::FD_CLOEXEC, 0);
        assert!(AgentLock::is_locked(&paths).unwrap());

        drop(adopted);
        assert!(!AgentLock::is_locked(&paths).unwrap());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_agent_lock_released_on_child_sigkill() {
        let _guard = LOCK_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let base = unique_test_dir("lock-kill");
        DirBuilder::new().mode(0o700).create(&base).unwrap();
        let paths = resolve_runtime_paths(Some(&base), None).unwrap();

        let lock = AgentLock::try_acquire(&paths).unwrap().unwrap();
        let fd = lock.prepare_for_exec().unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("failed to spawn sleep");
        // Drop parent's handle; child holds the inherited open file description.
        drop(lock);
        assert!(fd >= 0);
        assert!(AgentLock::is_locked(&paths).unwrap());

        child.kill().unwrap();
        child.wait().unwrap();

        // Kernel releases flock immediately on SIGKILL.
        assert!(!AgentLock::is_locked(&paths).unwrap());
        assert!(AgentLock::try_acquire(&paths).unwrap().is_some());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_remove_dead_socket_safe_refuses_live_symlink_and_regular_file() {
        let base = unique_test_dir("sock-safe");
        DirBuilder::new().mode(0o700).create(&base).unwrap();

        // Live socket without state.json must NOT be unlinked.
        let live_path = base.join("live.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&live_path).unwrap();
        assert!(is_socket_live(&live_path).unwrap());
        assert!(remove_dead_socket_safe(&live_path).is_err());
        assert!(live_path.exists());
        drop(_listener);

        // Dead socket (ECONNREFUSED) is safely removed.
        assert!(!is_socket_live(&live_path).unwrap());
        remove_dead_socket_safe(&live_path).expect("dead socket should be removed");
        assert!(!live_path.exists());

        // Regular file is rejected.
        let regular = base.join("regular.sock");
        fs::write(&regular, "not a socket").unwrap();
        assert!(remove_dead_socket_safe(&regular).is_err());
        assert!(regular.exists());

        // Symlink is rejected.
        let link = base.join("link.sock");
        symlink(&regular, &link).unwrap();
        assert!(remove_dead_socket_safe(&link).is_err());
        assert!(fs::symlink_metadata(&link).is_ok());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_legacy_agent_paths_and_detection_are_read_only() {
        assert!(legacy_agent_paths_for_user("").is_none());
        assert!(legacy_agent_paths_for_user("alice/bob").is_none());
        let valid = legacy_agent_paths_for_user("alice").unwrap();
        assert_eq!(valid.pid_path, PathBuf::from("/tmp/vc-alice-ssh-agent.pid"));
        assert_eq!(
            valid.socket_path,
            PathBuf::from("/tmp/vc-alice-ssh-agent.sock")
        );

        let base = unique_test_dir("legacy");
        DirBuilder::new().mode(0o700).create(&base).unwrap();
        let legacy = LegacyAgentPaths {
            pid_path: base.join("legacy.pid"),
            socket_path: base.join("legacy.sock"),
        };

        assert!(detect_legacy_agent_in(&legacy).is_none());

        // Leftover PID file warns without claiming live socket.
        fs::write(&legacy.pid_path, "12345").unwrap();
        let stale = detect_legacy_agent_in(&legacy).expect("should detect stale legacy PID file");
        assert!(!stale.socket_live);
        assert!(legacy.pid_path.exists());

        // Live legacy socket is flagged without unlinking it.
        let _listener = std::os::unix::net::UnixListener::bind(&legacy.socket_path).unwrap();
        let live = detect_legacy_agent_in(&legacy).expect("should detect live legacy socket");
        assert!(live.socket_live);
        assert!(legacy.socket_path.exists());

        let _ = fs::remove_dir_all(&base);
    }
}
