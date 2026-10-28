use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use ubs_proto::{Command, CommandCreated, CommandUpload};
use uuid::Uuid;

use crate::AppState;
use crate::auth::DeviceAuth;
use crate::cbor::Cbor;
use crate::error::{ApiError, ApiResult, ErrorBody};
use crate::store::CommandStore;

/// Sends an encrypted command (e.g. "open this tab") to one of the account's devices.
#[utoipa::path(post, path = "/devices/{id}/commands", operation_id = "send_command", tag = "commands", security(("device_token" = [])),
    params(("id" = String, Path, description = "Target device")),
    request_body(content = CommandUpload, content_type = "application/cbor"),
    responses(
        (status = 201, body = CommandCreated),
        (status = 404, body = ErrorBody, description = "No such device on this account"),
        (status = 409, body = ErrorBody, description = "Target has too many pending commands"),
        (status = 507, body = ErrorBody, description = "`server_full`: the server's disk is out of space; reads and deletes still work"),
    ))]
pub async fn send(
    State(state): State<AppState>,
    auth: DeviceAuth,
    Path(target): Path<Uuid>,
    Cbor(upload): Cbor<CommandUpload>,
) -> ApiResult<(StatusCode, Json<CommandCreated>)> {
    let limits = &state.settings.limits;
    if upload.payload.is_empty() {
        return Err(ApiError::bad_request("command payload is empty"));
    }
    if upload.payload.len() > limits.max_command_bytes {
        return Err(ApiError::PayloadTooLarge(format!(
            "commands are limited to {} bytes",
            limits.max_command_bytes
        )));
    }

    let committed = state
        .store
        .send_command(
            auth.account_id,
            auth.device_id,
            target,
            &upload.payload,
            limits.commands(),
        )
        .await?;
    let id = state.publish(committed).await;
    crate::metrics::Metrics::inc(&state.metrics.commands_sent, 1);
    Ok((
        StatusCode::CREATED,
        Json(CommandCreated { id: id.to_string() }),
    ))
}

/// Lists commands waiting for the calling device, oldest first.
#[utoipa::path(get, path = "/commands", operation_id = "list_commands", tag = "commands", security(("device_token" = [])),
    responses((status = 200, body = Vec<Command>, content_type = "application/cbor")))]
pub async fn list(
    State(state): State<AppState>,
    auth: DeviceAuth,
) -> ApiResult<Cbor<Vec<Command>>> {
    state
        .store
        .list_commands(auth.device_id, state.settings.limits.max_pending_commands)
        .await
        .map(Cbor)
}

/// Acknowledges (deletes) a command once the device has handled it.
#[utoipa::path(delete, path = "/commands/{id}", operation_id = "ack_command", tag = "commands", security(("device_token" = [])),
    params(("id" = String, Path)), responses((status = 204), (status = 404, body = ErrorBody)))]
pub async fn ack(
    State(state): State<AppState>,
    auth: DeviceAuth,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let acked = state
        .store
        .ack_command(auth.account_id, auth.device_id, id)
        .await?;
    if !acked {
        Err(ApiError::NotFound)
    } else {
        Ok(StatusCode::NO_CONTENT)
    }
}
