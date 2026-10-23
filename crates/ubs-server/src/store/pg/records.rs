use ubs_proto::{CollectionInfo, PushMessage, Record, RecordUpload};
use uuid::Uuid;

use super::{PgStore, emit, lock_account};
use crate::RECORD_OVERHEAD_BYTES;
use crate::error::{ApiError, ApiResult};
use crate::push::Event;
use crate::routes::now_ms;
use crate::store::{Committed, RecordStore, Upload, rules};

impl RecordStore for PgStore {
    async fn list_collections(&self, account_id: Uuid) -> ApiResult<Vec<CollectionInfo>> {
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT name, last_modified FROM collections WHERE account_id = $1 ORDER BY name",
        )
        .bind(account_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(name, last_modified)| CollectionInfo {
                name,
                last_modified,
            })
            .collect())
    }

    async fn read_records(
        &self,
        account_id: Uuid,
        collection: &str,
        since: i64,
        after_id: Option<&str>,
        fetch: i64,
    ) -> ApiResult<(i64, Vec<Record>)> {
        let mut tx = self.pool.begin().await?;
        // Read the collection timestamp and records in one snapshot so they agree.
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        let last_modified: i64 = sqlx::query_scalar(
            "SELECT last_modified FROM collections WHERE account_id = $1 AND name = $2",
        )
        .bind(account_id)
        .bind(collection)
        .fetch_optional(&mut *tx)
        .await?
        .unwrap_or(0);
        let rows: Vec<(String, i64, i16, bool, Vec<u8>)> = sqlx::query_as(
            "SELECT id, modified, schema, deleted, payload FROM records
             WHERE account_id = $1 AND collection = $2
               AND (ttl_expires IS NULL OR ttl_expires > now())
               AND (modified > $3 OR (modified = $3 AND $4::text IS NOT NULL AND id > $4))
             ORDER BY modified, id
             LIMIT $5",
        )
        .bind(account_id)
        .bind(collection)
        .bind(since)
        .bind(after_id)
        .bind(fetch)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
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
        Ok((last_modified, records))
    }

    async fn upload_records(
        &self,
        upload: Upload<'_>,
        batch: Vec<RecordUpload>,
    ) -> ApiResult<Committed<i64>> {
        let Upload {
            account_id,
            device_id,
            collection,
            if_unmodified_since,
            default_quota_bytes,
        } = upload;
        let mut tx = self.pool.begin().await?;
        // Locking the account row serializes writers per account, which keeps
        // timestamps monotonic and makes the precondition check race-free.
        let (account_last, used, quota): (i64, i64, Option<i64>) = sqlx::query_as(
            "SELECT last_modified, used_bytes, quota_bytes FROM accounts WHERE id = $1 FOR NO KEY UPDATE",
        )
        .bind(account_id)
        .fetch_one(&mut *tx)
        .await?;
        if let Some(since) = if_unmodified_since {
            let collection_last: Option<i64> = sqlx::query_scalar(
                "SELECT last_modified FROM collections WHERE account_id = $1 AND name = $2",
            )
            .bind(account_id)
            .bind(collection)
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
        .bind(account_id)
        .bind(collection)
        .bind(&ids)
        .bind(RECORD_OVERHEAD_BYTES)
        .fetch_one(&mut *tx)
        .await?;
        let used_after = rules::usage_after(
            used,
            replaced,
            rules::batch_cost(&batch),
            quota.unwrap_or(default_quota_bytes),
        )?;

        let modified = rules::next_modified(now_ms(), account_last);
        sqlx::query(
            "UPDATE accounts SET last_modified = $2, used_bytes = greatest($3, 0) WHERE id = $1",
        )
        .bind(account_id)
        .bind(modified)
        .bind(used_after)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO collections (account_id, name, last_modified) VALUES ($1, $2, $3)
             ON CONFLICT (account_id, name) DO UPDATE SET last_modified = EXCLUDED.last_modified",
        )
        .bind(account_id)
        .bind(collection)
        .bind(modified)
        .execute(&mut *tx)
        .await?;
        upsert_records(&mut tx, account_id, collection, modified, batch).await?;
        let mut events = Vec::with_capacity(1);
        emit(
            &mut tx,
            &mut events,
            changed(account_id, device_id, collection),
        )
        .await?;
        tx.commit().await?;
        Ok(Committed {
            value: modified,
            events,
        })
    }

    async fn delete_collection(
        &self,
        account_id: Uuid,
        device_id: Uuid,
        collection: &str,
    ) -> ApiResult<Committed<()>> {
        let mut tx = self.pool.begin().await?;
        lock_account(&mut tx, account_id).await?;
        sqlx::query(
            "UPDATE accounts SET used_bytes = greatest(used_bytes - (
                 SELECT coalesce(sum(octet_length(payload) + $3), 0)::bigint FROM records WHERE account_id = $1 AND collection = $2
             ), 0) WHERE id = $1",
        )
        .bind(account_id)
        .bind(collection)
        .bind(RECORD_OVERHEAD_BYTES)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM collections WHERE account_id = $1 AND name = $2")
            .bind(account_id)
            .bind(collection)
            .execute(&mut *tx)
            .await?;
        let mut events = Vec::with_capacity(1);
        emit(
            &mut tx,
            &mut events,
            changed(account_id, device_id, collection),
        )
        .await?;
        tx.commit().await?;
        Ok(Committed { value: (), events })
    }
}

/// Tells the account's other devices that `collection` changed.
fn changed(account_id: Uuid, writer: Uuid, collection: &str) -> Event {
    Event {
        account: account_id,
        target: None,
        exclude: Some(writer),
        message: PushMessage::Changed {
            collections: vec![collection.to_owned()],
        },
    }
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
