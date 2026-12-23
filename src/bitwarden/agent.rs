use anyhow::Result;
use async_trait::async_trait;
use log::{debug, warn};
use rsa::BoxedUint;
use rsa::pkcs1v15::SigningKey;
use rsa::sha2::{Sha256, Sha512};
use rsa::signature::{SignatureEncoding as _, Signer as _};
use rsa::traits::PublicKeyParts;
use signature::Signer;
use ssh_agent_lib::agent::Session;
use ssh_agent_lib::error::AgentError;
use ssh_agent_lib::proto::{
    Extension, Identity, PublicCredential, RSA_SHA2_256, RSA_SHA2_512, SignRequest,
};
use ssh_key::private::{KeypairData, RsaKeypair};
use ssh_key::{Algorithm, HashAlg, Mpint, PrivateKey, Signature};
use std::fmt::Display;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// Minimum RSA modulus size accepted for signing (same limit enforced by `ssh-key`)
const RSA_MIN_KEY_SIZE_BITS: usize = 2048;

/// Builds an `AgentError` from a displayable error message.
fn agent_error(message: impl Display) -> AgentError {
    AgentError::other(Box::new(std::io::Error::other(message.to_string())))
}

/// Pick the RSA hash requested via the `SSH_AGENT_RSA_SHA2_*` sign flags.
///
/// Mirrors OpenSSH's ssh-agent: SHA-256 takes precedence when both flags are set.
/// Legacy SHA-1 (`ssh-rsa`, no flag) is not supported, so it falls back to SHA-512.
fn rsa_hash_from_flags(flags: u32) -> HashAlg {
    if flags & RSA_SHA2_256 != 0 {
        HashAlg::Sha256
    } else if flags & RSA_SHA2_512 != 0 {
        HashAlg::Sha512
    } else {
        debug!("RSA sign request without SHA-2 flags, using rsa-sha2-512");
        HashAlg::Sha512
    }
}

/// Big-endian magnitude of a non-negative SSH `mpint`
fn mpint_bytes(value: &Mpint) -> Result<&[u8], AgentError> {
    value
        .as_positive_bytes()
        .ok_or_else(|| agent_error("Invalid RSA key component: not a positive integer"))
}

/// Decode an SSH `mpint` into a constant-time integer with the given storage width
fn mpint_to_uint(value: &Mpint, bits_precision: u32) -> Result<BoxedUint, AgentError> {
    BoxedUint::from_be_slice(mpint_bytes(value)?, bits_precision)
        .map_err(|e| agent_error(format!("Invalid RSA key component: {e:?}")))
}

/// Convert an `ssh-key` RSA keypair into an `rsa` 0.10 private key.
///
/// ssh-key's own `TryFrom<&RsaKeypair> for rsa::PrivateKey` (rsa 0.9) can't be used:
/// ssh-key 0.6.7 passes `p` twice as the prime factors, which rsa rejects during key
/// validation, so every RSA sign request failed with `SSH_AGENT_FAILURE`. rsa 0.10 is
/// also constant-time, unlike rsa 0.9 (RUSTSEC-2023-0071).
fn rsa_private_key(keypair: &RsaKeypair) -> Result<rsa::PrivateKey, AgentError> {
    // Same storage widths as rsa's PKCS#1 decoder: modulus width for n, d and the primes
    let n_bytes = mpint_bytes(&keypair.public.n)?;
    let bits = u32::try_from(n_bytes.len())
        .ok()
        .and_then(|len| len.checked_mul(8))
        .ok_or_else(|| agent_error("Invalid RSA key: modulus too large"))?;
    let e_bits = u32::try_from(mpint_bytes(&keypair.public.e)?.len())
        .ok()
        .and_then(|len| len.checked_mul(8))
        .ok_or_else(|| agent_error("Invalid RSA key: public exponent too large"))?;

    rsa::PrivateKey::from_components(
        mpint_to_uint(&keypair.public.n, bits)?,
        mpint_to_uint(&keypair.public.e, e_bits)?,
        mpint_to_uint(&keypair.private.d, bits)?,
        vec![
            mpint_to_uint(&keypair.private.p, bits)?,
            mpint_to_uint(&keypair.private.q, bits)?,
        ],
    )
    .map_err(|e| agent_error(format!("Invalid RSA private key: {e}")))
}

