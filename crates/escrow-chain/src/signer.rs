//! Where the relayer's Ed25519 signatures come from. The local [`Signer`] is one [`SignatureProvider`];
//! [`VaultTransitSigner`] keeps the key inside HashiCorp Vault Transit, so the secret never reaches this
//! process. A cloud KMS (AWS KMS or GCP KMS both hold Ed25519 keys) is one more implementation of the trait.
//!
//! The Vault token is renewed before it expires (`auth/token/renew-self`). When no token is configured,
//! an optional AppRole login mints one. A failed renewal is logged as an alert.

use crate::{error::ChainError, keys::Signer};
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, de::DeserializeOwned};
use std::{
    collections::HashMap,
    sync::{Mutex, RwLock},
    time::{Duration, Instant},
};

const MAX_ATTEMPTS: u32 = 3;
const RETRY_BACKOFF: Duration = Duration::from_millis(250);
/// Renew once half the lease has elapsed, so a slow renewal cannot race expiry.
const RENEW_AFTER_FRACTION: f64 = 0.5;

/// Signs transaction hashes for one Stellar account. An implementation must never return a signature
/// that the account's public key does not verify.
#[async_trait]
pub trait SignatureProvider: Send + Sync {
    /// The raw Ed25519 public key (the account's 32 bytes) that `sign` produces signatures for.
    async fn public_key(&self) -> Result<[u8; 32], ChainError>;
    /// Ed25519 signature over a 32-byte payload hash, such as a Stellar transaction hash.
    async fn sign(&self, payload_hash: [u8; 32]) -> Result<[u8; 64], ChainError>;
}

#[async_trait]
impl SignatureProvider for Signer {
    async fn public_key(&self) -> Result<[u8; 32], ChainError> {
        Ok(self.public_bytes())
    }

    async fn sign(&self, payload_hash: [u8; 32]) -> Result<[u8; 64], ChainError> {
        Ok(Signer::sign(self, &payload_hash))
    }
}

/// Signs with a Vault Transit `ed25519` key (`POST /v1/transit/sign/<key>`). The token is sent only in the
/// `X-Vault-Token` header; it never appears in `Debug` output or in an error message.
pub struct VaultTransitSigner {
    http: reqwest::Client,
    addr: String,
    key: String,
    token: RwLock<String>,
    role_id: Option<String>,
    secret_id: Option<String>,
    /// When the current token should be renewed (absent until a lease is known).
    renew_at: Mutex<Option<Instant>>,
}

impl std::fmt::Debug for VaultTransitSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaultTransitSigner").field("key", &self.key).finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct Envelope<T> {
    data: T,
}

#[derive(Deserialize)]
struct KeyRead {
    latest_version: u32,
    keys: HashMap<String, KeyVersion>,
}

#[derive(Deserialize)]
struct KeyVersion {
    public_key: String,
}

#[derive(Deserialize)]
struct SignOut {
    signature: String,
}

/// `auth` block of a token create/renew/login answer.
#[derive(Deserialize)]
struct AuthOut {
    #[serde(default)]
    client_token: String,
    #[serde(default)]
    lease_duration: i64,
    #[serde(default)]
    renewable: bool,
}

#[derive(Deserialize)]
struct AuthEnvelope {
    auth: AuthOut,
}

#[derive(serde::Serialize)]
struct AppRoleLogin<'a> {
    role_id: &'a str,
    secret_id: &'a str,
}

impl VaultTransitSigner {
    /// `addr` is the Vault base URL (`VAULT_ADDR`), `key` the transit key's name and `token` a Vault token.
    pub fn new(addr: &str, key: &str, token: String) -> Result<Self, ChainError> {
        let http = reqwest::Client::builder().timeout(Duration::from_secs(5)).build()?;
        Ok(Self {
            http,
            addr: addr.trim_end_matches('/').to_string(),
            key: key.to_string(),
            token: RwLock::new(token),
            role_id: None,
            secret_id: None,
            renew_at: Mutex::new(None),
        })
    }

    /// Logs in with AppRole (`POST /v1/auth/approle/login`) instead of a pre-minted token.
    pub async fn with_approle(addr: &str, key: &str, role_id: String, secret_id: String) -> Result<Self, ChainError> {
        let http = reqwest::Client::builder().timeout(Duration::from_secs(5)).build()?;
        let s = Self {
            http,
            addr: addr.trim_end_matches('/').to_string(),
            key: key.to_string(),
            token: RwLock::new(String::new()),
            role_id: Some(role_id),
            secret_id: Some(secret_id),
            renew_at: Mutex::new(None),
        };
        s.login_approle().await?;
        Ok(s)
    }

