//! Device tokens, server-side auth-key hashing and prelogin salts.

use std::sync::{Arc, OnceLock};

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use axum::extract::FromRequestParts;
use axum::http::header;
use axum::http::request::Parts;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

use crate::AppState;
use crate::error::ApiError;

/// The authenticated device behind a request's bearer token.
#[derive(Debug, Clone, Copy)]
pub struct DeviceAuth {
    pub account_id: Uuid,
    pub device_id: Uuid,
}

impl FromRequestParts<AppState> for DeviceAuth {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let token = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or(ApiError::Unauthorized)?;
        authenticate(&state.db, token).await
    }
}

/// Resolves a bearer token to its device.
pub async fn authenticate(db: &PgPool, token: &str) -> Result<DeviceAuth, ApiError> {
    let (device_id, account_id, stale): (Uuid, Uuid, bool) = sqlx::query_as(
        "SELECT id, account_id, last_seen < now() - interval '5 minutes' FROM devices WHERE token_hash = $1",
    )
    .bind(token_hash(token).as_slice())
    .fetch_optional(db)
    .await?
    .ok_or(ApiError::Unauthorized)?;
    // Only write last_seen occasionally so reads stay read-only.
    if stale {
        sqlx::query("UPDATE devices SET last_seen = now() WHERE id = $1")
            .bind(device_id)
            .execute(db)
            .await?;
    }
    Ok(DeviceAuth {
        account_id,
        device_id,
    })
}

/// A fresh 256-bit bearer token and the hash stored in place of it. The token
/// is high-entropy, so a plain SHA-256 is enough to make a DB leak useless.
pub fn new_device_token() -> (String, [u8; 32]) {
    let mut raw = [0u8; 32];
    OsRng.fill_bytes(&mut raw);
    let token = URL_SAFE_NO_PAD.encode(raw);
    let hash = token_hash(&token);
    (token, hash)
}

fn token_hash(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

fn argon2() -> Argon2<'static> {
    // The client already ran a strong Argon2id over the passphrase; this second
    // hash only stops a DB leak from yielding a usable auth key, so it can be cheap.
    Argon2::new(
        Algorithm::Argon2id,
        Version::V0x13,
        Params::new(19 * 1024, 2, 1, None).expect("valid params"),
    )
}

/// Each hash holds ~19 MiB, so the number running at once is capped; past the
/// cap, requests are refused rather than queued, which keeps memory bounded
/// however many addresses a flood comes from.
fn hash_permit() -> Result<OwnedSemaphorePermit, ApiError> {
    static SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    let slots = SLOTS.get_or_init(|| {
        let cpus = std::thread::available_parallelism().map_or(2, usize::from);
        Arc::new(Semaphore::new(cpus * 2))
    });
    Arc::clone(slots)
        .try_acquire_owned()
        .map_err(|_| ApiError::Busy)
}

pub async fn hash_auth_key(auth_key: Vec<u8>) -> Result<String, ApiError> {
    let permit = hash_permit()?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let salt = SaltString::generate(&mut OsRng);
        Ok(argon2()
            .hash_password(&auth_key, &salt)
            .map_err(|e| anyhow::anyhow!(e))?
            .to_string())
    })
    .await
    .map_err(anyhow::Error::from)?
}

/// Verifies `auth_key` against a stored hash. With `None` (unknown login) it
/// verifies against a dummy hash, so both cases take the same time.
pub async fn verify_auth_key(auth_key: Vec<u8>, stored: Option<String>) -> Result<bool, ApiError> {
    let permit = hash_permit()?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        static DUMMY: OnceLock<String> = OnceLock::new();
        let known = stored.is_some();
        let stored = stored.unwrap_or_else(|| {
            DUMMY
                .get_or_init(|| {
                    let salt = SaltString::generate(&mut OsRng);
                    argon2()
                        .hash_password(b"dummy", &salt)
                        .expect("hashing succeeds")
                        .to_string()
                })
                .clone()
        });
        let parsed = PasswordHash::new(&stored).map_err(|e| anyhow::anyhow!(e))?;
        Ok(known && argon2().verify_password(&auth_key, &parsed).is_ok())
    })
    .await
    .map_err(anyhow::Error::from)?
}

/// Deterministic salt for a login that doesn't exist, so prelogin responses
/// don't reveal which accounts exist.
pub fn fake_salt(server_secret: &[u8], login: &str) -> Vec<u8> {
    let mut mac =
        <Hmac<Sha256> as Mac>::new_from_slice(server_secret).expect("HMAC accepts any key length");
    mac.update(b"ubs/prelogin-salt\0");
    mac.update(login.as_bytes());
    mac.finalize().into_bytes()[..16].to_vec()
}
