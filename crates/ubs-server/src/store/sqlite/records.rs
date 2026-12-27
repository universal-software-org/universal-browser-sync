use std::fmt::Write as _;

use futures_util::TryStreamExt as _;
use ubs_proto::{
    CollectionInfo, CollectionUpload, MAX_INLINE_CHANGE, PushMessage, Record, RecordChange,
    RecordOrder, RecordPage, RecordUpload, TunnelMessage,
};
use ubs_store_proto::StoreError;
use uuid::Uuid;

use super::{SqliteStore, limits_from_columns};
use crate::RECORD_OVERHEAD_BYTES;
use crate::error::{ApiError, ApiResult};
use crate::push::Event;
use crate::routes::now_ms;
use crate::store::{Committed, RecordRead, RecordStore, rules};

const READ_COLLECTION: &str = "SELECT c.last_modified, c.tombstones_purged_until, c.restored_until
     FROM collections c WHERE c.account_id = $1 AND c.name = $2";

// Both directions walk the `records_changes` index.
const READ_ASC: &str = "SELECT id, modified, schema, deleted, payload FROM records
     WHERE account_id = $1 AND collection = $2
       AND (ttl_expires IS NULL OR ttl_expires > $6)
       AND (modified > $3 OR (modified = $3 AND $4 IS NOT NULL AND id > $4))
     ORDER BY modified, id
     LIMIT $5";

/// Newest first; no cursor yet (`since` 0, no `after_id`) starts at the newest record. The upper bound
/// says nothing the last condition doesn't, but lets SQLite start at the cursor instead of reading
/// down to it from the newest record.
const READ_DESC: &str = "SELECT id, modified, schema, deleted, payload FROM records
     WHERE account_id = $1 AND collection = $2
       AND (ttl_expires IS NULL OR ttl_expires > $6)
       AND modified <= CASE WHEN $3 = 0 AND $4 IS NULL THEN 9223372036854775807 ELSE $3 END
       AND (($3 = 0 AND $4 IS NULL) OR modified < $3
            OR (modified = $3 AND $4 IS NOT NULL AND id < $4))
     ORDER BY modified DESC, id DESC
     LIMIT $5";

