use std::collections::HashSet;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use ubs_proto::{
    CollectionInfo, PageCursor, PushMessage, Record, RecordPage, RecordQuery, RecordUpload,
    UploadResult,
};
use uuid::Uuid;

use super::now_ms;
use crate::auth::DeviceAuth;
use crate::cbor::Cbor;
use crate::error::{ApiError, ApiResult, ErrorBody};
use crate::push::{self, Event};
use crate::{AppState, RECORD_OVERHEAD_BYTES};

pub const IF_UNMODIFIED_SINCE: &str = "x-if-unmodified-since";

fn validate_collection(name: &str) -> ApiResult<()> {
    let ok = (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    if ok {
        Ok(())
    } else {
        Err(ApiError::bad_request(
            "collection names are 1-32 chars of [a-z0-9_-]",
        ))
    }
}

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
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT name, last_modified FROM collections WHERE account_id = $1 ORDER BY name",
    )
    .bind(auth.account_id)
    .fetch_all(&state.db)
    .await?;
    Ok(Json(
        rows.into_iter()
            .map(|(name, last_modified)| CollectionInfo {
                name,
                last_modified,
            })
            .collect(),
    ))
}

/// Returns records changed after a cursor, oldest first, one page at a time.
#[utoipa::path(get, path = "/collections/{name}", tag = "records", security(("device_token" = [])),
    params(("name" = String, Path), RecordQuery),
    responses((status = 200, body = RecordPage, content_type = "application/cbor")))]
pub async fn get_records(
    State(state): State<AppState>,
    auth: DeviceAuth,
    Path(name): Path<String>,
    Query(query): Query<RecordQuery>,
) -> ApiResult<Cbor<RecordPage>> {
    validate_collection(&name)?;
    let limits = &state.settings.limits;
    let limit = query
        .limit
        .unwrap_or(limits.default_page_size)
        .clamp(1, limits.max_page_size);

    let mut tx = state.db.begin().await?;
    // Read the collection timestamp and records in one snapshot so they agree.
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    let last_modified: i64 = sqlx::query_scalar(
        "SELECT last_modified FROM collections WHERE account_id = $1 AND name = $2",
    )
    .bind(auth.account_id)
    .bind(&name)
    .fetch_optional(&mut *tx)
    .await?
    .unwrap_or(0);
    let mut rows: Vec<(String, i64, i16, bool, Vec<u8>)> = sqlx::query_as(
        "SELECT id, modified, schema, deleted, payload FROM records
         WHERE account_id = $1 AND collection = $2
           AND (ttl_expires IS NULL OR ttl_expires > now())
           AND (modified > $3 OR (modified = $3 AND $4::text IS NOT NULL AND id > $4))
         ORDER BY modified, id
         LIMIT $5",
    )
    .bind(auth.account_id)
    .bind(&name)
    .bind(query.since)
    .bind(query.after_id.as_deref())
    .bind(i64::from(limit) + 1)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    let has_more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    let next = has_more
        .then(|| {
            rows.last().map(|(id, modified, ..)| PageCursor {
                since: *modified,
                after_id: id.clone(),
            })
        })
        .flatten();
    let records = rows
        .into_iter()
        .map(|(id, modified, schema, deleted, payload)| Record {
            id,
            modified,
            schema: schema as u16,
            deleted,
            payload,
        })
        .collect();
    Ok(Cbor(RecordPage {
        records,
        last_modified,
        next,
    }))
}

