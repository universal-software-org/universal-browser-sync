//! Server-side hashing of auth keys (Argon2id behind a cap on concurrent hashes) and the fake salts prelogin returns for unknown logins.

use std::sync::{Arc, OnceLock};
use std::time::Duration;
use ubs_store_proto::StoreError;

use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use argon2::{Algorithm, Argon2, Params, Version};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::error::ApiError;

fn argon2() -> Argon2<'static> {
    // The client already ran a strong Argon2id over the passphrase; this second
    // hash only stops a DB leak from yielding a usable auth key, so it can be cheap.
    Argon2::new(
        Algorithm::Argon2id,
        Version::V0x13,
        Params::new(19 * 1024, 2, 1, None).expect("valid params"),
    )
}

/// How long a request waits for a hashing slot before it is told `busy`.
const HASH_WAIT: Duration = Duration::from_secs(2);

/// Each hash holds ~19 MiB, so the number running at once is capped, which
/// keeps memory bounded however many addresses a flood comes from. Past the
/// cap, requests wait their turn (first come, first served) for a moment, so a
/// burst of sign-ins is smoothed out instead of refused, and only then get
/// `busy`.
async fn hash_permit() -> Result<OwnedSemaphorePermit, ApiError> {
    static SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    let slots = SLOTS.get_or_init(|| {
        let cpus = std::thread::available_parallelism().map_or(2, usize::from);
        Arc::new(Semaphore::new(cpus * 2))
    });
    match tokio::time::timeout(HASH_WAIT, Arc::clone(slots).acquire_owned()).await {
        Ok(Ok(permit)) => Ok(permit),
        _ => Err(ApiError::Store(StoreError::Busy)),
    }
}

pub async fn hash_auth_key(auth_key: Vec<u8>) -> Result<String, ApiError> {
    let permit = hash_permit().await?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        // A random salt is generated for each hash.
        Ok(argon2()
            .hash_password(&auth_key)
            .map_err(|e| anyhow::anyhow!(e))?
            .to_string())
    })
    .await
    .map_err(anyhow::Error::from)?
}

/// Verifies `auth_key` against a stored hash. With `None` (unknown login) it
/// verifies against a dummy hash, so both cases take the same time.
pub async fn verify_auth_key(auth_key: Vec<u8>, stored: Option<String>) -> Result<bool, ApiError> {
    let permit = hash_permit().await?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        static DUMMY: OnceLock<String> = OnceLock::new();
        let known = stored.is_some();
        let stored = stored.unwrap_or_else(|| {
            DUMMY
                .get_or_init(|| {
                    argon2()
                        .hash_password(b"dummy")
                        .expect("hashing succeeds")
                        .to_string()
                })
                .clone()
        });
        Ok(known && argon2().verify_password(&auth_key, stored.as_str()).is_ok())
    })
    .await
    .map_err(anyhow::Error::from)?
}

/// Deterministic salt for a login that doesn't exist, so prelogin responses
/// don't reveal which accounts exist.
pub fn fake_salt(server_secret: &[u8], login: &str) -> Vec<u8> {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(server_secret)
        .expect("HMAC accepts any key length");
    mac.update(b"ubs/prelogin-salt\0");
    mac.update(login.as_bytes());
    mac.finalize().into_bytes()[..16].to_vec()
}