/// Create an RSA PKCS#1 v1.5 signature (`rsa-sha2-256` / `rsa-sha2-512`).
fn sign_rsa(keypair: &RsaKeypair, data: &[u8], hash: HashAlg) -> Result<Signature, AgentError> {
    let private_key = rsa_private_key(keypair)?;

    if private_key.size().saturating_mul(8) < RSA_MIN_KEY_SIZE_BITS {
        return Err(agent_error(format!(
            "RSA key too small, at least {RSA_MIN_KEY_SIZE_BITS} bits are required"
        )));
    }

    let signature_bytes = match hash {
        HashAlg::Sha256 => SigningKey::<Sha256>::new(private_key)
            .try_sign(data)
            .map(|s| s.to_vec()),
        HashAlg::Sha512 => SigningKey::<Sha512>::new(private_key)
            .try_sign(data)
            .map(|s| s.to_vec()),
        other => return Err(agent_error(format!("Unsupported RSA hash: {other}"))),
    }
    .map_err(|e| agent_error(format!("Signing failed: {e}")))?;

    Signature::new(Algorithm::Rsa { hash: Some(hash) }, signature_bytes)
        .map_err(|e| agent_error(format!("Invalid signature: {e}")))
}

/// Sign `data` with `key`, honouring the RSA signature flags of the sign request.
fn sign_data(key: &PrivateKey, data: &[u8], flags: u32) -> Result<Signature, AgentError> {
    match key.key_data() {
        KeypairData::Rsa(keypair) => sign_rsa(keypair, data, rsa_hash_from_flags(flags)),
        _ => key
            .try_sign(data)
            .map_err(|e| agent_error(format!("Signing failed: {e}"))),
    }
}

/// Struct that holds both secret key and value
pub struct SecretData {
    /// Human-readable secret name used as the SSH key comment.
    pub name: String,
    /// Secret value containing the OpenSSH-formatted private key.
    pub value: String,
}

/// Trait for fetching secrets by UUID from a backing store.
#[async_trait]
pub trait SecretFetcher: Send + Sync + 'static {
    async fn get_secret(&self, id: Uuid) -> Result<SecretData>;
}

/// SSH agent implementation that lazily loads keys via a [`SecretFetcher`].
#[derive(Clone)]
pub struct BitwardenAgent<F: SecretFetcher + Clone> {
    /// Backing secret fetcher shared across agent sessions.
    fetcher: Arc<F>,
    /// Configured Bitwarden secret IDs to expose as SSH identities.
    secret_ids: Vec<Uuid>,
    /// Cached parsed private keys indexed by position in `secret_ids`.
    cached_keys: Arc<Mutex<Vec<Option<PrivateKey>>>>,
    /// Cached secret names indexed by position in `secret_ids`.
    cached_key_names: Arc<Mutex<Vec<Option<String>>>>,
}

impl<F: SecretFetcher + Clone> BitwardenAgent<F> {
    /// Creates a new agent for the given secret fetcher and secret IDs.
    pub fn new(fetcher: Arc<F>, secret_ids: Vec<Uuid>) -> Self {
        let count = secret_ids.len();
        Self {
            fetcher,
            secret_ids,
            cached_keys: Arc::new(Mutex::new(vec![None; count])),
            cached_key_names: Arc::new(Mutex::new(vec![None; count])),
        }
    }

