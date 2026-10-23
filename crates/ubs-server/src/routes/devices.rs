use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use ubs_proto::{Device, SetDeviceMeta};
use uuid::Uuid;

use crate::AppState;
use crate::auth::DeviceAuth;
use crate::error::{ApiError, ApiResult, ErrorBody};
use crate::store::DeviceStore;

/// An envelope is `version (1) + nonce (24) + ciphertext + tag (16)`; the plaintext is
/// padded to at least 256 bytes. The server cannot read it, so it only checks the shape.
const META_MIN_LEN: usize = 1 + 24 + 16;
const META_MAX_LEN: usize = 1024;

/// Lists the account's devices; `current` marks the caller.
#[utoipa::path(get, path = "/devices", operation_id = "list_devices", tag = "devices", security(("device_token" = [])),
    responses((status = 200, body = Vec<Device>)))]
pub async fn list(State(state): State<AppState>, auth: DeviceAuth) -> ApiResult<Json<Vec<Device>>> {
    state
        .store
        .list_devices(auth.account_id, auth.device_id)
        .await
        .map(Json)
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
    let updated = state
        .store
        .set_device_meta(auth.account_id, id, &req.meta)
        .await?;
    if !updated {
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
    let committed = state.store.revoke_device(auth.account_id, id).await?;
    state.publish(committed).await;
    Ok(StatusCode::NO_CONTENT)
}
