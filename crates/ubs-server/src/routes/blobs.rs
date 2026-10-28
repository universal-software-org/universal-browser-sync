//! Files sent to a device. The sender reserves a blob, uploads its sealed
//! chunks, then sends the target a command naming it; the target downloads the
//! chunks and deletes the blob. Only the target can read it.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use ubs_proto::{BlobCreate, BlobCreated};
use uuid::Uuid;

use crate::AppState;
use crate::auth::DeviceAuth;
use crate::error::{ApiError, ApiResult, ErrorBody};
use crate::metrics::Metrics;
use crate::store::{BlobStore, NewBlob};

const OCTET_STREAM: &str = "application/octet-stream";

/// Reserves storage for a file to one of the account's devices. It counts
/// against the quota until the target deletes it or it expires.
#[utoipa::path(post, path = "/devices/{id}/blobs", operation_id = "create_blob", tag = "files", security(("device_token" = [])),
    params(("id" = String, Path, description = "Target device")),
    request_body = BlobCreate,
    responses(
        (status = 201, body = BlobCreated),
        (status = 404, body = ErrorBody, description = "No such device on this account"),
        (status = 413, body = ErrorBody, description = "`file_too_large`: over the account's `max_file_bytes`; `quota_exceeded`: no room left"),
        (status = 507, body = ErrorBody, description = "`server_full`: the server's disk is out of space; reads and deletes still work"),
    ))]
pub async fn create(
    State(state): State<AppState>,
    auth: DeviceAuth,
    Path(target): Path<Uuid>,
    Json(req): Json<BlobCreate>,
) -> ApiResult<(StatusCode, Json<BlobCreated>)> {
    let limits = &state.settings.limits;
    let blob = NewBlob {
        account_id: auth.account_id,
        sender: auth.device_id,
        target,
        size: req.size,
    };
    let id = state
        .store
        .create_blob(&blob, &limits.account_defaults, limits.blobs)
        .await?;
    Metrics::inc(&state.metrics.files_created, 1);
    Ok((
        StatusCode::CREATED,
        Json(BlobCreated {
            id: id.to_string(),
            chunks: ubs_proto::file_chunk_count(req.size),
        }),
    ))
}

/// Uploads one sealed chunk of the caller's own unfinished blob. Its length
/// must be exactly what the file's size implies; a retried chunk replaces the
/// first copy.
#[utoipa::path(put, path = "/blobs/{id}/chunks/{n}", operation_id = "put_blob_chunk", tag = "files", security(("device_token" = [])),
    params(("id" = String, Path), ("n" = u32, Path, description = "Chunk index, from 0")),
    request_body(content = Vec<u8>, content_type = "application/octet-stream"),
    responses(
        (status = 204, description = "Stored; more chunks to come"),
        (status = 201, description = "Stored; that was the last chunk missing"),
        (status = 400, body = ErrorBody, description = "No such chunk, or the wrong length"),
        (status = 404, body = ErrorBody, description = "No such unfinished blob from this device"),
        (status = 409, body = ErrorBody, description = "`blob_complete`: every chunk has arrived"),
        (status = 429, body = ErrorBody, description = "`rate_limited`: the account is uploading too fast; a chunk waits up to 10 s for its turn first"),
        (status = 507, body = ErrorBody, description = "`server_full`: the disk filled up before the file did"),
    ))]
pub async fn put_chunk(
    State(state): State<AppState>,
    auth: DeviceAuth,
    Path((id, n)): Path<(Uuid, u32)>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<StatusCode> {
    let octets = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with(OCTET_STREAM));
    if !octets {
        return Err(ApiError::ExpectedOctetStream);
    }
    state.limits.pace_file_chunk(auth.account_id).await?;
    let complete = state
        .store
        .put_blob_chunk(
            auth.account_id,
            auth.device_id,
            id,
            n,
            &body,
            state.settings.limits.blobs,
        )
        .await?;
    Metrics::inc(&state.metrics.file_bytes_uploaded, body.len() as u64);
    Ok(if complete {
        StatusCode::CREATED
    } else {
        StatusCode::NO_CONTENT
    })
}

/// Downloads one sealed chunk of a complete blob sent to the caller.
#[utoipa::path(get, path = "/blobs/{id}/chunks/{n}", operation_id = "get_blob_chunk", tag = "files", security(("device_token" = [])),
    params(("id" = String, Path), ("n" = u32, Path, description = "Chunk index, from 0")),
    responses(
        (status = 200, body = Vec<u8>, content_type = "application/octet-stream"),
        (status = 404, body = ErrorBody, description = "No such chunk of a complete blob sent to this device"),
    ))]
pub async fn get_chunk(
    State(state): State<AppState>,
    auth: DeviceAuth,
    Path((id, n)): Path<(Uuid, u32)>,
) -> ApiResult<impl IntoResponse> {
    let data = state
        .store
        .get_blob_chunk(auth.device_id, id, n)
        .await?
        .ok_or(ApiError::NotFound)?;
    let data = data.into_vec();
    Metrics::inc(&state.metrics.file_bytes_downloaded, data.len() as u64);
    Ok(([(header::CONTENT_TYPE, OCTET_STREAM)], data))
}

/// Deletes a blob the caller sent or was sent, giving its storage back.
#[utoipa::path(delete, path = "/blobs/{id}", operation_id = "delete_blob", tag = "files", security(("device_token" = [])),
    params(("id" = String, Path)),
    responses((status = 204), (status = 404, body = ErrorBody)))]
pub async fn delete(
    State(state): State<AppState>,
    auth: DeviceAuth,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    if state
        .store
        .delete_blob(auth.account_id, auth.device_id, id)
        .await?
    {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NotFound)
    }
}
