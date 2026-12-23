use anyhow::{Context, Result, bail};
use log::debug;
use std::ffi::OsStr;
use std::fs::{self, DirBuilder};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Socket filename placed inside the session directory by default.
pub const SOCKET_FILENAME: &str = "agent.sock";
/// Legacy bare PID filename (transitional until state.json replaces it).
pub const PID_FILENAME: &str = "agent.pid";
/// State filename placed inside the session directory.
#[allow(dead_code)]
pub const STATE_FILENAME: &str = "state.json";
/// Advisory lock filename placed inside the session directory.
#[allow(dead_code)]
pub const LOCK_FILENAME: &str = "agent.lock";
/// Subdirectory name under `$XDG_RUNTIME_DIR`.
pub const RUNTIME_SUBDIR: &str = "vault-conductor";

/// Resolved runtime paths for a single agent instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePaths {
    /// Owner-only (`0700`) directory holding `agent.lock`, `state.json`, and the default socket.
    pub runtime_dir: PathBuf,
    /// Effective Unix domain socket path for the SSH agent.
    pub socket_path: PathBuf,
    /// Path to `state.json` inside `runtime_dir`.
    #[allow(dead_code)]
    pub state_path: PathBuf,
    /// Path to `agent.lock` inside `runtime_dir`.
    #[allow(dead_code)]
    pub lock_path: PathBuf,
    /// Transitional PID file path inside `runtime_dir`.
    pub pid_path: PathBuf,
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
            dir.to_path_buf()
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
            sock.to_path_buf()
        }
        None => runtime_dir.join(SOCKET_FILENAME),
    };

    Ok(RuntimePaths {
        state_path: runtime_dir.join(STATE_FILENAME),
        lock_path: runtime_dir.join(LOCK_FILENAME),
        pid_path: runtime_dir.join(PID_FILENAME),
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

/// Read the PID from the PID file, rejecting non-positive or malformed values.
pub fn read_pid(paths: &RuntimePaths) -> Result<Option<i32>> {
    let pid_path = &paths.pid_path;
    if !pid_path.exists() {
        return Ok(None);
    }

    let pid_str = fs::read_to_string(pid_path)
        .with_context(|| format!("Failed to read PID file at {}", pid_path.display()))?;

    let pid: i32 = pid_str.trim().parse().context("Invalid PID in PID file")?;
    if pid <= 0 {
        bail!("Invalid PID in PID file: {pid} (must be > 0)");
    }

    Ok(Some(pid))
}

/// Write the PID to the PID file with mode `0600`.
pub fn write_pid(paths: &RuntimePaths, pid: i32) -> Result<()> {
    let pid_path = &paths.pid_path;
    fs::write(pid_path, pid.to_string())
        .with_context(|| format!("Failed to write PID file at {}", pid_path.display()))?;
    fs::set_permissions(pid_path, fs::Permissions::from_mode(0o600))
        .context("Failed to set PID file permissions")?;
    debug!("PID file written: {} with PID: {}", pid_path.display(), pid);
    Ok(())
}

/// Remove both the PID and socket files if they exist.
pub fn cleanup_files(paths: &RuntimePaths) -> Result<()> {
    remove_file(&paths.pid_path, "PID")?;
    remove_file(&paths.socket_path, "socket")?;
    Ok(())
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

    fn unique_test_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("vc-fm-test-{name}-{}-{nanos}", std::process::id()))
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

        let xdg = unique_test_dir("sock-only-xdg");
        DirBuilder::new().mode(0o700).create(&xdg).unwrap();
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
        let _ = fs::remove_dir_all(&xdg);
    }
}