/// Upserts a batch of records and tombstones. Every record in the batch gets
/// the same new `modified` timestamp, which is strictly greater than any
/// earlier timestamp on the account.
///
/// With `X-If-Unmodified-Since`, the upload is rejected with 412 if another
/// device wrote to the collection after that time; the client should pull,
/// merge and retry.
#[utoipa::path(post, path = "/collections/{name}", tag = "records", security(("device_token" = [])),
    params(("name" = String, Path),
        ("X-If-Unmodified-Since" = Option<i64>, Header, description = "Reject if the collection changed after this time")),
    request_body(content = Vec<RecordUpload>, content_type = "application/cbor"),
    responses(
        (status = 200, body = UploadResult, content_type = "application/cbor"),
        (status = 412, body = ErrorBody, description = "Collection modified since the given time"),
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
    validate_batch(&state, &batch)?;

    let mut tx = state.db.begin().await?;
    // Locking the account row serializes writers per account, which keeps
    // timestamps monotonic and makes the precondition check race-free.
    let (account_last, used, quota): (i64, i64, Option<i64>) = sqlx::query_as(
        "SELECT last_modified, used_bytes, quota_bytes FROM accounts WHERE id = $1 FOR NO KEY UPDATE",
    )
    .bind(auth.account_id)
    .fetch_one(&mut *tx)
    .await?;
    if let Some(since) = if_unmodified_since {
        let collection_last: Option<i64> = sqlx::query_scalar(
            "SELECT last_modified FROM collections WHERE account_id = $1 AND name = $2",
        )
        .bind(auth.account_id)
        .bind(&name)
        .fetch_optional(&mut *tx)
        .await?;
        if collection_last.is_some_and(|last| last > since) {
            return Err(ApiError::PreconditionFailed);
        }
    }

    // Storage accounting: what this batch adds minus what it replaces.
    let ids: Vec<&str> = batch.iter().map(|r| r.id.as_str()).collect();
    let replaced: i64 = sqlx::query_scalar(
        "SELECT coalesce(sum(octet_length(payload) + $4), 0)::bigint FROM records
         WHERE account_id = $1 AND collection = $2 AND id = ANY($3)",
    )
    .bind(auth.account_id)
    .bind(&name)
    .bind(&ids)
    .bind(RECORD_OVERHEAD_BYTES)
    .fetch_one(&mut *tx)
    .await?;
    let payload_bytes: i64 = batch.iter().map(|r| r.payload.len() as i64).sum();
    let added = payload_bytes + RECORD_OVERHEAD_BYTES * batch.len() as i64;
    let used_after = used - replaced + added;
    // Shrinking writes (deletions, smaller records) are always allowed.
    if added > replaced && used_after > quota.unwrap_or(state.settings.limits.default_quota_bytes) {
        return Err(ApiError::QuotaExceeded);
    }

    let modified = now_ms().max(account_last + 1);
    sqlx::query(
        "UPDATE accounts SET last_modified = $2, used_bytes = greatest($3, 0) WHERE id = $1",
    )
    .bind(auth.account_id)
    .bind(modified)
    .bind(used_after)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO collections (account_id, name, last_modified) VALUES ($1, $2, $3)
         ON CONFLICT (account_id, name) DO UPDATE SET last_modified = EXCLUDED.last_modified",
    )
    .bind(auth.account_id)
    .bind(&name)
    .bind(modified)
    .execute(&mut *tx)
    .await?;
    let count = batch.len() as u64;
    upsert_records(&mut tx, auth.account_id, &name, modified, batch).await?;
    notify_changed(&mut tx, auth, &name).await?;
    tx.commit().await?;
    crate::metrics::Metrics::inc(&state.metrics.records_uploaded, count);
    crate::metrics::Metrics::inc(&state.metrics.bytes_uploaded, payload_bytes as u64);
    Ok(Cbor(UploadResult { modified }))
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

async fn upsert_records(
    tx: &mut sqlx::PgConnection,
    account_id: Uuid,
    collection: &str,
    modified: i64,
    batch: Vec<RecordUpload>,
) -> ApiResult<()> {
    let mut ids = Vec::with_capacity(batch.len());
    let mut schemas = Vec::with_capacity(batch.len());
    let mut deleted = Vec::with_capacity(batch.len());
    let mut payloads = Vec::with_capacity(batch.len());
    let mut ttls = Vec::with_capacity(batch.len());
    for r in batch {
        ids.push(r.id);
        schemas.push(r.schema as i16);
        deleted.push(r.deleted);
        payloads.push(r.payload);
        ttls.push(r.ttl_secs.map(|s| s as i32));
    }
    sqlx::query(
        "INSERT INTO records (account_id, collection, id, modified, schema, deleted, payload, ttl_expires)
         SELECT $1, $2, b.id, $3, b.schema, b.deleted, b.payload,
                CASE WHEN b.ttl IS NULL THEN NULL ELSE now() + make_interval(secs => b.ttl) END
         FROM unnest($4::text[], $5::smallint[], $6::bool[], $7::bytea[], $8::int[]) AS b(id, schema, deleted, payload, ttl)
         ON CONFLICT (account_id, collection, id) DO UPDATE SET
             modified = EXCLUDED.modified, schema = EXCLUDED.schema, deleted = EXCLUDED.deleted,
             payload = EXCLUDED.payload, ttl_expires = EXCLUDED.ttl_expires",
    )
    .bind(account_id)
    .bind(collection)
    .bind(modified)
    .bind(ids)
    .bind(schemas)
    .bind(deleted)
    .bind(payloads)
    .bind(ttls)
    .execute(&mut *tx)
    .await?;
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
    let mut tx = state.db.begin().await?;
    sqlx::query("SELECT 1 FROM accounts WHERE id = $1 FOR NO KEY UPDATE")
        .bind(auth.account_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE accounts SET used_bytes = greatest(used_bytes - (
             SELECT coalesce(sum(octet_length(payload) + $3), 0)::bigint FROM records WHERE account_id = $1 AND collection = $2
         ), 0) WHERE id = $1",
    )
    .bind(auth.account_id)
    .bind(&name)
    .bind(RECORD_OVERHEAD_BYTES)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM collections WHERE account_id = $1 AND name = $2")
        .bind(auth.account_id)
        .bind(&name)
        .execute(&mut *tx)
        .await?;
    notify_changed(&mut tx, auth, &name).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Tells the account's other devices that `collection` changed.
async fn notify_changed(
    tx: &mut sqlx::PgConnection,
    auth: DeviceAuth,
    collection: &str,
) -> ApiResult<()> {
    let message = PushMessage::Changed {
        collections: vec![collection.to_owned()],
    };
    push::notify(
        tx,
        &Event {
            account: auth.account_id,
            target: None,
            exclude: Some(auth.device_id),
            message,
        },
    )
    .await
}
