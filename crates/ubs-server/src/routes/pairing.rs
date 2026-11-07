//! Device pairing relay. See the protocol outline in `ubs_proto`.
//!
//! A signed-in device offers a channel and shows its code; a new device joins.
//! The server relays public keys and encrypted blobs. It cannot read the
//! account key: the blob is sealed under a key derived from both devices'
//! X25519 keys *and* a secret in the pairing code, which the server never sees.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use data_encoding::BASE32_NOPAD;
use sha2::{Digest, Sha256};
use ubs_proto::{
    PairingComplete, PairingJoin, PairingJoined, PairingOffer, PairingOffered, PairingRespond,
    PairingResult, PairingReveal, PairingStatus,
};
use ubs_store_proto::StoreError;
use uuid::Uuid;

use crate::AppState;
use crate::auth::DeviceAuth;
use crate::error::{ApiError, ApiResult, ErrorBody};
use crate::routes::accounts::WRAPPED_KEY_LEN;
use crate::routes::{META_MAX_LEN, META_MIN_LEN, check_len};
use crate::store::{DeviceStore, PairingStore};

/// Short: the code on screen is an offer of the account to whoever scans it.
const TTL_SECS: i64 = 2 * 60;
const PUBLIC_KEY_LEN: usize = 32;
const HASH_LEN: usize = 32;
/// Sealed device details: version (1) + nonce (24) + padded plaintext + tag (16), at most 1 KiB.
pub const JOIN_HEADER: &str = "x-pairing-join";
pub const TOKEN_HEADER: &str = "x-pairing-token";

/// The cell's two characters (so a router can send the new device's requests
/// to it), then 80 random bits in unpadded base32: short enough to type, long
/// enough that guessing one inside its two-minute life is hopeless.
fn new_channel_id(cell: &str) -> String {
    let mut bytes = [0u8; 10];
    getrandom::fill(&mut bytes).expect("system random number generator");
    let prefix = ubs_proto::cell::channel_prefix(cell).expect("the server's cell is valid");
    prefix + &BASE32_NOPAD.encode(&bytes)
}

/// SHA-256 of a header's value, or not found if it is missing: the caller
/// can't tell a missing header from a wrong one.
fn header_hash(headers: &HeaderMap, name: &str) -> ApiResult<Vec<u8>> {
    let value = headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .ok_or(ApiError::Store(StoreError::NotFound))?;
    Ok(Sha256::digest(value.as_bytes()).to_vec())
}

fn check_public_key(key: &[u8]) -> ApiResult<()> {
    check_len("public_key", key, PUBLIC_KEY_LEN)
}

fn check_meta(meta: &[u8]) -> ApiResult<()> {
    if !(META_MIN_LEN..=META_MAX_LEN).contains(&meta.len()) || meta[0] != 2 {
        return Err(ApiError::bad_request(
            "meta must be an encrypted envelope of at most 1024 bytes",
        ));
    }
    Ok(())
}

/// Signed-in device: opens a pairing channel for a new device to join.
#[utoipa::path(post, path = "/pairing", tag = "pairing", security(("device_token" = [])),
    request_body = PairingOffer, responses((status = 201, body = PairingOffered)))]
pub async fn offer(
    State(state): State<AppState>,
    auth: DeviceAuth,
    Json(req): Json<PairingOffer>,
) -> ApiResult<(StatusCode, Json<PairingOffered>)> {
    check_meta(&req.meta)?;
    check_len("join_hash", &req.join_hash, HASH_LEN)?;
    let id = new_channel_id(&state.settings.cell);
    let expires = state
        .store
        .offer_pairing(
            &id,
            auth.account_id,
            auth.device_id,
            &req.join_hash,
            &req.meta,
            TTL_SECS,
        )
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(PairingOffered {
            channel_id: id,
            expires,
        }),
    ))
}

/// New device: joins a channel with the join token from the pairing code.
#[utoipa::path(post, path = "/pairing/{id}/join", tag = "pairing",
    params(("id" = String, Path), ("X-Pairing-Join" = String, Header)), request_body = PairingJoin,
    responses(
        (status = 200, body = PairingJoined),
        (status = 400, body = ErrorBody),
        (status = 404, body = ErrorBody, description = "Unknown or expired, or the wrong join token"),
        (status = 409, body = ErrorBody, description = "Already joined by a device, or the token is in use"),
    ))]
pub async fn join(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(req): Json<PairingJoin>,
) -> ApiResult<Json<PairingJoined>> {
    let join_hash = header_hash(&headers, JOIN_HEADER)?;
    check_meta(&req.meta)?;
    check_len("public_key_hash", &req.public_key_hash, HASH_LEN)?;
    check_len("token_hash", &req.token_hash, HASH_LEN)?;
    if state.store.token_in_use(&req.token_hash).await? {
        return Err(ApiError::Conflict(
            "token_in_use",
            "this device token is already in use".into(),
        ));
    }
    state
        .store
        .join_pairing(
            &id,
            &join_hash,
            &req.public_key_hash,
            &req.token_hash,
            &req.meta,
        )
        .await
        .map(Json)
}