    /// Returns the parsed private key at `index`, fetching and caching it on first access.
    async fn get_private_key(&self, index: usize) -> Result<PrivateKey, AgentError> {
        // Check Cache
        {
            let cache = self.cached_keys.lock().unwrap();
            if let Some(Some(key)) = cache.get(index) {
                return Ok(key.clone());
            }
        }

        // Get the secret ID for this index
        let secret_id = self.secret_ids.get(index).ok_or_else(|| {
            AgentError::other(Box::new(std::io::Error::other("Invalid key index")))
        })?;

        // Fetch via Trait (gets both key and value in one call)
        let secret_data = self
            .fetcher
            .get_secret(*secret_id)
            .await
            .map_err(|e| AgentError::other(Box::new(std::io::Error::other(e.to_string()))))?;

        // Parse
        let key = PrivateKey::from_openssh(&secret_data.value)
            .map_err(|e| AgentError::other(Box::new(std::io::Error::other(e.to_string()))))?;

        // Update both caches
        let mut key_cache = self.cached_keys.lock().unwrap();
        if let Some(slot) = key_cache.get_mut(index) {
            *slot = Some(key.clone());
        }

        let mut name_cache = self.cached_key_names.lock().unwrap();
        if let Some(slot) = name_cache.get_mut(index) {
            *slot = Some(secret_data.name);
        }

        Ok(key)
    }

    /// Returns the cached secret name for `index`, or a default placeholder if unavailable.
    fn get_cached_key_name(&self, index: usize) -> String {
        let cache = self.cached_key_names.lock().unwrap();
        // write a placeholder key name to be shown as key comment
        cache
            .get(index)
            .and_then(|opt| opt.clone())
            .unwrap_or_else(|| "bitwarden-sdk-key".to_string())
    }
}

