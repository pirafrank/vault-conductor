use crate::bitwarden::agent::{BitwardenAgent, SecretData, SecretFetcher};
use crate::config::Config;
use crate::file_manager::{
    AgentLock, AgentState, LOCK_FD_ENV, RuntimePaths, current_unix_timestamp, detect_legacy_agent,
    ensure_runtime_paths, is_socket_live, remove_dead_socket_safe, remove_file,
    remove_state_if_owned, write_state_atomic,
};
use crate::process_manager::current_process_identity;
use anyhow::{Context, Result, anyhow, bail};
use bitwarden::{
    Client, ClientSettings, DeviceType, auth::login::AccessTokenLoginRequest,
    secrets_manager::secrets::SecretGetRequest,
};
use log::{info, warn};
use std::os::fd::RawFd;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use uuid::Uuid;

#[cfg(not(windows))]
use tokio::net::UnixListener as Listener;

/// Cloneable wrapper around the Bitwarden SDK [`Client`].
#[derive(Clone)]
pub struct BitwardenClientWrapper(Arc<Client>);

#[async_trait::async_trait]
impl SecretFetcher for BitwardenClientWrapper {
    async fn get_secret(&self, id: Uuid) -> Result<SecretData> {
        let request = SecretGetRequest { id };
        let response = self.0.secrets().get(&request).await.map_err(|e| {
            let error_msg = e.to_string();
            if error_msg.contains("404") || error_msg.to_lowercase().contains("not found") {
                anyhow!(
                    "Bitwarden SDK: Secret '{}' not found (404). \
                    Please verify the secret ID exists and you have access to it",
                    id
                )
            } else {
                anyhow!(
                    "Bitwarden SDK: Failed to fetch secret '{}'.\nError: {}",
                    id,
                    e
                )
            }
        })?;
        Ok(SecretData {
            name: response.key,
            value: response.value,
        })
    }
}

/// Acquires the lifetime `agent.lock`, adopting an inherited fd from `VC_LOCK_FD` when spawned
/// by `start` in background mode.
fn acquire_agent_lock(paths: &RuntimePaths) -> Result<AgentLock> {
    let lock = if let Ok(raw) = std::env::var(LOCK_FD_ENV) {
        let fd: RawFd = raw
            .trim()
            .parse()
            .with_context(|| format!("Invalid {LOCK_FD_ENV} value: {raw}"))?;
        AgentLock::try_acquire_from_inherited_fd(paths, fd)?
    } else {
        AgentLock::try_acquire(paths)?
    };

    lock.ok_or_else(|| {
        anyhow!(
            "Another agent instance is already running (lock held on {})",
            paths.lock_path.display()
        )
    })
}

/// Removes any dead socket at `paths.socket_path`, binds a new listener with mode `0600`, and
/// atomically publishes `state.json` owned by the current process.
pub(crate) fn bind_socket_and_publish_state(
    paths: &RuntimePaths,
) -> Result<(Listener, AgentState)> {
    remove_dead_socket_safe(&paths.socket_path)?;

    let listener = Listener::bind(&paths.socket_path).with_context(|| {
        format!(
            "Failed to bind SSH agent socket at {}",
            paths.socket_path.display()
        )
    })?;
    // Defense-in-depth: the socket already lives inside a verified 0700 directory, which is the
    // real mitigation for the Linux bind-then-chmod TOCTOU window.
    if let Err(err) =
        std::fs::set_permissions(&paths.socket_path, std::fs::Permissions::from_mode(0o600))
    {
        let _ = remove_file(&paths.socket_path, "socket");
        return Err(err).context("Failed to set socket permissions to 0600");
    }

    let identity = match current_process_identity() {
        Ok(id) => id,
        Err(err) => {
            let _ = remove_file(&paths.socket_path, "socket");
            return Err(err);
        }
    };

    let state = AgentState {
        pid: std::process::id() as i32,
        process_start_time: identity.start_time,
        executable_id: identity.executable_id,
        socket_path: paths.socket_path.clone(),
        runtime_dir: paths.runtime_dir.clone(),
        started_at: current_unix_timestamp(),
        version: env!("CARGO_PKG_VERSION").to_string(),
    };

    if let Err(err) = write_state_atomic(paths, &state) {
        let _ = remove_file(&paths.socket_path, "socket");
        return Err(err);
    }

    Ok((listener, state))
}

/// Removes `state.json` (if owned by `owned`) and the socket file, never removing `agent.lock`.
fn cleanup_owned_agent(paths: &RuntimePaths, owned: &AgentState) {
    if let Err(err) = remove_state_if_owned(paths, owned) {
        warn!("Failed to remove state file during shutdown: {err}");
    }
    if let Err(err) = remove_file(&paths.socket_path, "socket") {
        warn!("Failed to remove socket file during shutdown: {err}");
    }
}