    /// Sends one request and decodes Vault's `{"data": …}` answer. Only transient failures are retried.
    /// Vault's own error text is never copied into the error, so nothing sensitive reaches the logs.
    async fn call<T: DeserializeOwned>(&self, build: impl Fn() -> reqwest::RequestBuilder) -> Result<T, ChainError> {
        let mut attempt = 1;
        loop {
            let result: Result<T, ChainError> = async {
                let token = self.token.read().unwrap().clone();
                let resp = build().header("X-Vault-Token", token.as_str()).send().await?;
                let status = resp.status();
                if status.is_success() {
                    let body: Envelope<T> = resp.json().await?;
                    return Ok(body.data);
                }
                Err(match status.as_u16() {
                    401 | 403 => ChainError::Rejected("vault denied the request; check the token and its policy".into()),
                    429 | 500..=599 => ChainError::Http(format!("vault answered {status}")),
                    _ => ChainError::Invalid(format!("vault answered {status}")),
                })
            }
            .await;
            match result {
                Err(e) if e.is_transient() && attempt < MAX_ATTEMPTS => {
                    tokio::time::sleep(RETRY_BACKOFF * attempt).await;
                    attempt += 1;
                }
                other => return other,
            }
        }
    }

    /// Stores the lease duration from a token answer and schedules the next renewal.
    fn note_lease(&self, auth: &AuthOut) {
        if auth.lease_duration <= 0 {
            return;
        }
        let renew_in = Duration::from_secs_f64(auth.lease_duration as f64 * RENEW_AFTER_FRACTION);
        *self.renew_at.lock().unwrap() = Some(Instant::now() + renew_in);
    }

    /// AppRole login: exchanges role_id/secret_id for a client token.
    async fn login_approle(&self) -> Result<(), ChainError> {
        let (Some(role_id), Some(secret_id)) = (self.role_id.as_deref(), self.secret_id.as_deref()) else {
            return Err(ChainError::Invalid("vault approle login needs a role id and a secret id".into()));
        };
        let url = format!("{}/v1/auth/approle/login", self.addr);
        let body = AppRoleLogin { role_id, secret_id };
        let out: AuthEnvelope = async {
            let resp = self.http.post(url.as_str()).json(&body).send().await?;
            let status = resp.status();
            if status.is_success() {
                return Ok(resp.json::<AuthEnvelope>().await?);
            }
            Err(match status.as_u16() {
                401 | 403 => ChainError::Rejected("vault denied the approle login; check the role and secret id".into()),
                429 | 500..=599 => ChainError::Http(format!("vault answered {status}")),
                _ => ChainError::Invalid(format!("vault answered {status}")),
            })
        }
        .await?;
        if out.auth.client_token.is_empty() {
            return Err(ChainError::Decode("vault approle login returned no client token".into()));
        }
        self.note_lease(&out.auth);
        *self.token.write().unwrap() = out.auth.client_token;
        Ok(())
    }

    /// Renews the current token before it expires. Failure is an alert: the relayer would otherwise
    /// fail every signature until restart.
    async fn renew_self(&self) -> Result<(), ChainError> {
        let url = format!("{}/v1/auth/token/renew-self", self.addr);
        let token = self.token.read().unwrap().clone();
        if token.is_empty() {
            return Err(ChainError::Rejected("vault has no token to renew".into()));
        }
        let result: Result<AuthOut, ChainError> = async {
            let resp = self.http.post(url.as_str()).header("X-Vault-Token", token.as_str()).send().await?;
            let status = resp.status();
            if status.is_success() {
                let env: AuthEnvelope = resp.json().await?;
                return Ok(env.auth);
            }
            Err(match status.as_u16() {
                401 | 403 => ChainError::Rejected("vault denied token renewal; the token may be expired".into()),
                429 | 500..=599 => ChainError::Http(format!("vault answered {status}")),
                _ => ChainError::Invalid(format!("vault answered {status}")),
            })
        }
        .await;
        match result {
            Ok(auth) => {
                self.note_lease(&auth);
                if !auth.client_token.is_empty() {
                    *self.token.write().unwrap() = auth.client_token;
                }
                Ok(())
            }
            Err(e) => {
                tracing::error!(error = %e, "vault token renewal failed; signatures will start failing when the token expires");
                // One fallback: AppRole can mint a fresh token if configured.
                if self.role_id.is_some() {
                    return self.login_approle().await;
                }
                Err(e)
            }
        }
    }

