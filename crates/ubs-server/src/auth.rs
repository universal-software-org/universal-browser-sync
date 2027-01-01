//! Bearer-token extraction and device tokens. The Argon2 hashing of auth keys is in `password.rs`.

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{HeaderMap, header};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};
use ubs_store_proto::StoreError;

use crate::AppState;
use crate::error::ApiError;
use crate::store::{DeviceStore, Store};

/// The authenticated device behind a request's bearer token.
pub use ubs_store_proto::DeviceAuth;

impl FromRequestParts<AppState> for DeviceAuth {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let token = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or(ApiError::Store(StoreError::Unauthorized))?;
        authenticate(&state.store, token).await
    }
}

/// Resolves a bearer token to its device.
pub async fn authenticate(store: &Store, token: &str) -> Result<DeviceAuth, ApiError> {
    let hash = token_hash(token).ok_or(ApiError::Store(StoreError::Unauthorized))?;
    store.authenticate(&hash).await
}

/// The fewest characters accepted in a static bearer token (`UBS_ADMIN_TOKEN`, `UBS_STORE_TOKEN`).
pub const MIN_TOKEN_LEN: usize = 32;

/// Whether the request carries `Authorization: Bearer <token>` for the token whose SHA-256 is
/// `expected`. Compares digests in constant time.
pub fn bearer_matches(headers: &HeaderMap, expected: &[u8; 32]) -> bool {
    let Some(got) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|t| <[u8; 32]>::from(Sha256::digest(t.as_bytes())))
    else {
        return false;
    };
    got.iter().zip(expected).fold(0u8, |d, (a, b)| d | (a ^ b)) == 0
}

/// A fresh bearer token for a device in `cell`, `<cell>.<256-bit secret>`, and
/// the hash stored in place of it. The secret is high-entropy, so a plain
/// SHA-256 is enough to make a DB leak useless.
pub fn new_device_token(cell: &str) -> (String, [u8; 32]) {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).expect("system random number generator");
    let token = ubs_proto::cell::token(cell, &URL_SAFE_NO_PAD.encode(raw));
    let hash = token_hash(&token).expect("a token made for a valid cell");
    (token, hash)
}

/// The hash a token is stored under: of its secret only, so the cell in front
/// can change when the account moves. `None` for a token without a cell.
pub fn token_hash(token: &str) -> Option<[u8; 32]> {
    let (_, secret) = ubs_proto::cell::split_token(token)?;
    Some(Sha256::digest(secret.as_bytes()).into())
}
