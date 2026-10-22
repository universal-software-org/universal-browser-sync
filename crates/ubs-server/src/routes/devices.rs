use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde::Deserialize;
use ubs_proto::{Browser, Device, PushMessage};
use uuid::Uuid;

use crate::AppState;
use crate::auth::DeviceAuth;
use crate::error::{ApiError, ApiResult, ErrorBody};
use crate::push::{self, Event};

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct RenameDevice {
    pub name: String,
}

/// Lists the account's devices; `current` marks the caller.
#[utoipa::path(get, path = "/devices", operation_id = "list_devices", tag = "devices", security(("device_token" = [])),
    responses((status = 200, body = Vec<Device>)))]
pub async fn list(State(state): State<AppState>, auth: DeviceAuth) -> ApiResult<Json<Vec<Device>>> {
    let rows: Vec<(Uuid, String, String, i64)> = sqlx::query_as(
        "SELECT id, name, browser, (extract(epoch FROM last_seen) * 1000)::bigint
         FROM devices WHERE account_id = $1 ORDER BY created_at",
    )
    .bind(auth.account_id)
    .fetch_all(&state.db)
    .await?;
    let devices = rows
        .into_iter()
        .map(|(id, name, browser, last_seen)| Device {
            id: id.to_string(),
            name,
            browser: serde_json::from_value(browser.into()).unwrap_or(Browser::Other),
            last_seen,
            current: id == auth.device_id,
        })
        .collect();
    Ok(Json(devices))
}

#[utoipa::path(patch, path = "/devices/{id}", operation_id = "rename_device", tag = "devices", security(("device_token" = [])),
    params(("id" = String, Path)), request_body = RenameDevice,
    responses((status = 204), (status = 404, body = ErrorBody)))]
pub async fn rename(
    State(state): State<AppState>,
    auth: DeviceAuth,
    Path(id): Path<Uuid>,
    Json(req): Json<RenameDevice>,
) -> ApiResult<StatusCode> {
    let name = req.name.trim();
    if !(1..=64).contains(&name.chars().count()) {
        return Err(ApiError::bad_request("device name must be 1-64 characters"));
    }
    let result = sqlx::query("UPDATE devices SET name = $1 WHERE id = $2 AND account_id = $3")
        .bind(name)
        .bind(id)
        .bind(auth.account_id)
        .execute(&state.db)
        .await?;
    if result.rows_affected() == 0 { Err(ApiError::NotFound) } else { Ok(StatusCode::NO_CONTENT) }
}

/// Revokes a device: its token stops working immediately. Revoking the
/// calling device signs it out.
#[utoipa::path(delete, path = "/devices/{id}", operation_id = "revoke_device", tag = "devices", security(("device_token" = [])),
    params(("id" = String, Path)), responses((status = 204), (status = 404, body = ErrorBody)))]
pub async fn revoke(State(state): State<AppState>, auth: DeviceAuth, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    let mut tx = state.db.begin().await?;
    let result = sqlx::query("DELETE FROM devices WHERE id = $1 AND account_id = $2")
        .bind(id)
        .bind(auth.account_id)
        .execute(&mut *tx)
        .await?;
    if result.rows_affected() == 0 {
        return Err(ApiError::NotFound);
    }
    // Disconnects the revoked device's push channel right away.
    let event = Event { account: auth.account_id, target: Some(id), exclude: None, message: PushMessage::DeviceRevoked };
    push::notify(&mut tx, &event).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
