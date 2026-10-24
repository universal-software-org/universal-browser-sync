use ubs_proto::{PairedSession, PairingJoined, PairingResult, PairingStatus};
use uuid::Uuid;

use super::accounts::account_keys;
use super::{PgStore, insert_device, lock_account};
use crate::error::{ApiError, ApiResult};
use crate::store::PairingStore;

/// The joining device's public key and sealed details, once it has joined.
type JoinerRow = (Option<Vec<u8>>, Option<Vec<u8>>);

impl PairingStore for PgStore {
    async fn offer_pairing(
        &self,
        id: &str,
        account_id: Uuid,
        device_id: Uuid,
        join_hash: &[u8],
        public_key: &[u8],
        meta: &[u8],
        ttl_secs: i64,
    ) -> ApiResult<i64> {
        Ok(sqlx::query_scalar(
            "INSERT INTO pairing_channels
                 (id, account_id, created_by, join_hash, existing_public_key, existing_meta, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6, now() + make_interval(secs => $7))
             RETURNING (extract(epoch FROM expires_at) * 1000)::bigint",
        )
        .bind(id)
        .bind(account_id)
        .bind(device_id)
        .bind(join_hash)
        .bind(public_key)
        .bind(meta)
        .bind(ttl_secs as f64)
        .fetch_one(&self.pool)
        .await?)
    }

    async fn join_pairing(
        &self,
        id: &str,
        join_hash: &[u8],
        public_key: &[u8],
        token_hash: &[u8],
        meta: &[u8],
    ) -> ApiResult<PairingJoined> {
        let joined: Option<(Vec<u8>, Vec<u8>)> = sqlx::query_as(
            "UPDATE pairing_channels SET new_public_key = $3, token_hash = $4, new_meta = $5
             WHERE id = $1 AND join_hash = $2 AND expires_at > now() AND new_public_key IS NULL
             RETURNING existing_public_key, existing_meta",
        )
        .bind(id)
        .bind(join_hash)
        .bind(public_key)
        .bind(token_hash)
        .bind(meta)
        .fetch_optional(&self.pool)
        .await?;
        if let Some((existing_public_key, existing_meta)) = joined {
            return Ok(PairingJoined {
                existing_public_key,
                existing_meta,
            });
        }
        // Only someone holding the code learns that another device got there first.
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pairing_channels
                            WHERE id = $1 AND join_hash = $2 AND expires_at > now())",
        )
        .bind(id)
        .bind(join_hash)
        .fetch_one(&self.pool)
        .await?;
        Err(if exists {
            ApiError::Conflict(
                "already_joined",
                "another device already joined this pairing".into(),
            )
        } else {
            ApiError::NotFound
        })
    }

    async fn pairing_status(&self, id: &str, device_id: Uuid) -> ApiResult<Option<PairingStatus>> {
        let row: Option<JoinerRow> = sqlx::query_as(
            "SELECT new_public_key, new_meta FROM pairing_channels
             WHERE id = $1 AND created_by = $2 AND expires_at > now()",
        )
        .bind(id)
        .bind(device_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(new_public_key, new_meta)| PairingStatus {
            new_public_key,
            new_meta,
        }))
    }

    async fn complete_pairing(
        &self,
        id: &str,
        account_id: Uuid,
        approver: Uuid,
        sealed: &[u8],
        max_devices: i64,
    ) -> ApiResult<()> {
        let mut tx = self.pool.begin().await?;
        // Same lock order as revocation and recovery (account first). Once held, a
        // device they removed no longer exists, so it can't approve a new one.
        lock_account(&mut tx, account_id).await?;
        let found: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM devices WHERE id = $1 AND account_id = $2")
                .bind(approver)
                .bind(account_id)
                .fetch_optional(&mut *tx)
                .await?;
        found.ok_or(ApiError::Unauthorized)?;
        let row: Option<(Vec<u8>,)> = sqlx::query_as(
            "SELECT token_hash FROM pairing_channels
             WHERE id = $1 AND created_by = $2 AND account_id = $3 AND token_hash IS NOT NULL
               AND sealed IS NULL AND expires_at > now() FOR UPDATE",
        )
        .bind(id)
        .bind(approver)
        .bind(account_id)
        .fetch_optional(&mut *tx)
        .await?;
        let (token_hash,) = row.ok_or(ApiError::NotFound)?;
        // The device is registered under the hash the new device sent; the server never holds its token.
        let device_id = insert_device(&mut tx, max_devices, account_id, &token_hash).await?;
        sqlx::query("UPDATE pairing_channels SET sealed = $2, device_id = $3 WHERE id = $1")
            .bind(id)
            .bind(sealed)
            .bind(device_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn cancel_pairing(&self, id: &str, device_id: Uuid) -> ApiResult<bool> {
        // Once approved the new device is registered; it is removed like any other device.
        let result = sqlx::query(
            "DELETE FROM pairing_channels WHERE id = $1 AND created_by = $2 AND sealed IS NULL",
        )
        .bind(id)
        .bind(device_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn pairing_result(
        &self,
        id: &str,
        token_hash: &[u8],
    ) -> ApiResult<Option<PairingResult>> {
        let mut tx = self.pool.begin().await?;
        let row: Option<(Option<Vec<u8>>, Uuid, Option<Uuid>)> = sqlx::query_as(
            "SELECT sealed, account_id, device_id FROM pairing_channels
             WHERE id = $1 AND token_hash = $2 AND expires_at > now() FOR UPDATE",
        )
        .bind(id)
        .bind(token_hash)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((sealed, account_id, device_id)) = row else {
            return Ok(None);
        };
        let mut result = PairingResult::default();
        if let (Some(sealed), Some(device_id)) = (sealed, device_id) {
            let keys = account_keys(&mut *tx, account_id).await?;
            result.session = Some(PairedSession {
                account_id: account_id.to_string(),
                device_id: device_id.to_string(),
                wrapped_ak: keys.wrapped_ak.clone(),
            });
            result.keys = Some(keys);
            result.sealed = Some(sealed);
            // Hand the result out exactly once.
            sqlx::query("DELETE FROM pairing_channels WHERE id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(Some(result))
    }
}
