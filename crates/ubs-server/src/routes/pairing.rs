//! Device pairing relay. See the protocol outline in `ubs_proto`.
//!
//! The server relays public keys and an encrypted blob. It cannot read the
//! account key: the blob is sealed under a key derived from both devices'
//! X25519 keys *and* a secret in the pairing code, which the server never sees.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use data_encoding::BASE32_NOPAD;
use sha2::{Digest, Sha256};
use ubs_proto::{
    PairingComplete, PairingCreate, PairingCreated, PairingDeviceInfo, PairingJoin, PairingJoined,
    PairingView,
};

use crate::AppState;
use crate::auth::DeviceAuth;
use crate::error::{ApiError, ApiResult, ErrorBody};
use crate::store::{DeviceStore, PairingStore};

const TTL_SECS: i64 = 5 * 60;
const PUBLIC_KEY_LEN: usize = 32;
const TOKEN_HASH_LEN: usize = 32;
/// A sealed `DeviceMeta`: version (1) + nonce (24) + padded plaintext + tag (16), at most 1 KiB.
const META_MIN_LEN: usize = 1 + 24 + 16;
const META_MAX_LEN: usize = 1024;
/// The sealed account key: version (1) + nonce (24) + 32-byte key + tag (16).
const SEALED_LEN: usize = 73;
pub const SECRET_HEADER: &str = "x-pairing-secret";

/// 80-bit channel IDs in unpadded base32: short enough to type, long enough
/// that guessing one inside its five-minute life is hopeless.
fn new_channel_id() -> String {
    let mut bytes = [0u8; 10];
    getrandom::fill(&mut bytes).expect("system random number generator");
    BASE32_NOPAD.encode(&bytes)
}

fn secret_hash(secret: &str) -> Vec<u8> {
    Sha256::digest(secret.as_bytes()).to_vec()
}

/// New device: opens a pairing channel.
#[utoipa::path(post, path = "/pairing", tag = "pairing", request_body = PairingCreate,
    responses((status = 201, body = PairingCreated)))]
pub async fn create(
    State(state): State<AppState>,
    Json(req): Json<PairingCreate>,
) -> ApiResult<(StatusCode, Json<PairingCreated>)> {
    if req.public_key.len() != PUBLIC_KEY_LEN {
        return Err(ApiError::bad_request("public_key must be 32 bytes"));
    }
    if req.token_hash.len() != TOKEN_HASH_LEN {
        return Err(ApiError::bad_request("token_hash must be 32 bytes"));
    }
    let taken = state.store.token_in_use(&req.token_hash).await?;
    if taken {
        return Err(ApiError::Conflict(
            "token_in_use",
            "this device token is already in use".into(),
        ));
    }
    let id = new_channel_id();
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).expect("system random number generator");
    let secret = URL_SAFE_NO_PAD.encode(raw);
    let expires = state
        .store
        .create_pairing(
            &id,
            &secret_hash(&secret),
            &req.public_key,
            &req.token_hash,
            TTL_SECS,
        )
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(PairingCreated {
            channel_id: id,
            secret,
            expires,
        }),
    ))
}

/// New device: uploads its name and browser, sealed under a key from the pairing
/// code's secret (which the server never sees), so the approver can show them.
#[utoipa::path(put, path = "/pairing/{id}/device", tag = "pairing",
    params(("id" = String, Path), ("X-Pairing-Secret" = String, Header)), request_body = PairingDeviceInfo,
    responses((status = 204), (status = 400, body = ErrorBody), (status = 404, body = ErrorBody, description = "Unknown or expired")))]
pub async fn device_info(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(req): Json<PairingDeviceInfo>,
) -> ApiResult<StatusCode> {
    let secret = headers
        .get(SECRET_HEADER)
        .and_then(|v| v.to_str().ok())
        .ok_or(ApiError::NotFound)?;
    if !(META_MIN_LEN..=META_MAX_LEN).contains(&req.meta.len()) || req.meta[0] != 2 {
        return Err(ApiError::bad_request(
            "meta must be an encrypted envelope of at most 1024 bytes",
        ));
    }
    let updated = state
        .store
        .set_pairing_meta(&id, &secret_hash(secret), &req.meta)
        .await?;
    if !updated {
        Err(ApiError::NotFound)
    } else {
        Ok(StatusCode::NO_CONTENT)
    }
}

/// New device: polls the channel. Once the pairing is complete, returns the
/// sealed account key and the new device's session, then deletes the channel.
#[utoipa::path(get, path = "/pairing/{id}", tag = "pairing",
    params(("id" = String, Path), ("X-Pairing-Secret" = String, Header)),
    responses((status = 200, body = PairingView), (status = 404, body = ErrorBody, description = "Unknown or expired")))]
pub async fn poll(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Json<PairingView>> {
    let secret = headers
        .get(SECRET_HEADER)
        .and_then(|v| v.to_str().ok())
        .ok_or(ApiError::NotFound)?;
    state
        .store
        .poll_pairing(&id, &secret_hash(secret))
        .await?
        .map(Json)
        .ok_or(ApiError::NotFound)
}

/// Existing device: joins a channel, binding it to its account.
#[utoipa::path(post, path = "/pairing/{id}/join", tag = "pairing", security(("device_token" = [])),
    params(("id" = String, Path)), request_body = PairingJoin, responses(
        (status = 200, body = PairingJoined),
        (status = 404, body = ErrorBody, description = "Unknown or expired"),
        (status = 409, body = ErrorBody, description = "Already joined by a device"),
    ))]
pub async fn join(
    State(state): State<AppState>,
    auth: DeviceAuth,
    Path(id): Path<String>,
    Json(req): Json<PairingJoin>,
) -> ApiResult<Json<PairingJoined>> {
    if req.public_key.len() != PUBLIC_KEY_LEN {
        return Err(ApiError::bad_request("public_key must be 32 bytes"));
    }
    state
        .store
        .join_pairing(&id, auth.account_id, auth.device_id, &req.public_key)
        .await
        .map(Json)
}

/// Existing device: delivers the sealed account key; the server registers the new device.
#[utoipa::path(post, path = "/pairing/{id}/complete", tag = "pairing", security(("device_token" = [])),
    params(("id" = String, Path)), request_body = PairingComplete,
    responses((status = 204), (status = 404, body = ErrorBody, description = "Unknown, expired, or not joined by this device")))]
pub async fn complete(
    State(state): State<AppState>,
    auth: DeviceAuth,
    Path(id): Path<String>,
    Json(req): Json<PairingComplete>,
) -> ApiResult<StatusCode> {
    if req.sealed.len() != SEALED_LEN {
        return Err(ApiError::bad_request(
            "sealed must be an encrypted 32-byte key",
        ));
    }
    state
        .store
        .complete_pairing(
            &id,
            auth.account_id,
            auth.device_id,
            &req.sealed,
            state.settings.limits.max_devices_per_account,
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