impl RecordStore for SqliteStore {
    async fn list_collections(&self, account_id: Uuid) -> ApiResult<Vec<CollectionInfo>> {
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT name, last_modified FROM collections WHERE account_id = $1 ORDER BY name",
        )
        .bind(account_id)
        .fetch_all(&self.reader)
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
        max_bytes: i64,
    ) -> ApiResult<RecordRead> {
        // One read transaction is one snapshot, so the collection's timestamps
        // and its records agree.
        let mut tx = self.reader.begin().await?;
        let (last_modified, tombstones_purged_until, restored_until): (i64, i64, i64) =
            sqlx::query_as(READ_COLLECTION)
                .bind(account_id)
                .bind(collection)
                .fetch_optional(&mut *tx)
                .await?
                .unwrap_or_default();
        let epoch: Option<String> =
            sqlx::query_scalar("SELECT sync_epoch FROM accounts WHERE id = $1")
                .bind(account_id)
                .fetch_optional(&mut *tx)
                .await?;
        let sql = match order {
            RecordOrder::Asc => READ_ASC,
            RecordOrder::Desc => READ_DESC,
        };
        let mut records = Vec::new();
        let mut bytes: i64 = 0;
        let mut has_more = false;
        {
            let mut rows = sqlx::query_as::<_, (String, i64, i16, bool, Vec<u8>)>(sql)
                .bind(account_id)
                .bind(collection)
                .bind(since)
                .bind(after_id)
                .bind(fetch)
                .bind(now_ms())
                .fetch(&mut *tx);
            while let Some((id, modified, schema, deleted, payload)) = rows.try_next().await? {
                let row_bytes = payload.len() as i64 + RECORD_OVERHEAD_BYTES;
                if !records.is_empty() && bytes.saturating_add(row_bytes) > max_bytes {
                    has_more = true;
                    break;
                }
                bytes = bytes.saturating_add(row_bytes);
                records.push(Record {
                    id,
                    modified,
                    schema: schema as u16,
                    deleted,
                    payload,
                });
            }
        }
        tx.commit().await?;
        Ok(RecordRead {
            last_modified,
            tombstones_purged_until,
            restored_until,
            epoch: epoch.unwrap_or_default(),
            records,
            has_more,
        })
    }

    async fn upload_records(
        &self,
        account_id: Uuid,
        device_id: Uuid,
        uploads: Vec<CollectionUpload>,
    ) -> ApiResult<Committed<Vec<i64>>> {
        // An upload that only deletes frees space, so it goes through on a full disk.
        let records = uploads.iter().flat_map(|u| &u.records);
        let adding: usize = records.map(|r| r.payload.len()).sum();
        if adding > 0 {
            self.check_disk(adding as u64)?;
        }
        // Writes take turns, which keeps timestamps monotonic and makes the
        // precondition check race-free. Each statement is a trip to the
        // connection's thread that every other write waits behind, so an
        // upload makes four: begin, read, write, commit; and two more per
        // further collection.
        let mut tx = self.write().await?;
        let mut done = Committed {
            value: vec![],
            events: vec![],
        };
        for upload in uploads {
            let (modified, event) = self
                .upload_collection(&mut tx, account_id, device_id, upload)
                .await?;
            done.value.push(modified);
            done.events.push(event);
        }
        tx.commit().await?;
        Ok(done)
    }

    async fn delete_collection(
        &self,
        account_id: Uuid,
        device_id: Uuid,
        collection: &str,
    ) -> ApiResult<Committed<()>> {
        let mut tx = self.write_device(account_id, device_id).await?;
        // Free the storage before the delete (records cascade) removes what it counts.
        sqlx::query(
            "UPDATE accounts SET used_bytes = max(used_bytes - (
                 SELECT coalesce(sum(length(payload) + $3), 0) FROM records
                 WHERE account_id = $1 AND collection = $2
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
        // The collection's timestamp starts over from the account's, which is past everything a
        // device has read, so a device holding records of the old collection could not tell from
        // the next write that they are gone. A new epoch makes every device ask: for this
        // collection, restored_until is back at 0 and they upload what they hold again; for the
        // others, nothing was lost, and restored_until is their current timestamp.
        sqlx::query("UPDATE accounts SET sync_epoch = lower(hex(randomblob(16))) WHERE id = $1")
            .bind(account_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE collections SET restored_until = last_modified WHERE account_id = $1")
            .bind(account_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Committed {
            value: (),
            events: vec![changed(account_id, device_id, collection)],
        })
    }
}

impl SqliteStore {
    /// One collection's part of an upload, within its transaction. The read also checks the
    /// account isn't frozen for a move (see `write_account`).
    async fn upload_collection(
        &self,
        tx: &mut sqlx::SqliteConnection,
        account_id: Uuid,
        device_id: Uuid,
        upload: CollectionUpload,
    ) -> ApiResult<(i64, Event)> {
        let CollectionUpload {
            collection,
            since,
            records: mut batch,
        } = upload;
        let now = now_ms();
        let ids = serde_json::to_string(&batch.iter().map(|r| &r.id).collect::<Vec<_>>())
            .map_err(anyhow::Error::from)?;
        // The account and its limits, the precondition, and the bytes this batch replaces.
        let UploadContext {
            last_modified: account_last,
            used_bytes: used,
            quota_bytes: quota,
            denied_collections: denied,
            retention_days: retention,
            max_file_bytes: max_file,
            frozen,
            device_exists,
            collection_count,
            collection_last,
            replaced,
            sync_epoch,
            tombstones_purged_until,
            restored_until,
        } = sqlx::query_as(
            "SELECT a.last_modified, a.used_bytes, a.quota_bytes, a.denied_collections,
                    a.retention_days, a.max_file_bytes, a.frozen, a.sync_epoch,
                    EXISTS (SELECT 1 FROM devices WHERE id = $5 AND account_id = $1) AS device_exists,
                    (SELECT count(*) FROM collections WHERE account_id = $1) AS collection_count,
                    c.last_modified AS collection_last,
                    coalesce(c.tombstones_purged_until, 0) AS tombstones_purged_until,
                    coalesce(c.restored_until, 0) AS restored_until,
                    (SELECT coalesce(sum(length(payload) + $4), 0) FROM records
                     WHERE account_id = $1 AND collection = $2
                       AND id IN (SELECT value FROM json_each($3))) AS replaced
             FROM accounts a LEFT JOIN collections c ON c.account_id = a.id AND c.name = $2
             WHERE a.id = $1",
        )
        .bind(account_id)
        .bind(&collection)
        .bind(ids)
        .bind(RECORD_OVERHEAD_BYTES)
        .bind(device_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(ApiError::Store(StoreError::Unauthorized))?;
        if frozen {
            return Err(ApiError::Store(StoreError::AccountMoving));
        }
        if !device_exists {
            return Err(ApiError::Store(StoreError::Unauthorized));
        }
        if collection_last.is_none() && collection_count >= rules::MAX_COLLECTIONS_PER_ACCOUNT {
            return Err(ApiError::Conflict(
                "too_many_collections",
                "the account has too many collections".into(),
            ));
        }
        let limits = limits_from_columns((quota, denied, retention, max_file))?;
        let added = rules::batch_cost(&batch);
        rules::check_collection(
            limits.denied_collections(&self.defaults),
            &collection,
            replaced,
            added,
        )?;
        // Exact, not just "nothing newer": a precondition ahead of the
        // collection means the server lost writes (restored from a backup), and
        // the 412 sends the device to pull, notice and upload them again.
        if since.is_some_and(|since| since != collection_last.unwrap_or(0)) {
            return Err(ApiError::Store(StoreError::PreconditionFailed));
        }
        let used_after =
            rules::usage_after(used, replaced, added, limits.quota_bytes(&self.defaults))?;
        let retention_days = limits.retention_days(&self.defaults);
        for r in &mut batch {
            r.ttl_secs = rules::clamp_ttl(r.ttl_secs, retention_days);
        }

        // The records get consecutive timestamps from `first`, in the order
        // sent, so reading newest first follows the order the client uploaded
        // them in.
        let first = rules::next_modified(now, account_last);
        let last = first + batch.len().max(1) as i64 - 1;
        let change = inline(&collection, first, &batch).map(|records| RecordChange {
            collection: collection.clone(),
            since: collection_last.unwrap_or(0),
            page: RecordPage {
                records,
                last_modified: last,
                tombstones_purged_until,
                epoch: sync_epoch,
                restored_until,
                next: None,
            },
        });
        write_batch(
            tx,
            BatchWrite {
                account_id,
                collection: &collection,
                first,
                last,
                used_after,
                now,
                batch,
            },
        )
        .await?;
        let event = Event {
            detail: change.map(|c| TunnelMessage::Records(Box::new(c))),
            ..changed(account_id, device_id, &collection)
        };
        Ok((last, event))
    }
}

/// What an upload reads about its account and collection before writing.
#[derive(sqlx::FromRow)]
struct UploadContext {
    last_modified: i64,
    used_bytes: i64,
    quota_bytes: Option<i64>,
    denied_collections: Option<String>,
    retention_days: Option<i64>,
    max_file_bytes: Option<i64>,
    frozen: bool,
    device_exists: bool,
    collection_count: i64,
    collection_last: Option<i64>,
    replaced: i64,
    sync_epoch: String,
    tombstones_purged_until: i64,
    restored_until: i64,
}

/// Every write of an upload, sent as one batch of statements: the account's
/// timestamp and usage, the collection's timestamp, and the records, upserted
/// with one multi-row insert. Parameters are numbered, and every statement
/// reads from the one list.
struct BatchWrite<'a> {
    account_id: Uuid,
    collection: &'a str,
    /// The timestamps of the records: `first`, `first + 1`, ... up to `last`, which is also the collection's and the account's.
    first: i64,
    last: i64,
    used_after: i64,
    now: i64,
    batch: Vec<RecordUpload>,
}

async fn write_batch(tx: &mut sqlx::SqliteConnection, write: BatchWrite<'_>) -> ApiResult<()> {
    let BatchWrite {
        account_id,
        collection,
        first,
        last,
        used_after,
        now,
        batch,
    } = write;
    let mut sql = String::from(
        "UPDATE accounts SET last_modified = $4, used_bytes = max($3, 0) WHERE id = $1;
         INSERT INTO collections (account_id, name, last_modified) VALUES ($1, $2, $4)
         ON CONFLICT (account_id, name) DO UPDATE SET last_modified = excluded.last_modified;",
    );
    if !batch.is_empty() {
        sql.push_str(
            "INSERT INTO records (account_id, collection, id, modified, schema, deleted, payload, ttl_expires) VALUES ",
        );
        for i in 0..batch.len() {
            let p = 5 + i * 6;
            if i > 0 {
                sql.push(',');
            }
            let _ = write!(
                sql,
                "($1, $2, ${}, ${}, ${}, ${}, ${}, ${})",
                p,
                p + 1,
                p + 2,
                p + 3,
                p + 4,
                p + 5
            );
        }
        sql.push_str(
            " ON CONFLICT (account_id, collection, id) DO UPDATE SET
                 modified = excluded.modified, schema = excluded.schema, deleted = excluded.deleted,
                 payload = excluded.payload, ttl_expires = excluded.ttl_expires",
        );
    }
    // Only numbered placeholders are spliced in; every value is bound.
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(account_id)
        .bind(collection)
        .bind(used_after)
        .bind(last);
    for (modified, r) in (first..).zip(batch) {
        query = query
            .bind(r.id)
            .bind(modified)
            .bind(r.schema as i16)
            .bind(r.deleted)
            .bind(r.payload)
            .bind(r.ttl_secs.map(|s| now + i64::from(s) * 1000));
    }
    query.execute(tx).await?;
    Ok(())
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
        detail: None,
    }
}

