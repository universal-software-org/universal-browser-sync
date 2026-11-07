//! Files sent between devices. The database keeps each blob's row and which of
//! its chunks have arrived; the sealed chunks are files under
//! `<database>-files/<blob id>/<n>`. A chunk then never goes through the one
//! writer connection, where a megabyte at a time held up every other write,
//! and deleting a file gives its space straight back to the disk.
//!
//! Deleting a blob's row, however it happens (its target, expiry, or its device
//! or account going), puts its ID in `blob_trash` (a trigger), and
//! [`SqliteStore::empty_blob_trash`] removes the files.

use std::time::Duration;

use serde_bytes::ByteBuf;
use uuid::Uuid;

use super::{LimitColumns, SqliteStore, limit_columns, limits_from_columns};
use crate::error::{ApiError, ApiResult};
use crate::routes::now_ms;
use crate::store::{BlobLimits, BlobStore, DefaultLimits, NewBlob, rules};

/// Trash emptied per pass.
const TRASH_PER_PASS: i64 = 500;

impl BlobStore for SqliteStore {
    async fn create_blob(
        &self,
        blob: &NewBlob,
        defaults: &DefaultLimits,
        limits: BlobLimits,
    ) -> ApiResult<Uuid> {
        let now = now_ms();
        let mut tx = self.write_account(blob.account_id).await?;
        let found: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM devices WHERE id = $1 AND account_id = $2)",
        )
        .bind(blob.target)
        .bind(blob.account_id)
        .fetch_one(&mut *tx)
        .await?;
        if !found {
            return Err(ApiError::NotFound);
        }
        let used: i64 = sqlx::query_scalar("SELECT used_bytes FROM accounts WHERE id = $1")
            .bind(blob.account_id)
            .fetch_one(&mut *tx)
            .await?;
        let columns: LimitColumns = sqlx::query_as(concat!(
            "SELECT ",
            limit_columns!(),
            " FROM accounts WHERE id = $1"
        ))
        .bind(blob.account_id)
        .fetch_one(&mut *tx)
        .await?;
        let account = limits_from_columns(columns)?;
        rules::check_file_size(blob.size, account.max_file_bytes(defaults))?;
        let cost = rules::blob_cost(blob.size);
        let used_after = rules::usage_after(used, 0, cost, account.quota_bytes(defaults))?;
        // The disk must hold this file on top of what files already started still have to send.
        let promised: i64 = sqlx::query_scalar(
            "SELECT coalesce(sum(max(b.size - $2 * (SELECT count(*) FROM blob_chunks c
                                                    WHERE c.blob_id = b.id), 0)), 0)
             FROM blobs b WHERE NOT b.complete AND b.expires_at > $1",
        )
        .bind(now)
        .bind(ubs_proto::FILE_CHUNK_LEN as i64)
        .fetch_one(&mut *tx)
        .await?;
        self.check_disk(promised.max(0) as u64 + blob.size)?;

        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO blobs (id, account_id, sender_device, target_device, size, chunks, cost,
                                created_at, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(id)
        .bind(blob.account_id)
        .bind(blob.sender)
        .bind(blob.target)
        .bind(blob.size as i64)
        .bind(ubs_proto::file_chunk_count(blob.size) as i64)
        .bind(cost)
        .bind(now)
        .bind(now + i64::from(limits.upload_ttl_secs) * 1000)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE accounts SET used_bytes = $2 WHERE id = $1")
            .bind(blob.account_id)
            .bind(used_after)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(id)
    }

    async fn put_blob_chunk(
        &self,
        account_id: Uuid,
        sender: Uuid,
        blob_id: Uuid,
        index: u32,
        data: &[u8],
        limits: BlobLimits,
    ) -> ApiResult<bool> {
        let now = now_ms();
        // Checked before anything is written, without the writer.
        let blob: Option<(i64, bool)> = sqlx::query_as(
            "SELECT size, complete FROM blobs
             WHERE id = $1 AND account_id = $2 AND sender_device = $3 AND expires_at > $4",
        )
        .bind(blob_id)
        .bind(account_id)
        .bind(sender)
        .bind(now)
        .fetch_optional(&self.reader)
        .await?;
        let Some((size, complete)) = blob else {
            return Err(ApiError::NotFound);
        };
        if complete {
            return Err(blob_complete());
        }
        // The sealed length of each chunk follows from the size, so what is stored is what was charged.
        match ubs_proto::sealed_chunk_len(size as u64, index.into()) {
            None => return Err(ApiError::bad_request("no such chunk")),
            Some(len) if len != data.len() as u64 => {
                return Err(ApiError::bad_request(format!(
                    "chunk {index} must be {len} bytes"
                )));
            }
            Some(_) => {}
        }
        // A retried chunk replaces the first copy.
        self.files.write(blob_id, index, data).await?;

        // Then noted in one short write. The blob may have gone meanwhile:
        // its trash entry may already be emptied, so its files go here.
        let mut tx = self.write_account(account_id).await?;
        sqlx::query(
            "INSERT INTO blob_chunks (blob_id, n)
             SELECT $1, $2 WHERE EXISTS (
                 SELECT 1 FROM blobs WHERE id = $1 AND account_id = $3 AND sender_device = $4
                                       AND expires_at > $5 AND NOT complete)
             ON CONFLICT DO NOTHING",
        )
        .bind(blob_id)
        .bind(i64::from(index))
        .bind(account_id)
        .bind(sender)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        // Still going: another while from this chunk, within the cap from the start.
        let state: Option<(i64, bool, i64)> = sqlx::query_as(
            "UPDATE blobs
             SET expires_at = CASE WHEN complete THEN expires_at ELSE min(created_at + $5, $6) END
             WHERE id = $1 AND account_id = $2 AND sender_device = $3 AND expires_at > $4
             RETURNING chunks, complete, (SELECT count(*) FROM blob_chunks WHERE blob_id = $1)",
        )
        .bind(blob_id)
        .bind(account_id)
        .bind(sender)
        .bind(now)
        .bind(i64::from(limits.max_upload_secs) * 1000)
        .bind(now + i64::from(limits.upload_ttl_secs) * 1000)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((chunks, complete, stored)) = state else {
            drop(tx);
            self.files.remove(blob_id).await?;
            return Err(ApiError::NotFound);
        };
        if complete {
            return Err(blob_complete());
        }
        let complete = stored == chunks;
        if complete {
            sqlx::query("UPDATE blobs SET complete = 1, expires_at = $2 WHERE id = $1")
                .bind(blob_id)
                .bind(now + i64::from(limits.ttl_secs) * 1000)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(complete)
    }

    async fn get_blob_chunk(
        &self,
        device_id: Uuid,
        blob_id: Uuid,
        index: u32,
    ) -> ApiResult<Option<ByteBuf>> {
        let size: Option<i64> = sqlx::query_scalar(
            "SELECT b.size FROM blobs b JOIN blob_chunks c ON c.blob_id = b.id
             WHERE b.id = $1 AND b.target_device = $2 AND b.complete AND b.expires_at > $3
               AND c.n = $4",
        )
        .bind(blob_id)
        .bind(device_id)
        .bind(now_ms())
        .bind(i64::from(index))
        .fetch_optional(&self.reader)
        .await?;
        let Some(size) = size else {
            return Ok(None);
        };
        let Some(data) = self.files.read(blob_id, index).await? else {
            return Ok(None);
        };
        // Cut short by a crash: as good as missing.
        if ubs_proto::sealed_chunk_len(size as u64, index.into()) != Some(data.len() as u64) {
            return Ok(None);
        }
        Ok(Some(ByteBuf::from(data)))
    }

    async fn delete_blob(
        &self,
        account_id: Uuid,
        device_id: Uuid,
        blob_id: Uuid,
    ) -> ApiResult<bool> {
        let mut tx = self.write_account(account_id).await?;
        let cost: Option<i64> = sqlx::query_scalar(
            "DELETE FROM blobs
             WHERE id = $1 AND account_id = $2 AND (sender_device = $3 OR target_device = $3)
             RETURNING cost",
        )
        .bind(blob_id)
        .bind(account_id)
        .bind(device_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(cost) = cost else {
            return Ok(false);
        };
        super::refund(&mut tx, account_id, cost).await?;
        // Its files go now rather than at the next purge. Should that fail,
        // the purge's sweep finds them without a blob.
        sqlx::query("DELETE FROM blob_trash WHERE id = $1")
            .bind(blob_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        if let Err(e) = self.files.remove(blob_id).await {
            tracing::warn!("removing a delivered file: {e}");
        }
        Ok(true)
    }
}

impl SqliteStore {
    /// Removes the files of blobs whose rows were deleted. Returns how many.
    pub(super) async fn empty_blob_trash(&self) -> ApiResult<u64> {
        let mut removed = 0;
        loop {
            let ids: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM blob_trash LIMIT $1")
                .bind(TRASH_PER_PASS)
                .fetch_all(&self.reader)
                .await?;
            if ids.is_empty() {
                return Ok(removed);
            }
            for &id in &ids {
                self.files.remove(id).await?;
            }
            let mut tx = self.write().await?;
            for &id in &ids {
                sqlx::query("DELETE FROM blob_trash WHERE id = $1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            removed += ids.len() as u64;
        }
    }

    /// Empties the trash after a write that deleted a device's or an account's
    /// files, so they don't wait for the purge. A failure leaves them for it.
    pub(super) async fn forget_blob_files(&self) {
        if let Err(e) = self.empty_blob_trash().await {
            tracing::warn!("removing deleted files: {e}");
        }
    }

    /// Removes blob directories that no blob names and that haven't changed
    /// for `idle`: what a crash left between writing a chunk and noting it, or
    /// between deleting a blob and removing its files. Returns how many.
    pub(super) async fn sweep_blob_files(&self, idle: Duration) -> ApiResult<u64> {
        let mut removed = 0;
        for id in self.files.idle_dirs(idle).await? {
            let known: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM blobs WHERE id = $1)
                     OR EXISTS (SELECT 1 FROM blob_trash WHERE id = $1)",
            )
            .bind(id)
            .fetch_one(&self.reader)
            .await?;
            if !known {
                self.files.remove(id).await?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}

fn blob_complete() -> ApiError {
    ApiError::Conflict(
        "blob_complete",
        "every chunk of this file has arrived".into(),
    )
}
