use ubs_proto::{CollectionInfo, PushMessage, Record, RecordOrder, RecordUpload};
use uuid::Uuid;

use super::{PgStore, lock_account};
use crate::error::{ApiError, ApiResult};
use crate::push::Event;
use crate::routes::now_ms;
use crate::store::{Committed, RecordRead, RecordStore, Upload, rules};
use crate::{RECORD_OVERHEAD_BYTES, bus};

// One statement is one snapshot, so the collection's timestamps and its records
// agree without a transaction. The outer row exists even when no records match,
// to carry the timestamps. Both directions walk the `records_changes` index.
const READ_ASC: &str = "SELECT c.last_modified, c.purged, c.restored_until, c.epoch,
            r.id, r.modified, r.schema, r.deleted, r.payload
     FROM (SELECT coalesce(max(last_modified), 0) AS last_modified,
                  coalesce(max(tombstones_purged_until), 0) AS purged,
                  coalesce(max(restored_until), 0) AS restored_until,
                  (SELECT epoch::text FROM sync_epoch) AS epoch
           FROM collections WHERE account_id = $1 AND name = $2) c
     LEFT JOIN LATERAL (
         SELECT id, modified, schema, deleted, payload FROM records
         WHERE account_id = $1 AND collection = $2
           AND (ttl_expires IS NULL OR ttl_expires > now())
           AND (modified > $3 OR (modified = $3 AND $4::text IS NOT NULL AND id > $4))
         ORDER BY modified, id
         LIMIT $5
     ) r ON true
     ORDER BY r.modified, r.id";

