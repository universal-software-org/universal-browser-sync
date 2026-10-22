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
use ubs_proto::{Browser, NewDevice, PairingComplete, PairingCreate, PairingCreated, PairingJoin, PairingJoined, PairingView};
use uuid::Uuid;

use super::accounts::{account_keys, browser_str, create_device, validate_device};
use crate::AppState;
use crate::auth::DeviceAuth;
use crate::error::{ApiError, ApiResult, ErrorBody};

const TTL_SECS: i64 = 5 * 60;
const PUBLIC_KEY_LEN: usize = 32;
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
    validate_device(&req.device)?;
    let id = new_channel_id();
    let mut raw = [0u8; 32];
    OsRng.fill_bytes(&mut raw);
    let secret = URL_SAFE_NO_PAD.encode(raw);
    let expires: i64 = sqlx::query_scalar(
        "INSERT INTO pairing_channels (id, secret_hash, new_public_key, new_device_name, new_device_browser, expires_at)
         VALUES ($1, $2, $3, $4, $5, now() + make_interval(secs => $6))
         RETURNING (extract(epoch FROM expires_at) * 1000)::bigint",
    )
    .bind(&id)
    .bind(secret_hash(&secret))
    .bind(&req.public_key)
    .bind(req.device.name.trim())
    .bind(browser_str(&req.device))
    .bind(TTL_SECS as f64)
    .fetch_one(&state.db)
    .await?;
    Ok((StatusCode::CREATED, Json(PairingCreated { channel_id: id, secret, expires })))
}

type ChannelRow = (Option<Vec<u8>>, Option<Vec<u8>>, Option<Uuid>, Option<Uuid>, Option<String>);

/// New device: polls the channel. Once the pairing is complete, returns the
/// sealed account key and the new device's session, then deletes the channel.
#[utoipa::path(get, path = "/pairing/{id}", tag = "pairing",
    params(("id" = String, Path), ("X-Pairing-Secret" = String, Header)),
    responses((status = 200, body = PairingView), (status = 404, body = ErrorBody, description = "Unknown or expired")))]
pub async fn poll(State(state): State<AppState>, Path(id): Path<String>, headers: HeaderMap) -> ApiResult<Json<PairingView>> {
    let secret = headers.get(SECRET_HEADER).and_then(|v| v.to_str().ok()).ok_or(ApiError::NotFound)?;
    let mut tx = state.db.begin().await?;
    let row: Option<ChannelRow> = sqlx::query_as(
        "SELECT existing_public_key, sealed, account_id, device_id, device_token FROM pairing_channels
         WHERE id = $1 AND secret_hash = $2 AND expires_at > now() FOR UPDATE",
    )
    .bind(&id)
    .bind(secret_hash(secret))
    .fetch_optional(&mut *tx)
    .await?;
    let (existing_public_key, sealed, account_id, device_id, device_token) = row.ok_or(ApiError::NotFound)?;

    let mut view = PairingView { existing_public_key, ..Default::default() };
    if let (Some(sealed), Some(account_id), Some(device_id), Some(token)) = (sealed, account_id, device_id, device_token) {
        let keys = account_keys(&state.db, account_id).await?;
        view.session = Some(ubs_proto::SessionResponse {
            account_id: account_id.to_string(),
            device_id: device_id.to_string(),
            device_token: token,
            wrapped_ak: keys.wrapped_ak.clone(),
        });
        view.keys = Some(keys);
        view.sealed = Some(sealed);
        // Hand the token out exactly once.
        sqlx::query("DELETE FROM pairing_channels WHERE id = $1").bind(&id).execute(&mut *tx).await?;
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
    let joined: Option<(Vec<u8>, String, String)> = sqlx::query_as(
        "UPDATE pairing_channels SET account_id = $2, joined_by = $3, existing_public_key = $4
         WHERE id = $1 AND expires_at > now() AND account_id IS NULL
         RETURNING new_public_key, new_device_name, new_device_browser",
    )
    .bind(&id)
    .bind(auth.account_id)
    .bind(auth.device_id)
    .bind(&req.public_key)
    .fetch_optional(&state.db)
    .await?;
    let Some((new_public_key, name, browser)) = joined else {
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pairing_channels WHERE id = $1 AND expires_at > now())")
                .bind(&id)
                .fetch_one(&state.db)
                .await?;
        return Err(if exists {
            ApiError::Conflict("already_joined", "another device already joined this pairing".into())
        } else {
            ApiError::NotFound
        });
    };
    let browser = serde_json::from_value(browser.into()).unwrap_or(Browser::Other);
    Ok(Json(PairingJoined { new_public_key, new_device: NewDevice { name, browser } }))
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
        return Err(ApiError::bad_request("sealed must be an encrypted 32-byte key"));
    }
    let mut tx = state.db.begin().await?;
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT new_device_name, new_device_browser FROM pairing_channels
         WHERE id = $1 AND joined_by = $2 AND sealed IS NULL AND expires_at > now() FOR UPDATE",
    )
    .bind(&id)
    .bind(auth.device_id)
    .fetch_optional(&mut *tx)
    .await?;
    let (name, browser) = row.ok_or(ApiError::NotFound)?;
    let device = NewDevice { name, browser: serde_json::from_value(browser.into()).unwrap_or(Browser::Other) };
    let wrapped_ak: Vec<u8> = sqlx::query_scalar("SELECT wrapped_ak FROM accounts WHERE id = $1")
        .bind(auth.account_id)
        .fetch_one(&mut *tx)
        .await?;
    let session = create_device(&mut tx, auth.account_id, &device, wrapped_ak).await?;
    sqlx::query("UPDATE pairing_channels SET sealed = $2, device_id = $3, device_token = $4 WHERE id = $1")
        .bind(&id)
        .bind(&req.sealed)
        .bind(Uuid::parse_str(&session.device_id).map_err(anyhow::Error::from)?)
        .bind(&session.device_token)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
