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
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};
use ubs_proto::{
    PairedSession, PairingComplete, PairingCreate, PairingCreated, PairingDeviceInfo, PairingJoin,
    PairingJoined, PairingView,
};
use uuid::Uuid;

use super::accounts::{account_keys, insert_device};
use crate::AppState;
use crate::auth::DeviceAuth;
use crate::error::{ApiError, ApiResult, ErrorBody};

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
    OsRng.fill_bytes(&mut bytes);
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
    let taken: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM devices WHERE token_hash = $1)")
            .bind(&req.token_hash)
            .fetch_one(&state.db)
            .await?;
    if taken {
        return Err(ApiError::Conflict(
            "token_in_use",
            "this device token is already in use".into(),
        ));
    }
    let id = new_channel_id();
    let mut raw = [0u8; 32];
    OsRng.fill_bytes(&mut raw);
    let secret = URL_SAFE_NO_PAD.encode(raw);
    let expires: i64 = sqlx::query_scalar(
        "INSERT INTO pairing_channels (id, secret_hash, new_public_key, token_hash, expires_at)
         VALUES ($1, $2, $3, $4, now() + make_interval(secs => $5))
         RETURNING (extract(epoch FROM expires_at) * 1000)::bigint",
    )
    .bind(&id)
    .bind(secret_hash(&secret))
    .bind(&req.public_key)
    .bind(&req.token_hash)
    .bind(TTL_SECS as f64)
    .fetch_one(&state.db)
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
    let result = sqlx::query(
        "UPDATE pairing_channels SET new_device_meta = $3 WHERE id = $1 AND secret_hash = $2 AND expires_at > now()",
    )
    .bind(&id)
    .bind(secret_hash(secret))
    .bind(&req.meta)
    .execute(&state.db)
    .await?;
    if result.rows_affected() == 0 {
        Err(ApiError::NotFound)
    } else {
        Ok(StatusCode::NO_CONTENT)
    }
}

type ChannelRow = (Option<Vec<u8>>, Option<Vec<u8>>, Option<Uuid>, Option<Uuid>);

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
    let mut tx = state.db.begin().await?;
    let row: Option<ChannelRow> = sqlx::query_as(
        "SELECT existing_public_key, sealed, account_id, device_id FROM pairing_channels
         WHERE id = $1 AND secret_hash = $2 AND expires_at > now() FOR UPDATE",
    )
    .bind(&id)
    .bind(secret_hash(secret))
    .fetch_optional(&mut *tx)
    .await?;
    let (existing_public_key, sealed, account_id, device_id) = row.ok_or(ApiError::NotFound)?;

    let mut view = PairingView {
        existing_public_key,
        ..Default::default()
    };
    if let (Some(sealed), Some(account_id), Some(device_id)) = (sealed, account_id, device_id) {
        let keys = account_keys(&state.db, account_id).await?;
        view.session = Some(PairedSession {
            account_id: account_id.to_string(),
            device_id: device_id.to_string(),
            wrapped_ak: keys.wrapped_ak.clone(),
        });
        view.keys = Some(keys);
        view.sealed = Some(sealed);
        // Hand the result out exactly once.
        sqlx::query("DELETE FROM pairing_channels WHERE id = $1")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(Json(view))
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
    let joined: Option<(Vec<u8>, Option<Vec<u8>>)> = sqlx::query_as(
        "UPDATE pairing_channels SET account_id = $2, joined_by = $3, existing_public_key = $4
         WHERE id = $1 AND expires_at > now() AND account_id IS NULL
         RETURNING new_public_key, new_device_meta",
    )
    .bind(&id)
    .bind(auth.account_id)
    .bind(auth.device_id)
    .bind(&req.public_key)
    .fetch_optional(&state.db)
    .await?;
    let Some((new_public_key, new_device_meta)) = joined else {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pairing_channels WHERE id = $1 AND expires_at > now())",
        )
        .bind(&id)
        .fetch_one(&state.db)
        .await?;
        return Err(if exists {
            ApiError::Conflict(
                "already_joined",
                "another device already joined this pairing".into(),
            )
        } else {
            ApiError::NotFound
        });
    };
    Ok(Json(PairingJoined {
        new_public_key,
        new_device_meta,
    }))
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
    let mut tx = state.db.begin().await?;
    // Same lock order as revocation and recovery (account first). Once held, a
    // device they removed no longer exists, so it can't approve a new one.
    super::accounts::lock_account(&mut tx, auth.account_id).await?;
    let approver: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM devices WHERE id = $1 AND account_id = $2")
            .bind(auth.device_id)
            .bind(auth.account_id)
            .fetch_optional(&mut *tx)
            .await?;
    approver.ok_or(ApiError::Unauthorized)?;
    let row: Option<(Vec<u8>,)> = sqlx::query_as(
        "SELECT token_hash FROM pairing_channels
         WHERE id = $1 AND joined_by = $2 AND sealed IS NULL AND expires_at > now() FOR UPDATE",
    )
    .bind(&id)
    .bind(auth.device_id)
    .fetch_optional(&mut *tx)
    .await?;
    let (token_hash,) = row.ok_or(ApiError::NotFound)?;
    // The device is registered under the hash the new device sent; the server never holds its token.
    let device_id = insert_device(
        &mut tx,
        state.settings.limits.max_devices_per_account,
        auth.account_id,
        &token_hash,
    )
    .await?;
    sqlx::query("UPDATE pairing_channels SET sealed = $2, device_id = $3 WHERE id = $1")
        .bind(&id)
        .bind(&req.sealed)
        .bind(device_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
