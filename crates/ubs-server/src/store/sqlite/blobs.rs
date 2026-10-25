use serde_bytes::ByteBuf;
use uuid::Uuid;

use super::{LimitColumns, SqliteStore, limit_columns, limits_from_columns};
use crate::error::{ApiError, ApiResult};
use crate::routes::now_ms;
use crate::store::{BlobLimits, BlobStore, DefaultLimits, NewBlob, rules};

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
        let mut tx = self.write_account(account_id).await?;
        let blob: Option<(i64, i64, bool)> = sqlx::query_as(
            "SELECT size, chunks, complete FROM blobs
             WHERE id = $1 AND account_id = $2 AND sender_device = $3 AND expires_at > $4",
        )
        .bind(blob_id)
        .bind(account_id)
        .bind(sender)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((size, chunks, complete)) = blob else {
            return Err(ApiError::NotFound);
        };
        if complete {
            return Err(ApiError::Conflict(
                "blob_complete",
                "every chunk of this file has arrived".into(),
            ));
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
        sqlx::query(
            "INSERT INTO blob_chunks (blob_id, n, data) VALUES ($1, $2, $3)
             ON CONFLICT (blob_id, n) DO UPDATE SET data = excluded.data",
        )
        .bind(blob_id)
        .bind(i64::from(index))
        .bind(data)
        .execute(&mut *tx)
        .await?;
        let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM blob_chunks WHERE blob_id = $1")
            .bind(blob_id)
            .fetch_one(&mut *tx)
            .await?;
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
        let data: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT c.data FROM blob_chunks c JOIN blobs b ON b.id = c.blob_id
             WHERE b.id = $1 AND b.target_device = $2 AND b.complete AND b.expires_at > $3
               AND c.n = $4",
        )
        .bind(blob_id)
        .bind(device_id)
        .bind(now_ms())
        .bind(i64::from(index))
        .fetch_optional(&self.reader)
        .await?;
        Ok(data.map(ByteBuf::from))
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
        if let Some(cost) = cost {
            refund(&mut tx, account_id, cost).await?;
        }
        tx.commit().await?;
        Ok(cost.is_some())
    }
}

/// Gives back the storage deleted blobs were charged.
pub(super) async fn refund(
    conn: &mut sqlx::SqliteConnection,
    account_id: Uuid,
    bytes: i64,
) -> ApiResult<()> {
    sqlx::query("UPDATE accounts SET used_bytes = max(used_bytes - $2, 0) WHERE id = $1")
        .bind(account_id)
        .bind(bytes)
        .execute(&mut *conn)
        .await?;
    Ok(())
}