    /// Renews (or re-logs in) when the current token is past half its lease.
    async fn ensure_fresh_token(&self) -> Result<(), ChainError> {
        let due = self.renew_at.lock().unwrap().map(|t| Instant::now() >= t).unwrap_or(false);
        if !due {
            return Ok(());
        }
        if self.role_id.is_some() && self.token.read().unwrap().is_empty() {
            return self.login_approle().await;
        }
        self.renew_self().await
    }
}

#[async_trait]
impl SignatureProvider for VaultTransitSigner {
    async fn public_key(&self) -> Result<[u8; 32], ChainError> {
        self.ensure_fresh_token().await?;
        let url = format!("{}/v1/transit/keys/{}", self.addr, self.key);
        let read: KeyRead = self.call(|| self.http.get(url.as_str())).await?;
        let latest =
            read.keys.get(&read.latest_version.to_string()).ok_or_else(|| ChainError::Decode("vault key has no latest version".into()))?;
        decode_public_key(&latest.public_key)
    }

    async fn sign(&self, payload_hash: [u8; 32]) -> Result<[u8; 64], ChainError> {
        self.ensure_fresh_token().await?;
        let url = format!("{}/v1/transit/sign/{}", self.addr, self.key);
        let body = serde_json::json!({ "input": STANDARD.encode(payload_hash) });
        let out: SignOut = self.call(|| self.http.post(url.as_str()).json(&body)).await?;
        let sig = parse_signature(&out.signature)?;
        // Check the answer against the key Vault reports, so a key-version mismatch or a bad reply never reaches the chain.
        let pk = self.public_key().await?;
        let vk = VerifyingKey::from_bytes(&pk).map_err(|_| ChainError::Decode("vault key is not a valid ed25519 public key".into()))?;
        vk.verify_strict(&payload_hash, &Signature::from_bytes(&sig))
            .map_err(|_| ChainError::Decode("vault signature does not verify against its key".into()))?;
        Ok(sig)
    }
}

fn decode_public_key(b64: &str) -> Result<[u8; 32], ChainError> {
    let raw = STANDARD.decode(b64).map_err(|_| ChainError::Decode("vault public key is not base64".into()))?;
    <[u8; 32]>::try_from(raw.as_slice()).map_err(|_| ChainError::Decode("vault public key is not 32 bytes".into()))
}

/// Vault answers `vault:v<version>:<base64>`.
fn parse_signature(raw: &str) -> Result<[u8; 64], ChainError> {
    let mut parts = raw.splitn(3, ':');
    let (Some("vault"), Some(_version), Some(b64)) = (parts.next(), parts.next(), parts.next()) else {
        return Err(ChainError::Decode("vault signature has an unexpected format".into()));
    };
    let bytes = STANDARD.decode(b64).map_err(|_| ChainError::Decode("vault signature is not base64".into()))?;
    <[u8; 64]>::try_from(bytes.as_slice()).map_err(|_| ChainError::Decode("vault signature is not 64 bytes".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_vault_signature() {
        let sig = [7u8; 64];
        assert_eq!(parse_signature(&format!("vault:v1:{}", STANDARD.encode(sig))).unwrap(), sig);
    }

    #[test]
    fn rejects_malformed_vault_signatures() {
        assert!(parse_signature("garbage").is_err());
        assert!(parse_signature("other:v1:AAAA").is_err());
        assert!(parse_signature(&format!("vault:v1:{}", STANDARD.encode([1u8; 63]))).is_err());
        assert!(parse_signature("vault:v1:not base64!!").is_err());
    }

    #[test]
    fn vault_debug_output_hides_the_token_and_the_address() {
        let s = VaultTransitSigner::new("https://vault.internal:8200", "relayer", "s.SECRETTOKEN".into()).unwrap();
        let d = format!("{s:?}");
        assert!(d.contains("relayer"));
        assert!(!d.contains("SECRETTOKEN") && !d.contains("vault.internal"));
    }

    #[tokio::test]
    async fn local_signer_satisfies_the_provider_contract() {
        let (_, s) = crate::keys::testing::identity(4);
        let hash = [9u8; 32];
        let sig = SignatureProvider::sign(&s, hash).await.unwrap();
        assert!(crate::keys::verify(&s.address(), &hash, &sig));
        assert_eq!(SignatureProvider::public_key(&s).await.unwrap(), s.public_bytes());
    }
}
