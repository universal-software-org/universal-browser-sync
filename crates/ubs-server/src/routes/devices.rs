use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use ubs_proto::{Device, PushMessage, SetDeviceMeta};
use uuid::Uuid;

use crate::AppState;
use crate::auth::DeviceAuth;
use crate::error::{ApiError, ApiResult, ErrorBody};
use crate::push::{self, Event};

/// An envelope is `version (1) + nonce (24) + ciphertext + tag (16)`; the plaintext is
/// padded to at least 256 bytes. The server cannot read it, so it only checks the shape.
const META_MIN_LEN: usize = 1 + 24 + 16;
const META_MAX_LEN: usize = 1024;

/// Lists the account's devices; `current` marks the caller.
#[utoipa::path(get, path = "/devices", operation_id = "list_devices", tag = "devices", security(("device_token" = [])),
    responses((status = 200, body = Vec<Device>)))]
pub async fn list(State(state): State<AppState>, auth: DeviceAuth) -> ApiResult<Json<Vec<Device>>> {
    let rows: Vec<(Uuid, Vec<u8>, i64)> = sqlx::query_as(
        "SELECT id, meta, (extract(epoch FROM last_seen) * 1000)::bigint
         FROM devices WHERE account_id = $1 ORDER BY id",
    )
    .bind(auth.account_id)
    .fetch_all(&state.db)
    .await?;
    let devices = rows
        .into_iter()
        .map(|(id, meta, last_seen)| Device {
            id: id.to_string(),
            meta: (!meta.is_empty()).then_some(meta),
            last_seen,
            current: id == auth.device_id,
        })
        .collect();
    Ok(Json(devices))
}

/// Sets a device's name and browser, sealed under the account key. Any device of
/// the account may set any device's, which is how renaming works.
#[utoipa::path(patch, path = "/devices/{id}", operation_id = "set_device_meta", tag = "devices", security(("device_token" = [])),
    params(("id" = String, Path)), request_body = SetDeviceMeta,
    responses((status = 204), (status = 400, body = ErrorBody), (status = 404, body = ErrorBody)))]
pub async fn set_meta(
    State(state): State<AppState>,
    auth: DeviceAuth,
    Path(id): Path<Uuid>,
    Json(req): Json<SetDeviceMeta>,
) -> ApiResult<StatusCode> {
    if !(META_MIN_LEN..=META_MAX_LEN).contains(&req.meta.len()) || !matches!(req.meta[0], 1 | 2) {
        return Err(ApiError::bad_request(
            "meta must be an encrypted envelope of at most 1024 bytes",
        ));
    }
    let result = sqlx::query("UPDATE devices SET meta = $1 WHERE id = $2 AND account_id = $3")
        .bind(&req.meta)
        .bind(id)
        .bind(auth.account_id)
        .execute(&state.db)
        .await?;
    if result.rows_affected() == 0 {
        Err(ApiError::NotFound)
    } else {
        Ok(StatusCode::NO_CONTENT)
    }
}

/// Revokes a device: its token stops working immediately. Revoking the
/// calling device signs it out.
#[utoipa::path(delete, path = "/devices/{id}", operation_id = "revoke_device", tag = "devices", security(("device_token" = [])),
    params(("id" = String, Path)), responses((status = 204), (status = 404, body = ErrorBody)))]
pub async fn revoke(
    State(state): State<AppState>,
    auth: DeviceAuth,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let mut tx = state.db.begin().await?;
    super::accounts::lock_account(&mut tx, auth.account_id).await?;
    let result = sqlx::query("DELETE FROM devices WHERE id = $1 AND account_id = $2")
        .bind(id)
        .bind(auth.account_id)
        .execute(&mut *tx)
        .await?;
    if result.rows_affected() == 0 {
        return Err(ApiError::NotFound);
    }
    // Anything it queued for other devices goes with it.
    sqlx::query("DELETE FROM commands WHERE account_id = $1 AND sender_device = $2")
        .bind(auth.account_id)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    // Disconnects the revoked device's push channel right away.
    let event = Event {
        account: auth.account_id,
        target: Some(id),
        exclude: None,
        message: PushMessage::DeviceRevoked,
    };
    push::notify(&mut tx, &event).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
