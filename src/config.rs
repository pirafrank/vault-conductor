use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::fmt;
use std::path::PathBuf;

/// Default path to the YAML configuration file relative to the user's home directory.
pub const CONFIG_FILE: &str = ".config/vault-conductor/config.yaml";

/// Configuration loaded from the YAML file and/or environment variables.
#[derive(Deserialize)]
pub struct Config {
    /// Bitwarden Secrets Manager access token.
    pub bws_access_token: String,
    /// List of Bitwarden secret UUIDs holding SSH private keys.
    pub bw_secret_ids: Vec<String>,
    /// Optional Bitwarden server hostname (cloud or self-hosted).
    #[serde(default)]
    pub bw_server_endpoint: Option<String>,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("bws_access_token", &"[REDACTED]")
            .field("bw_secret_ids", &self.bw_secret_ids)
            .field("bw_server_endpoint", &self.bw_server_endpoint)
            .finish()
    }
}

impl Config {
    /// Loads and validates configuration from `config_file`, the default path, or environment variables.
    pub fn load(config_file: &Option<String>) -> Result<Self> {
        let config_path = match config_file {
            Some(file) => PathBuf::from(file),
            None => Self::get_config_path()?,
        };

        let mut config: Config = Config {
            bws_access_token: std::env::var("BWS_ACCESS_TOKEN").unwrap_or_default(),
            bw_secret_ids: std::env::var("BW_SECRET_IDS")
                .unwrap_or_default()
                .split(',')
                .map(|s| s.trim().to_string())
                .collect(),
            bw_server_endpoint: std::env::var("BW_SERVER_ENDPOINT").ok().or(None),
        };

        // Try to load from config file first
        if config_path.exists() {
            let _ = inspect_config_permissions(&config_path)?;

            let config_content = std::fs::read_to_string(&config_path).with_context(|| {
                format!(
                    "Failed to read content of config file: {}",
                    config_path.display()
                )
            })?;

            config = serde_yaml::from_str(&config_content).with_context(|| {
                format!(
                    "Failed to parse content of {} config file as YAML",
                    config_path.display()
                )
            })?;

            // Environment variable overrides config file for server endpoint
            if let Ok(endpoint) = std::env::var("BW_SERVER_ENDPOINT") {
                config.bw_server_endpoint = Some(endpoint);
            }
        }

        config.validate()?;

        Ok(config)
    }

    /// Validates that required access token and secret ID settings are present.
    fn validate(&self) -> Result<()> {
        if self.bws_access_token.is_empty() {
            bail!(format!(
                "Config file not found at {} and BWS_ACCESS_TOKEN environment variable is not set",
                Config::get_config_path()?.display()
            ));
        }
        if self.bw_secret_ids.is_empty()
            || self.bw_secret_ids.is_empty()
            || self.bw_secret_ids.first().unwrap().trim().is_empty()
        {
            bail!(format!(
                "Config file not found at {} and BW_SECRET_IDS environment variable is not set",
                Config::get_config_path()?.display()
            ));
        }
        Ok(())
    }

    /// Returns the default configuration file path under the user's home directory.
    fn get_config_path() -> Result<PathBuf> {
        let home_dir = dirs::home_dir().context("Unable to determine home directory")?;
        Ok(home_dir.join(CONFIG_FILE))
    }

    /// Returns the Bitwarden API URL derived from `bw_server_endpoint`.
    pub fn get_api_url(&self) -> String {
        self.bw_server_endpoint
            .as_ref()
            .map(|host| {
                if host == "bitwarden.com" || host == "bitwarden.eu" {
                    // Cloud instance - use subdomain pattern
                    format!("https://api.{}", host)
                } else {
                    // Self-hosted - use path pattern
                    format!("https://{}/api", host)
                }
            })
            .unwrap_or_else(|| "https://api.bitwarden.com".to_string())
    }

    /// Returns the Bitwarden identity URL derived from `bw_server_endpoint`.
    pub fn get_identity_url(&self) -> String {
        self.bw_server_endpoint
            .as_ref()
            .map(|host| {
                if host == "bitwarden.com" || host == "bitwarden.eu" {
                    // Cloud instance - use subdomain pattern
                    format!("https://identity.{}", host)
                } else {
                    // Self-hosted - use path pattern
                    format!("https://{}/identity", host)
                }
            })
            .unwrap_or_else(|| "https://identity.bitwarden.com".to_string())
    }
}

/// Ensures the configuration file permissions are no wider than `0600` on Unix systems.
#[cfg(unix)]
pub fn inspect_config_permissions(config_path: &PathBuf) -> Result<Option<u32>> {
    use std::os::unix::fs::PermissionsExt;

    let metadata = std::fs::metadata(config_path).with_context(|| {
        format!(
            "Failed to inspect permissions of config file: {}",
            config_path.display()
        )
    })?;
    let mode = metadata.permissions().mode() & 0o7777;

    if mode != mode & 0o600 {
        let msg = format!(
            "Config file {} has permissions {:04o}; permissions must be no wider than 0600",
            config_path.display(),
            mode
        );
        log::error!("{}", msg);
        bail!("{}", msg);
    }

    Ok(None)
}

/// No-op permission check on non-Unix platforms.
#[cfg(not(unix))]
pub fn inspect_config_permissions(_config_path: &PathBuf) -> Result<Option<u32>> {
    Ok(None)
}

#[cfg(all(test, unix))]
mod tests;

#[cfg(test)]
mod debug_tests {
    use super::Config;

    #[test]
    fn test_config_debug_redacts_access_token() {
        let secret_token = "super-secret-bws-token-12345";
        let config = Config {
            bws_access_token: secret_token.to_string(),
            bw_secret_ids: vec!["00000000-0000-0000-0000-000000000001".to_string()],
            bw_server_endpoint: Some("vault.example.com".to_string()),
        };

        let debug_output = format!("{config:?}");
        assert!(!debug_output.contains(secret_token));
        assert!(debug_output.contains("[REDACTED]"));
        assert!(debug_output.contains("vault.example.com"));
    }
}
