use crate::file_manager::{RuntimePaths, cleanup_files, ensure_runtime_paths, remove_file};
use anyhow::{Context, Result, anyhow};
use bitwarden::{
    Client, ClientSettings, DeviceType, auth::login::AccessTokenLoginRequest,
    secrets_manager::secrets::SecretGetRequest,
};
use log::info;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

#[cfg(not(windows))]
use tokio::net::UnixListener as Listener;

use uuid::Uuid;

// Import from our lib
use crate::bitwarden::agent::{BitwardenAgent, SecretData, SecretFetcher};
use crate::config::Config;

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

/// Authenticates with Bitwarden, binds the SSH agent socket, and serves requests until signaled.
pub async fn start_agent_foreground(
    config_file: Option<String>,
    paths: &RuntimePaths,
) -> Result<()> {
    ensure_runtime_paths(paths)?;
    let socket_path = &paths.socket_path;
    // Remove existing socket if it exists
    remove_file(socket_path, "socket")?;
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

    let listener = Listener::bind(socket_path)?;
    // Set socket permissions to 0600 (read/write for owner only)
    std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))
        .context("Failed to set socket permissions")?;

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
            // Agent finished (unlikely in normal operation)
            if let Err(e) = result {
                cleanup_files(paths)?;
                return Err(e.into());
            }
        }
        _ = sigterm.recv() => {
            info!("Received SIGTERM, gracefully shutting down...");
            cleanup_files(paths)?;
        }
        _ = sigint.recv() => {
            info!("Received SIGINT (Ctrl+C), gracefully shutting down...");
            cleanup_files(paths)?;
        }
    }

    Ok(())
}
