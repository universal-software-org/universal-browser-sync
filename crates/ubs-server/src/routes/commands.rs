use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use ubs_proto::{Command, CommandCreated, CommandUpload, PushMessage};
use uuid::Uuid;

use crate::AppState;
use crate::auth::DeviceAuth;
use crate::cbor::Cbor;
use crate::error::{ApiError, ApiResult, ErrorBody};
use crate::push::{self, Event};

/// Sends an encrypted command (e.g. "open this tab") to one of the account's devices.
#[utoipa::path(post, path = "/devices/{id}/commands", operation_id = "send_command", tag = "commands", security(("device_token" = [])),
    params(("id" = String, Path, description = "Target device")),
    request_body(content = CommandUpload, content_type = "application/cbor"),
    responses(
        (status = 201, body = CommandCreated),
        (status = 404, body = ErrorBody, description = "No such device on this account"),
        (status = 409, body = ErrorBody, description = "Target has too many pending commands"),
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

    let mut tx = state.db.begin().await?;
    // Lock the target so the pending-count check below is race-free.
    let found: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM devices WHERE id = $1 AND account_id = $2 FOR UPDATE")
            .bind(target)
            .bind(auth.account_id)
            .fetch_optional(&mut *tx)
            .await?;
    if found.is_none() {
        return Err(ApiError::NotFound);
    }
    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM commands WHERE target_device = $1 AND expires_at > now()",
    )
    .bind(target)
    .fetch_one(&mut *tx)
    .await?;
    if pending >= limits.max_pending_commands {
        return Err(ApiError::Conflict(
            "too_many_commands",
            "the target device has too many pending commands".into(),
        ));
    }

    // The target lock doesn't order senders aiming at different devices, so this
    // total can be overshot by a few commands; it only needs to stay bounded.
    let pending_bytes: i64 = sqlx::query_scalar(
        "SELECT COALESCE(sum(octet_length(payload)), 0)::bigint FROM commands WHERE account_id = $1 AND expires_at > now()",
    )
    .bind(auth.account_id)
    .fetch_one(&mut *tx)
    .await?;
    if pending_bytes + upload.payload.len() as i64 > limits.max_pending_command_bytes {
        return Err(ApiError::Conflict(
            "too_many_commands",
            "the account has too many pending commands".into(),
        ));
    }

    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO commands (id, account_id, target_device, sender_device, payload, expires_at)
         VALUES ($1, $2, $3, $4, $5, now() + make_interval(secs => $6))",
    )
    .bind(id)
    .bind(auth.account_id)
    .bind(target)
    .bind(auth.device_id)
    .bind(&upload.payload)
    .bind(limits.command_ttl_secs as f64)
    .execute(&mut *tx)
    .await?;
    push::notify(
        &mut tx,
        &Event {
            account: auth.account_id,
            target: Some(target),
            exclude: None,
            message: PushMessage::Command,
        },
    )
    .await?;
    tx.commit().await?;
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
    let rows: Vec<(Uuid, Uuid, i64, Vec<u8>)> = sqlx::query_as(
        "SELECT id, sender_device, (extract(epoch FROM created_at) * 1000)::bigint, payload
         FROM commands WHERE target_device = $1 AND expires_at > now()
         ORDER BY created_at, id LIMIT $2",
    )
    .bind(auth.device_id)
    .bind(state.settings.limits.max_pending_commands)
    .fetch_all(&state.db)
    .await?;
    Ok(Cbor(
        rows.into_iter()
            .map(|(id, sender, created, payload)| Command {
                id: id.to_string(),
                sender_device: sender.to_string(),
                created,
                payload,
            })
            .collect(),
    ))
}

/// Acknowledges (deletes) a command once the device has handled it.
#[utoipa::path(delete, path = "/commands/{id}", operation_id = "ack_command", tag = "commands", security(("device_token" = [])),
    params(("id" = String, Path)), responses((status = 204), (status = 404, body = ErrorBody)))]
pub async fn ack(
    State(state): State<AppState>,
    auth: DeviceAuth,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let result = sqlx::query("DELETE FROM commands WHERE id = $1 AND target_device = $2")
        .bind(id)
        .bind(auth.device_id)
        .execute(&state.db)
        .await?;
    if result.rows_affected() == 0 {
        Err(ApiError::NotFound)
    } else {
        Ok(StatusCode::NO_CONTENT)
    }
}
