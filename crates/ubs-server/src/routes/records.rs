use std::collections::HashSet;

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ubs_proto::{
    CollectionInfo, CollectionUpload, PageCursor, RecordPage, RecordQuery, RecordUpload,
    UploadResult,
};

use crate::AppState;
use crate::auth::DeviceAuth;
use crate::cbor::{self, Cbor};
use crate::error::{ApiError, ApiResult, ErrorBody};
use crate::limits::PageReadPermit;
use crate::routes::validate_collection;
use crate::store::RecordStore;

/// Owns the encoded page buffer and its [`PageReadPermit`] together inside `Bytes::from_owner`,
/// so the permit stays held until hyper flushes and drops the chunk (or the connection closes).
struct PermitBytes {
    buf: Vec<u8>,
    _permit: PageReadPermit,
}

impl AsRef<[u8]> for PermitBytes {
    fn as_ref(&self) -> &[u8] {
        &self.buf
    }
}

pub const IF_UNMODIFIED_SINCE: &str = "x-if-unmodified-since";
/// Most collections one `POST /collections` request may name.
const MAX_COLLECTIONS_PER_UPLOAD: usize = 8;

fn validate_record_id(id: &str) -> ApiResult<()> {
    let ok = (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':' | b'.'));
    if ok {
        Ok(())
    } else {
        Err(ApiError::bad_request(
            "record IDs are 1-64 chars of [A-Za-z0-9_-:.]",
        ))
    }
}

/// Lists the account's collections with their last-modified times.
#[utoipa::path(get, path = "/collections", tag = "records", security(("device_token" = [])),
    responses((status = 200, body = Vec<CollectionInfo>)))]
pub async fn list_collections(
    State(state): State<AppState>,
    auth: DeviceAuth,
) -> ApiResult<Json<Vec<CollectionInfo>>> {
    state
        .store
        .list_collections(auth.account_id)
        .await
        .map(Json)
}

/// Returns records changed after a cursor, oldest first (or newest first with
/// `order=desc`), one page at a time.
#[utoipa::path(get, path = "/collections/{name}", tag = "records", security(("device_token" = [])),
    params(("name" = String, Path), RecordQuery),
    responses((status = 200, body = RecordPage, content_type = "application/cbor")))]
pub async fn get_records(
    State(state): State<AppState>,
    auth: DeviceAuth,
    Path(name): Path<String>,
    Query(query): Query<RecordQuery>,
) -> ApiResult<Response> {
    validate_collection(&name)?;
    let limits = &state.settings.limits;
    // Reserve worst-case page memory before reading from the store so requests
    // waiting for budget never buffer page data in memory.
    let reserve_bytes = limits.max_page_bytes.saturating_add(1024 * 1024);
    let permit = state
        .limits
        .acquire_page_read(auth.account_id, reserve_bytes)
        .await?;
    let limit = query
        .limit
        .unwrap_or(limits.default_page_size)
        .clamp(1, limits.max_page_size);

    // One more than a page, to learn whether there is another.
    let read = state
        .store
        .read_records(
            auth.account_id,
            &name,
            query.since,
            query.after_id.as_deref(),
            query.order.unwrap_or_default(),
            i64::from(limit) + 1,
            limits.max_page_bytes as i64,
        )
        .await?;
    let mut records = read.records;
    let has_more = read.has_more || records.len() > limit as usize;
    records.truncate(limit as usize);
    let next = has_more
        .then(|| {
            records.last().map(|r| PageCursor {
                since: r.modified,
                after_id: r.id.clone(),
            })
        })
        .flatten();
    let page = RecordPage {
        records,
        last_modified: read.last_modified,
        tombstones_purged_until: read.tombstones_purged_until,
        epoch: read.epoch,
        restored_until: read.restored_until,
        next,
    };
    let mut buf = Vec::new();
    ciborium::into_writer(&page, &mut buf)
        .map_err(|e| ApiError::Internal(anyhow::anyhow!("CBOR encoding failed: {e}")))?;
    drop(page);
    let permit = crate::limits::RateLimits::shrink_page_read(permit, buf.len());
    let body = Body::from(Bytes::from_owner(PermitBytes {
        buf,
        _permit: permit,
    }));
    Ok((
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static(cbor::CONTENT_TYPE),
        )],
        body,
    )
        .into_response())
}

/// Upserts a batch of records and tombstones. The records get consecutive
/// new `modified` timestamps in the order sent, all strictly greater than any
/// earlier timestamp on the account.
///
/// With `X-If-Unmodified-Since`, the upload is rejected with 412 unless it is
/// the collection's current `last_modified` (0 for an empty one): another
/// device wrote since, or the server was restored to an earlier state. Either
/// way the client should pull, merge and retry.
#[utoipa::path(post, path = "/collections/{name}", tag = "records", security(("device_token" = [])),
    params(("name" = String, Path),
        ("X-If-Unmodified-Since" = Option<i64>, Header, description = "Reject unless this is the collection's current last_modified")),
    request_body(content = Vec<RecordUpload>, content_type = "application/cbor"),
    responses(
        (status = 200, body = UploadResult, content_type = "application/cbor"),
        (status = 403, body = ErrorBody, description = "`collection_denied`: the account's limits don't let this collection grow"),
        (status = 412, body = ErrorBody, description = "Collection is not at the given time"),
        (status = 507, body = ErrorBody, description = "`server_full`: the server's disk is out of space; reads and deletes still work"),
    ))]