/// The records of a write small enough to send along with the news of it. Tabs never are: devices
/// only read each other's when someone looks at them.
fn inline(collection: &str, first: i64, batch: &[RecordUpload]) -> Option<Vec<Record>> {
    let bytes: usize = batch.iter().map(|r| r.payload.len() + r.id.len()).sum();
    if collection == ubs_proto::collections::TABS || bytes > MAX_INLINE_CHANGE {
        return None;
    }
    let record = |(modified, r): (i64, &RecordUpload)| Record {
        id: r.id.clone(),
        modified,
        schema: r.schema,
        deleted: r.deleted,
        payload: r.payload.clone(),
    };
    Some((first..).zip(batch).map(record).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A page costs the same however far into a collection it starts.
    #[tokio::test]
    async fn pages_start_at_their_cursor() {
        let dir = std::env::temp_dir().join(format!("ubs-page-plan-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SqliteStore::connect(dir.join("ubs.db"), 1).await.unwrap();
        for (sql, bound) in [(READ_ASC, "modified>?"), (READ_DESC, "modified<?")] {
            let steps: Vec<(i64, i64, i64, String)> =
                sqlx::query_as(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}")))
                    .fetch_all(&store.reader)
                    .await
                    .unwrap();
            let plan = format!("{steps:?}");
            assert!(plan.contains("records_changes"), "{plan}");
            assert!(plan.contains(bound), "{plan}");
        }
        store.close().await;
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
