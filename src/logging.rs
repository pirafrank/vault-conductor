use anyhow::{Context, Result, bail};
use env_logger::Builder;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};

/// Directory name used for storing application logs.
const LOG_DIRNAME: &str = env!("CARGO_PKG_NAME");
/// Filename of the agent log file.
const LOG_FILENAME: &str = "vault-conductor.log";

/// Get the platform-specific log directory path
fn get_log_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        dirs::home_dir()
            .expect("Unable to determine home directory")
            .join("Library")
            .join("Logs")
            .join(LOG_DIRNAME)
    }

    #[cfg(target_os = "linux")]
    {
        dirs::home_dir()
            .expect("Unable to determine home directory")
            .join(".local")
            .join("state")
            .join(LOG_DIRNAME)
            .join("logs")
    }
}

/// Get the full log file path
pub fn get_log_file_path() -> PathBuf {
    get_log_dir().join(LOG_FILENAME)
}

/// Ensures the log directory exists, is a real directory owned by the current user, and has mode `0700`.
#[cfg(unix)]
fn ensure_log_dir(log_dir: &Path) -> Result<()> {
    let current_uid = unsafe { libc::geteuid() };

    if !log_dir.exists() && fs::symlink_metadata(log_dir).is_err() {
        if let Some(parent) = log_dir.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).with_context(|| {
                format!(
                    "Failed to create parent log directory: {}",
                    parent.display()
                )
            })?;
        }
        match DirBuilder::new().mode(0o700).create(log_dir) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("Failed to create log directory: {}", log_dir.display())
                });
            }
        }
    }

    let metadata = fs::symlink_metadata(log_dir).with_context(|| {
        format!(
            "Failed to inspect log directory metadata: {}",
            log_dir.display()
        )
    })?;
    if !metadata.file_type().is_dir() {
        bail!(
            "Log directory path is not a directory (or is a symlink): {}",
            log_dir.display()
        );
    }
    if metadata.uid() != current_uid {
        bail!(
            "Log directory {} is owned by UID {}, expected UID {}",
            log_dir.display(),
            metadata.uid(),
            current_uid
        );
    }

    let mode = metadata.permissions().mode() & 0o7777;
    if mode != 0o700 {
        fs::set_permissions(log_dir, fs::Permissions::from_mode(0o700)).with_context(|| {
            format!(
                "Failed to tighten log directory permissions on {} from {:04o} to 0700",
                log_dir.display(),
                mode
            )
        })?;
    }

    Ok(())
}

/// Opens the log file with `O_NOFOLLOW` and mode `0600`, repairing wider modes on existing files.
#[cfg(unix)]
fn open_log_file(log_file: &Path) -> Result<File> {
    let current_uid = unsafe { libc::geteuid() };

    if let Ok(metadata) = fs::symlink_metadata(log_file) {
        if !metadata.file_type().is_file() {
            bail!(
                "Log file path is not a regular file (or is a symlink): {}",
                log_file.display()
            );
        }
        if metadata.uid() != current_uid {
            bail!(
                "Log file {} is owned by UID {}, expected UID {}",
                log_file.display(),
                metadata.uid(),
                current_uid
            );
        }
    }

    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(log_file)
        .with_context(|| format!("Failed to open log file: {}", log_file.display()))?;

    let metadata = file.metadata().with_context(|| {
        format!(
            "Failed to inspect log file metadata: {}",
            log_file.display()
        )
    })?;
    if !metadata.file_type().is_file() {
        bail!(
            "Opened log file path is not a regular file: {}",
            log_file.display()
        );
    }
    if metadata.uid() != current_uid {
        bail!(
            "Log file {} is owned by UID {}, expected UID {}",
            log_file.display(),
            metadata.uid(),
            current_uid
        );
    }

    let mode = metadata.permissions().mode() & 0o7777;
    if mode != 0o600 {
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .with_context(|| {
                format!(
                    "Failed to tighten log file permissions on {} from {:04o} to 0600",
                    log_file.display(),
                    mode
                )
            })?;
    }

    Ok(file)
}

#[cfg(not(unix))]
fn ensure_log_dir(log_dir: &Path) -> Result<()> {
    fs::create_dir_all(log_dir)?;
    Ok(())
}

#[cfg(not(unix))]
fn open_log_file(log_file: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_file)?)
}

/// Set up logging - to stdout if foreground, to file if background
pub fn setup_logging(log_level: log::LevelFilter, foreground: bool) -> Result<()> {
    let mut builder: Builder = env_logger::Builder::new();
    builder
        .filter_level(log_level)
        .format_timestamp_secs()
        .format_module_path(true)
        .format_target(false);

    if foreground {
        // Log to stdout in foreground mode
        builder.target(env_logger::Target::Stdout);
    } else {
        // Log to file in background mode
        let log_dir = get_log_dir();

        // Create/verify log directory with owner-only permissions
        ensure_log_dir(&log_dir)?;

        let log_file = log_dir.join(LOG_FILENAME);
        let target = Box::new(open_log_file(&log_file)?);

        builder.target(env_logger::Target::Pipe(target));
    }

    builder.init();

    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_test_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("vc-log-test-{name}-{}-{nanos}", std::process::id()))
    }

    #[test]
    fn test_log_dir_and_file_created_with_strict_permissions() {
        let base = unique_test_dir("create");
        let log_dir = base.join("logs");
        let log_file = log_dir.join(LOG_FILENAME);

        ensure_log_dir(&log_dir).expect("should create log dir");
        let _file = open_log_file(&log_file).expect("should create log file");

        let dir_mode = fs::symlink_metadata(&log_dir).unwrap().permissions().mode() & 0o7777;
        let file_mode = fs::symlink_metadata(&log_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_existing_loose_log_dir_and_file_are_repaired() {
        let base = unique_test_dir("repair");
        let log_dir = base.join("logs");
        let log_file = log_dir.join(LOG_FILENAME);

        fs::create_dir_all(&log_dir).unwrap();
        fs::set_permissions(&log_dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(&log_file, "old log\n").unwrap();
        fs::set_permissions(&log_file, fs::Permissions::from_mode(0o644)).unwrap();

        ensure_log_dir(&log_dir).expect("should repair log dir");
        let _file = open_log_file(&log_file).expect("should repair log file");

        let dir_mode = fs::symlink_metadata(&log_dir).unwrap().permissions().mode() & 0o7777;
        let file_mode = fs::symlink_metadata(&log_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_symlink_log_dir_and_file_are_rejected() {
        let base = unique_test_dir("symlink");
        let real_dir = base.join("real");
        let link_dir = base.join("link-dir");
        fs::create_dir_all(&real_dir).unwrap();
        symlink(&real_dir, &link_dir).unwrap();

        assert!(ensure_log_dir(&link_dir).is_err());

        let real_file = real_dir.join("target.log");
        let link_file = real_dir.join("link.log");
        fs::write(&real_file, "secret\n").unwrap();
        symlink(&real_file, &link_file).unwrap();

        assert!(open_log_file(&link_file).is_err());

        let _ = fs::remove_dir_all(&base);
    }
}