pub async fn upload_records(
    State(state): State<AppState>,
    auth: DeviceAuth,
    Path(name): Path<String>,
    headers: HeaderMap,
    Cbor(batch): Cbor<Vec<RecordUpload>>,
) -> ApiResult<Cbor<UploadResult>> {
    validate_collection(&name)?;
    let if_unmodified_since = headers
        .get(IF_UNMODIFIED_SINCE)
        .map(|v| v.to_str().ok().and_then(|s| s.parse::<i64>().ok()))
        .map(|v| v.ok_or_else(|| ApiError::bad_request("X-If-Unmodified-Since must be an integer")))
        .transpose()?;
    let upload = CollectionUpload {
        collection: name,
        since: if_unmodified_since,
        records: batch,
    };
    let mut results = write_uploads(&state, &auth, vec![upload]).await?;
    Ok(Cbor(results.remove(0)))
}

/// Uploads to several collections at once, each as `POST /collections/{name}` would. If any is
/// refused, nothing is written, and the answer doesn't say which: upload them one by one.
#[utoipa::path(post, path = "/collections", tag = "records", security(("device_token" = [])),
    request_body(content = Vec<CollectionUpload>, content_type = "application/cbor"),
    responses(
        (status = 200, body = Vec<UploadResult>, content_type = "application/cbor", description = "In the order sent"),
        (status = 403, body = ErrorBody, description = "`collection_denied`"),
        (status = 412, body = ErrorBody, description = "A collection is not at the given time"),
        (status = 507, body = ErrorBody, description = "`server_full`"),
    ))]
pub async fn upload_collections(
    State(state): State<AppState>,
    auth: DeviceAuth,
    Cbor(uploads): Cbor<Vec<CollectionUpload>>,
) -> ApiResult<Cbor<Vec<UploadResult>>> {
    if uploads.len() > MAX_COLLECTIONS_PER_UPLOAD {
        return Err(ApiError::bad_request(format!(
            "at most {MAX_COLLECTIONS_PER_UPLOAD} collections per upload"
        )));
    }
    let names: HashSet<_> = uploads.iter().map(|u| u.collection.as_str()).collect();
    if names.is_empty() || names.len() < uploads.len() {
        return Err(ApiError::bad_request("name each collection once"));
    }
    write_uploads(&state, &auth, uploads).await.map(Cbor)
}

async fn write_uploads(
    state: &AppState,
    auth: &DeviceAuth,
    uploads: Vec<CollectionUpload>,
) -> ApiResult<Vec<UploadResult>> {
    let mut total_records = 0usize;
    for upload in &uploads {
        validate_collection(&upload.collection)?;
        validate_batch(state, &upload.records)?;
        total_records = total_records.saturating_add(upload.records.len());
    }
    let max = state.settings.limits.max_records_per_batch;
    if total_records > max {
        return Err(ApiError::PayloadTooLarge(format!(
            "at most {max} records per upload"
        )));
    }
    let records = || uploads.iter().flat_map(|u| &u.records);
    let count = records().count() as u64;
    let payload_bytes: u64 = records().map(|r| r.payload.len() as u64).sum();
    let committed = state
        .store
        .upload_records(auth.account_id, auth.device_id, uploads)
        .await?;
    let modified = state.publish(committed).await;
    crate::metrics::Metrics::inc(&state.metrics.records_uploaded, count);
    crate::metrics::Metrics::inc(&state.metrics.bytes_uploaded, payload_bytes);
    let results = modified.into_iter();
    Ok(results.map(|modified| UploadResult { modified }).collect())
}

fn validate_batch(state: &AppState, batch: &[RecordUpload]) -> ApiResult<()> {
    let limits = &state.settings.limits;
    if batch.is_empty() {
        return Err(ApiError::bad_request("batch is empty"));
    }
    if batch.len() > limits.max_records_per_batch {
        return Err(ApiError::PayloadTooLarge(format!(
            "at most {} records per batch",
            limits.max_records_per_batch
        )));
    }
    let mut seen = HashSet::with_capacity(batch.len());
    for record in batch {
        validate_record_id(&record.id)?;
        if !seen.insert(record.id.as_str()) {
            return Err(ApiError::bad_request(format!(
                "record {} appears twice in the batch",
                record.id
            )));
        }
        if record.payload.len() > limits.max_record_bytes {
            return Err(ApiError::PayloadTooLarge(format!(
                "record {} exceeds {} bytes",
                record.id, limits.max_record_bytes
            )));
        }
        if record
            .ttl_secs
            .is_some_and(|ttl| i32::try_from(ttl).is_err())
        {
            return Err(ApiError::bad_request(format!(
                "record {} has a ttl_secs that is too large",
                record.id
            )));
        }
        if !record.deleted && record.payload.is_empty() {
            return Err(ApiError::bad_request(format!(
                "record {} has an empty payload",
                record.id
            )));
        }
    }
    Ok(())
}

/// Deletes a collection and all of its records.
#[utoipa::path(delete, path = "/collections/{name}", tag = "records", security(("device_token" = [])),
    params(("name" = String, Path)), responses((status = 204)))]
pub async fn delete_collection(
    State(state): State<AppState>,
    auth: DeviceAuth,
    Path(name): Path<String>,
) -> ApiResult<StatusCode> {
    validate_collection(&name)?;
    let committed = state
        .store
        .delete_collection(auth.account_id, auth.device_id, &name)
        .await?;
    state.publish(committed).await;
    Ok(StatusCode::NO_CONTENT)
}