/// Newest first; no cursor yet (`since` 0, no `after_id`) starts at the newest record.
const READ_DESC: &str = "SELECT c.last_modified, c.purged, c.restored_until, c.epoch,
            r.id, r.modified, r.schema, r.deleted, r.payload
     FROM (SELECT coalesce(max(last_modified), 0) AS last_modified,
                  coalesce(max(tombstones_purged_until), 0) AS purged,
                  coalesce(max(restored_until), 0) AS restored_until,
                  (SELECT epoch::text FROM sync_epoch) AS epoch
           FROM collections WHERE account_id = $1 AND name = $2) c
     LEFT JOIN LATERAL (
         SELECT id, modified, schema, deleted, payload FROM records
         WHERE account_id = $1 AND collection = $2
           AND (ttl_expires IS NULL OR ttl_expires > now())
           AND (($3 = 0 AND $4::text IS NULL) OR modified < $3
                OR (modified = $3 AND $4::text IS NOT NULL AND id < $4))
         ORDER BY modified DESC, id DESC
         LIMIT $5
     ) r ON true
     ORDER BY r.modified DESC, r.id DESC";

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
        order: RecordOrder,
        fetch: i64,
    ) -> ApiResult<RecordRead> {
        type Row = (
            i64,
            i64,
            i64,
            Option<String>,
            Option<String>,
            Option<i64>,
            Option<i16>,
            Option<bool>,
            Option<Vec<u8>>,
        );
        let sql = match order {
            RecordOrder::Asc => READ_ASC,
            RecordOrder::Desc => READ_DESC,
        };
        let rows: Vec<Row> = sqlx::query_as(sql)
            .bind(account_id)
            .bind(collection)
            .bind(since)
            .bind(after_id)
            .bind(fetch)
            .fetch_all(&self.pool)
            .await?;
        let (last_modified, tombstones_purged_until, restored_until, epoch) = rows
            .first()
            .map(|r| (r.0, r.1, r.2, r.3.clone()))
            .unwrap_or_default();
        let records = rows
            .into_iter()
            .filter_map(|(_, _, _, _, id, modified, schema, deleted, payload)| {
                Some(Record {
                    id: id?,
                    modified: modified?,
                    schema: schema? as u16,
                    deleted: deleted?,
                    payload: payload?,
                })
            })
            .collect();
        Ok(RecordRead {
            last_modified,
            tombstones_purged_until,
            restored_until,
            epoch: epoch.unwrap_or_default(),
            records,
        })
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
        // The precondition and the bytes this batch replaces, read after the
        // lock so no other writer can change them before the write.
        let ids: Vec<&str> = batch.iter().map(|r| r.id.as_str()).collect();
        let (collection_last, replaced): (Option<i64>, i64) = sqlx::query_as(
            "SELECT (SELECT last_modified FROM collections WHERE account_id = $1 AND name = $2),
                    (SELECT coalesce(sum(octet_length(payload) + $4), 0)::bigint FROM records
                     WHERE account_id = $1 AND collection = $2 AND id = ANY($3))",
        )
        .bind(account_id)
        .bind(collection)
        .bind(&ids)
        .bind(RECORD_OVERHEAD_BYTES)
        .fetch_one(&mut *tx)
        .await?;
        // Exact, not just "nothing newer": a precondition ahead of the
        // collection means the server lost writes (restored from a backup), and
        // the 412 sends the device to pull, notice and upload them again.
        if if_unmodified_since.is_some_and(|since| since != collection_last.unwrap_or(0)) {
            return Err(ApiError::PreconditionFailed);
        }
        let used_after = rules::usage_after(
            used,
            replaced,
            rules::batch_cost(&batch),
            quota.unwrap_or(default_quota_bytes),
        )?;

        let first = rules::next_modified(now_ms(), account_last);
        let modified = first + batch.len().max(1) as i64 - 1;
        let event = changed(account_id, device_id, collection);
        write_batch(
            &mut tx, account_id, collection, first, used_after, batch, &event,
        )
        .await?;
        tx.commit().await?;
        Ok(Committed {
            value: modified,
            events: vec![event],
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
        // Freeing the storage, deleting (records cascade) and notifying, in one
        // statement; the sum reads the records before the delete removes them.
        let event = changed(account_id, device_id, collection);
        sqlx::query(
            "WITH freed AS (
                 UPDATE accounts SET used_bytes = greatest(used_bytes - (
                     SELECT coalesce(sum(octet_length(payload) + $3), 0)::bigint FROM records
                     WHERE account_id = $1 AND collection = $2
                 ), 0) WHERE id = $1
             ),
             gone AS (DELETE FROM collections WHERE account_id = $1 AND name = $2)
             SELECT pg_notify($4, $5)",
        )
        .bind(account_id)
        .bind(collection)
        .bind(RECORD_OVERHEAD_BYTES)
        .bind(bus::pg::CHANNEL)
        .bind(bus::pg::payload(&event)?)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Committed {
            value: (),
            events: vec![event],
        })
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

/// Every write of an upload in one statement: the account's timestamp and
/// usage, the collection's timestamp, the records, and the push notification
/// (delivered on commit). Foreign keys are checked at the end of the
/// statement, by which time the collection row exists.
///
/// The records get consecutive timestamps from `first`, in the order sent, so
/// reading newest first follows the order the client uploaded them in.
async fn write_batch(
    tx: &mut sqlx::PgConnection,
    account_id: Uuid,
    collection: &str,
    first: i64,
    used_after: i64,
    batch: Vec<RecordUpload>,
    event: &Event,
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
    let last = first + ids.len().max(1) as i64 - 1;
    sqlx::query(
        "WITH account AS (
             UPDATE accounts SET last_modified = $12, used_bytes = greatest($4, 0) WHERE id = $1
         ),
         collection AS (
             INSERT INTO collections (account_id, name, last_modified) VALUES ($1, $2, $12)
             ON CONFLICT (account_id, name) DO UPDATE SET last_modified = EXCLUDED.last_modified
         ),
         upserted AS (
             INSERT INTO records (account_id, collection, id, modified, schema, deleted, payload, ttl_expires)
             SELECT $1, $2, b.id, $3 + b.n - 1, b.schema, b.deleted, b.payload,
                    CASE WHEN b.ttl IS NULL THEN NULL ELSE now() + make_interval(secs => b.ttl) END
             FROM unnest($5::text[], $6::smallint[], $7::bool[], $8::bytea[], $9::int[])
                  WITH ORDINALITY AS b(id, schema, deleted, payload, ttl, n)
             ON CONFLICT (account_id, collection, id) DO UPDATE SET
                 modified = EXCLUDED.modified, schema = EXCLUDED.schema, deleted = EXCLUDED.deleted,
                 payload = EXCLUDED.payload, ttl_expires = EXCLUDED.ttl_expires
         )
         SELECT pg_notify($10, $11)",
    )
    .bind(account_id)
    .bind(collection)
    .bind(first)
    .bind(used_after)
    .bind(ids)
    .bind(schemas)
    .bind(deleted)
    .bind(payloads)
    .bind(ttls)
    .bind(bus::pg::CHANNEL)
    .bind(bus::pg::payload(event)?)
    .bind(last)
    .execute(&mut *tx)
    .await?;
    Ok(())
}