/// Authenticates with Bitwarden, binds the SSH agent socket, publishes `state.json`, and serves
/// requests until signaled while holding `agent.lock` for the lifetime of the process.
pub async fn start_agent_foreground(
    config_file: Option<String>,
    paths: &RuntimePaths,
) -> Result<()> {
    ensure_runtime_paths(paths)?;
    if let Some(legacy) = detect_legacy_agent() {
        if legacy.socket_live {
            bail!("{}", legacy.message);
        }
        warn!("{}", legacy.message);
    }
    let _lock = acquire_agent_lock(paths)?;

    // Fail fast before contacting Bitwarden if a live listener already occupies the socket path.
    if is_socket_live(&paths.socket_path)? {
        bail!(
            "Agent socket {} already has a live listener; refusing to start",
            paths.socket_path.display()
        );
    }

    // Load configuration
    let config = Config::load(&config_file).context("Failed to load configuration")?;

    let secret_ids: Result<Vec<Uuid>> = config
        .bw_secret_ids
        .iter()
        .map(|id| Uuid::parse_str(id).context(format!("Invalid UUID: {}", id)))
        .collect();
    let secret_ids = secret_ids?;

    // Build client settings with custom endpoint if configured
    let settings = ClientSettings {
        identity_url: config.get_identity_url(),
        api_url: config.get_api_url(),
        user_agent: format!("vault-conductor/{}", env!("CARGO_PKG_VERSION")),
        device_type: DeviceType::SDK,
        bitwarden_client_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        bitwarden_package_type: None,
        device_identifier: None,
    };

    let client = Client::new(Some(settings));
    client
        .auth()
        .login_access_token(&AccessTokenLoginRequest {
            access_token: config.bws_access_token.clone(),
            state_file: None,
        })
        .await
        .map_err(|e| {
            anyhow!(
                "Bitwarden SDK: Authentication failed.\nPlease check your access token. \
                The token may be invalid, expired, or from an incompatible SDK version.\nError: {}",
                e
            )
        })?;

    // Wrap the client in our Trait implementation
    let fetcher = Arc::new(BitwardenClientWrapper(Arc::new(client)));

    let (listener, state) = bind_socket_and_publish_state(paths)?;

    // Use ssh-agent-lib's listen function with a Session implementation
    use ssh_agent_lib::agent::listen;

    // Create the agent instance (will fetch secrets lazily on first use)
    let agent = BitwardenAgent::new(fetcher.clone(), secret_ids);

    // Setup signal handlers for graceful shutdown
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;

    // Listen and process connections with signal handling
    tokio::select! {
        result = listen(listener, agent) => {
            if let Err(e) = result {
                cleanup_owned_agent(paths, &state);
                return Err(e.into());
            }
            cleanup_owned_agent(paths, &state);
        }
        _ = sigterm.recv() => {
            info!("Received SIGTERM, gracefully shutting down...");
            cleanup_owned_agent(paths, &state);
        }
        _ = sigint.recv() => {
            info!("Received SIGINT (Ctrl+C), gracefully shutting down...");
            cleanup_owned_agent(paths, &state);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_manager::{read_state, resolve_runtime_paths};
    use std::fs::{self, DirBuilder};
    use std::os::unix::fs::DirBuilderExt;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_test_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("vc-cw-test-{name}-{}-{nanos}", std::process::id()))
    }

    #[tokio::test]
    async fn test_bind_socket_creates_0600_and_publishes_state() {
        let base = unique_test_dir("bind");
        DirBuilder::new().mode(0o700).create(&base).unwrap();
        let paths = resolve_runtime_paths(Some(&base), None).unwrap();
        let _lock = AgentLock::try_acquire(&paths).unwrap().unwrap();

        let (listener, state) = bind_socket_and_publish_state(&paths).expect("bind should succeed");
        let sock_mode = fs::symlink_metadata(&paths.socket_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(sock_mode, 0o600);
        assert_eq!(read_state(&paths).unwrap(), Some(state.clone()));
        assert_eq!(state.pid, std::process::id() as i32);

        drop(listener);
        cleanup_owned_agent(&paths, &state);
        assert!(!paths.socket_path.exists());
        assert!(!paths.state_path.exists());
        // Lock file is never unlinked.
        assert!(paths.lock_path.exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn test_bind_refuses_live_socket_with_missing_or_stale_state() {
        let base = unique_test_dir("live-refuse");
        DirBuilder::new().mode(0o700).create(&base).unwrap();
        let paths = resolve_runtime_paths(Some(&base), None).unwrap();

        let _existing = Listener::bind(&paths.socket_path).unwrap();
        // Missing state.json.
        assert!(bind_socket_and_publish_state(&paths).is_err());

        // Stale state.json referencing an impossible PID.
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
        assert!(bind_socket_and_publish_state(&paths).is_err());
        assert!(paths.socket_path.exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_acquire_agent_lock_blocks_second_foreground_start() {
        let base = unique_test_dir("fg-lock");
        DirBuilder::new().mode(0o700).create(&base).unwrap();
        let paths = resolve_runtime_paths(Some(&base), None).unwrap();

        let _first = AgentLock::try_acquire(&paths).unwrap().unwrap();
        let err = AgentLock::try_acquire(&paths).unwrap();
        assert!(err.is_none());

        let _ = fs::remove_dir_all(&base);
    }
}