/// Signed-in device: sends its public key once it has seen a joiner's commitment.
#[utoipa::path(post, path = "/pairing/{id}/respond", tag = "pairing", security(("device_token" = [])),
    params(("id" = String, Path)), request_body = PairingRespond,
    responses((status = 204), (status = 404, body = ErrorBody, description = "Unknown, expired, not this device's, nobody has joined, or already answered")))]
pub async fn respond(
    State(state): State<AppState>,
    auth: DeviceAuth,
    Path(id): Path<String>,
    Json(req): Json<PairingRespond>,
) -> ApiResult<StatusCode> {
    check_public_key(&req.public_key)?;
    if state
        .store
        .respond_pairing(&id, auth.device_id, &req.public_key)
        .await?
    {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::Store(StoreError::NotFound))
    }
}

/// New device: reveals the public key it committed to, after it has the offering device's.
#[utoipa::path(post, path = "/pairing/{id}/reveal", tag = "pairing",
    params(("id" = String, Path), ("X-Pairing-Token" = String, Header)), request_body = PairingReveal,
    responses((status = 204), (status = 404, body = ErrorBody, description = "Unknown or expired, the wrong token, already revealed, or not the key committed to")))]
pub async fn reveal(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(req): Json<PairingReveal>,
) -> ApiResult<StatusCode> {
    check_public_key(&req.public_key)?;
    let token_hash = headers
        .get(TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(crate::auth::token_hash)
        .ok_or(ApiError::Store(StoreError::NotFound))?;
    if state
        .store
        .reveal_pairing(&id, &token_hash, &req.public_key)
        .await?
    {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::Store(StoreError::NotFound))
    }
}

/// Signed-in device: polls its channel to see whether a device has joined.
#[utoipa::path(get, path = "/pairing/{id}", tag = "pairing", security(("device_token" = [])),
    params(("id" = String, Path)),
    responses((status = 200, body = PairingStatus), (status = 404, body = ErrorBody, description = "Unknown, expired or cancelled")))]
pub async fn status(
    State(state): State<AppState>,
    auth: DeviceAuth,
    Path(id): Path<String>,
) -> ApiResult<Json<PairingStatus>> {
    state
        .store
        .pairing_status(&id, auth.device_id)
        .await?
        .map(Json)
        .ok_or(ApiError::Store(StoreError::NotFound))
}

/// Signed-in device: delivers the sealed account key; the server registers the new device.
#[utoipa::path(post, path = "/pairing/{id}/complete", tag = "pairing", security(("device_token" = [])),
    params(("id" = String, Path)), request_body = PairingComplete,
    responses((status = 204), (status = 404, body = ErrorBody, description = "Unknown, expired, not joined yet, or not this device's")))]
pub async fn complete(
    State(state): State<AppState>,
    auth: DeviceAuth,
    Path(id): Path<String>,
    Json(req): Json<PairingComplete>,
) -> ApiResult<StatusCode> {
    if !WRAPPED_KEY_LEN.contains(&req.sealed.len()) {
        return Err(ApiError::bad_request(
            "sealed must be an encrypted 32-byte key",
        ));
    }
    let replaces = match req.replaces.as_deref() {
        None => None,
        Some(device) => Some(
            Uuid::parse_str(device)
                .ok()
                .filter(|device| *device != auth.device_id)
                .ok_or_else(|| ApiError::bad_request("replaces must be another device"))?,
        ),
    };
    let committed = state
        .store
        .complete_pairing(&id, auth.account_id, auth.device_id, &req.sealed, replaces)
        .await?;
    state.publish(committed).await;
    Ok(StatusCode::NO_CONTENT)
}

/// Signed-in device: withdraws its offer, for instance after the short code was mistyped.
#[utoipa::path(delete, path = "/pairing/{id}", tag = "pairing", security(("device_token" = [])),
    params(("id" = String, Path)),
    responses((status = 204), (status = 404, body = ErrorBody, description = "Unknown, expired, already approved, or not this device's")))]
pub async fn cancel(
    State(state): State<AppState>,
    auth: DeviceAuth,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    if state.store.cancel_pairing(&id, auth.device_id).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::Store(StoreError::NotFound))
    }
}

/// New device: polls for approval with the device token it made. Once
/// approved, returns the sealed account key and its session, then deletes the channel.
#[utoipa::path(get, path = "/pairing/{id}/result", tag = "pairing",
    params(("id" = String, Path), ("X-Pairing-Token" = String, Header)),
    responses((status = 200, body = PairingResult), (status = 404, body = ErrorBody, description = "Unknown, expired or cancelled, or the wrong token")))]
pub async fn result(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Json<PairingResult>> {
    let token_hash = headers
        .get(TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(crate::auth::token_hash)
        .ok_or(ApiError::Store(StoreError::NotFound))?;
    state
        .store
        .pairing_result(&id, &token_hash)
        .await?
        .map(Json)
        .ok_or(ApiError::Store(StoreError::NotFound))
}