#[async_trait]
impl<F: SecretFetcher + Clone + 'static> Session for BitwardenAgent<F> {
    async fn request_identities(&mut self) -> Result<Vec<Identity>, AgentError> {
        debug!("Request identities called");

        let mut identities = Vec::new();

        for index in 0..self.secret_ids.len() {
            match self.get_private_key(index).await {
                Ok(key) => {
                    let pubkey = key.public_key();

                    // Log the public key details for debugging
                    let key_data = pubkey.key_data();
                    debug!(
                        "Returning identity {} - algorithm: {:?}, fingerprint: {}",
                        index,
                        pubkey.algorithm(),
                        pubkey.fingerprint(ssh_key::HashAlg::Sha256)
                    );

                    // Also log the key in authorized_keys format for comparison
                    let auth_key_format =
                        pubkey.to_openssh().unwrap_or_else(|_| "error".to_string());
                    debug!("Public key {} (OpenSSH format): {}", index, auth_key_format);

                    identities.push(Identity {
                        credential: PublicCredential::Key(key_data.clone()),
                        comment: self.get_cached_key_name(index),
                    });
                }
                Err(e) => {
                    // Log warning but continue with other keys
                    let secret_id = self
                        .secret_ids
                        .get(index)
                        .map(|id| id.to_string())
                        .unwrap_or_else(|| "unknown".to_string());
                    warn!(
                        "Failed to load key at position {} (secret ID: {}): {}. Skipping this key.",
                        index, secret_id, e
                    );
                }
            }
        }

        Ok(identities)
    }

    async fn sign(&mut self, request: SignRequest) -> Result<Signature, AgentError> {
        debug!(
            "Sign request - flags: 0x{:x}, data length: {} bytes",
            request.flags,
            request.data.len()
        );

        // Find which key matches the requested public key
        for index in 0..self.secret_ids.len() {
            match self.get_private_key(index).await {
                Ok(key) => {
                    let pubkey = key.public_key();

                    // Compare the public keys
                    if let PublicCredential::Key(request_key_data) = &request.credential {
                        // Skip if pubkeys do not match and continue with other configured keys
                        if pubkey.key_data() != request_key_data {
                            continue;
                        }

                        let signature_bytes = sign_data(&key, &request.data, request.flags)
                            .inspect_err(|e| warn!("Failed to sign with key {}: {}", index, e))?;

                        debug!(
                            "Signature created successfully with key {}, algorithm: {}, {} bytes",
                            index,
                            signature_bytes.algorithm(),
                            signature_bytes.as_bytes().len()
                        );

                        // Return the signature in SSH agent format
                        return Ok(signature_bytes);
                    }
                }
                Err(e) => {
                    // Log warning and continue trying other keys
                    let secret_id = self
                        .secret_ids
                        .get(index)
                        .map(|id| id.to_string())
                        .unwrap_or_else(|| "unknown".to_string());
                    warn!(
                        "Failed to load key {} (secret ID: {}) while signing: {}. Trying next key.",
                        index, secret_id, e
                    );
                    continue;
                }
            }
        }

        // No matching key found
        Err(AgentError::other(Box::new(std::io::Error::other(
            "Key not found",
        ))))
    }

    async fn extension(&mut self, extension: Extension) -> Result<Option<Extension>, AgentError> {
        debug!("Extension request: {}", extension.name);

        // Return None to indicate the extension is not supported but don't error
        // This allows clients to gracefully handle unsupported extensions
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::HashMap;
    use std::sync::OnceLock;

    use rand_core::OsRng;
    use rsa::pkcs1v15::VerifyingKey;
    use signature::Verifier;
    use ssh_key::LineEnding;
    use ssh_key::private::Ed25519Keypair;

    #[derive(Clone)]
    struct MockFetcher {
        /// Secret ID -> (name, value)
        secrets: HashMap<Uuid, (String, String)>,
    }

    #[async_trait]
    impl SecretFetcher for MockFetcher {
        async fn get_secret(&self, id: Uuid) -> Result<SecretData> {
            self.secrets
                .get(&id)
                .map(|(name, value)| SecretData {
                    name: name.clone(),
                    value: value.clone(),
                })
                .ok_or_else(|| anyhow::anyhow!("secret not found"))
        }
    }

    /// Ephemeral RSA key, generated once per test run (keygen is slow in debug builds)
    fn rsa_ssh_key() -> PrivateKey {
        static KEY: OnceLock<PrivateKey> = OnceLock::new();
        KEY.get_or_init(|| {
            let keypair = RsaKeypair::random(&mut OsRng, 2048).unwrap();
            PrivateKey::new(KeypairData::Rsa(keypair), "rsa-test").unwrap()
        })
        .clone()
    }

    /// rsa 0.10 public key built straight from the SSH public key components
    fn rsa_public_key(key: &PrivateKey) -> rsa::PublicKey {
        let public = key.public_key().key_data().rsa().unwrap();
        let n = public.n.as_positive_bytes().unwrap();
        let e = public.e.as_positive_bytes().unwrap();
        rsa::PublicKey::new(
            BoxedUint::from_be_slice(n, n.len() as u32 * 8).unwrap(),
            BoxedUint::from_be_slice(e, e.len() as u32 * 8).unwrap(),
        )
        .unwrap()
    }

    /// Verify with rsa 0.10 directly and with ssh-key's independent rsa 0.9 verifier
    fn verify_rsa(
        verifier: &impl rsa::signature::Verifier<rsa::pkcs1v15::Signature>,
        key: &PrivateKey,
        data: &[u8],
        signature: &Signature,
    ) -> bool {
        let rsa_signature = rsa::pkcs1v15::Signature::try_from(signature.as_bytes()).unwrap();
        let rsa10_ok = verifier.verify(data, &rsa_signature).is_ok();
        let ssh_key_ok = Verifier::verify(key.public_key().key_data(), data, signature).is_ok();
        assert_eq!(rsa10_ok, ssh_key_ok, "verifiers disagree");
        rsa10_ok
    }

    fn ed25519_ssh_key() -> PrivateKey {
        let keypair = Ed25519Keypair::from_seed(&[7u8; 32]);
        PrivateKey::new(KeypairData::Ed25519(keypair), "ed25519-test").unwrap()
    }

    /// Build an agent whose secrets hold the given keys in OpenSSH format
    fn agent_with(keys: &[&PrivateKey]) -> BitwardenAgent<MockFetcher> {
        let mut secrets = HashMap::new();
        let mut ids = Vec::new();
        for key in keys {
            let id = Uuid::new_v4();
            let value = key.to_openssh(LineEnding::LF).unwrap().to_string();
            secrets.insert(id, (key.comment().to_string(), value));
            ids.push(id);
        }
        BitwardenAgent::new(Arc::new(MockFetcher { secrets }), ids)
    }

    fn sign_request(key: &PrivateKey, data: &[u8], flags: u32) -> SignRequest {
        SignRequest {
            credential: PublicCredential::Key(key.public_key().key_data().clone()),
            data: data.to_vec(),
            flags,
        }
    }

    /// Binary payload covering every byte value, including NUL and high bytes
    fn binary_payload() -> Vec<u8> {
        (0..=255u8).chain((0..=255u8).rev()).collect()
    }

    #[tokio::test]
    async fn test_request_identities_returns_public_keys() {
        let rsa_key = rsa_ssh_key();
        let ed_key = ed25519_ssh_key();
        let mut agent = agent_with(&[&rsa_key, &ed_key]);

        let identities = agent.request_identities().await.unwrap();

        assert_eq!(identities.len(), 2);
        assert_eq!(
            identities[0].credential,
            PublicCredential::Key(rsa_key.public_key().key_data().clone())
        );
        assert_eq!(identities[0].comment, "rsa-test");
        assert_eq!(
            identities[1].credential,
            PublicCredential::Key(ed_key.public_key().key_data().clone())
        );
    }

    #[tokio::test]
    async fn test_sign_rsa_sha2_256_produces_valid_signature() {
        let key = rsa_ssh_key();
        let mut agent = agent_with(&[&key]);
        let data = binary_payload();

        let signature = agent
            .sign(sign_request(&key, &data, RSA_SHA2_256))
            .await
            .unwrap();

        assert_eq!(signature.algorithm().as_str(), "rsa-sha2-256");
        let verifier = VerifyingKey::<Sha256>::new(rsa_public_key(&key));
        assert!(verify_rsa(&verifier, &key, &data, &signature));
    }

    #[tokio::test]
    async fn test_sign_rsa_sha2_512_produces_valid_signature() {
        let key = rsa_ssh_key();
        let mut agent = agent_with(&[&key]);
        let data = binary_payload();

        let signature = agent
            .sign(sign_request(&key, &data, RSA_SHA2_512))
            .await
            .unwrap();

        assert_eq!(signature.algorithm().as_str(), "rsa-sha2-512");
        let verifier = VerifyingKey::<Sha512>::new(rsa_public_key(&key));
        assert!(verify_rsa(&verifier, &key, &data, &signature));
        // Signature must cover the exact input bytes
        let mut tampered = data.clone();
        tampered[0] ^= 1;
        assert!(!verify_rsa(&verifier, &key, &tampered, &signature));
    }

    #[test]
    fn test_rsa_hash_from_flags_matches_openssh() {
        assert_eq!(rsa_hash_from_flags(RSA_SHA2_256), HashAlg::Sha256);
        assert_eq!(rsa_hash_from_flags(RSA_SHA2_512), HashAlg::Sha512);
        assert_eq!(
            rsa_hash_from_flags(RSA_SHA2_256 | RSA_SHA2_512),
            HashAlg::Sha256
        );
        assert_eq!(rsa_hash_from_flags(0), HashAlg::Sha512);
    }

    #[tokio::test]
    async fn test_sign_ed25519_produces_valid_signature() {
        let key = ed25519_ssh_key();
        let mut agent = agent_with(&[&key]);
        let data = binary_payload();

        let signature = agent.sign(sign_request(&key, &data, 0)).await.unwrap();

        assert_eq!(signature.algorithm(), Algorithm::Ed25519);
        Verifier::verify(key.public_key().key_data(), &data, &signature).unwrap();
    }

    #[tokio::test]
    async fn test_sign_unknown_key_fails() {
        let configured = ed25519_ssh_key();
        let unknown = rsa_ssh_key();
        let mut agent = agent_with(&[&configured]);

        let result = agent
            .sign(sign_request(&unknown, b"data", RSA_SHA2_512))
            .await;

        assert!(result.is_err());
    }
}
