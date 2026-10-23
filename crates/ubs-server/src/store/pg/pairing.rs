use ubs_proto::{PairedSession, PairingJoined, PairingView};
use uuid::Uuid;

use super::accounts::account_keys;
use super::{PgStore, insert_device, lock_account};
use crate::error::{ApiError, ApiResult};
use crate::store::PairingStore;

type ChannelRow = (Option<Vec<u8>>, Option<Vec<u8>>, Option<Uuid>, Option<Uuid>);

impl PairingStore for PgStore {
    async fn create_pairing(
        &self,
        id: &str,
        secret_hash: &[u8],
        public_key: &[u8],
        token_hash: &[u8],
        ttl_secs: i64,
    ) -> ApiResult<i64> {
        Ok(sqlx::query_scalar(
            "INSERT INTO pairing_channels (id, secret_hash, new_public_key, token_hash, expires_at)
             VALUES ($1, $2, $3, $4, now() + make_interval(secs => $5))
             RETURNING (extract(epoch FROM expires_at) * 1000)::bigint",
        )
        .bind(id)
        .bind(secret_hash)
        .bind(public_key)
        .bind(token_hash)
        .bind(ttl_secs as f64)
        .fetch_one(&self.pool)
        .await?)
    }

    async fn set_pairing_meta(&self, id: &str, secret_hash: &[u8], meta: &[u8]) -> ApiResult<bool> {
        let result = sqlx::query(
            "UPDATE pairing_channels SET new_device_meta = $3 WHERE id = $1 AND secret_hash = $2 AND expires_at > now()",
        )
        .bind(id)
        .bind(secret_hash)
        .bind(meta)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn poll_pairing(&self, id: &str, secret_hash: &[u8]) -> ApiResult<Option<PairingView>> {
        let mut tx = self.pool.begin().await?;
        let row: Option<ChannelRow> = sqlx::query_as(
            "SELECT existing_public_key, sealed, account_id, device_id FROM pairing_channels
             WHERE id = $1 AND secret_hash = $2 AND expires_at > now() FOR UPDATE",
        )
        .bind(id)
        .bind(secret_hash)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((existing_public_key, sealed, account_id, device_id)) = row else {
            return Ok(None);
        };

        let mut view = PairingView {
            existing_public_key,
            ..Default::default()
        };
        if let (Some(sealed), Some(account_id), Some(device_id)) = (sealed, account_id, device_id) {
            let keys = account_keys(&mut *tx, account_id).await?;
            view.session = Some(PairedSession {
                account_id: account_id.to_string(),
                device_id: device_id.to_string(),
                wrapped_ak: keys.wrapped_ak.clone(),
            });
            view.keys = Some(keys);
            view.sealed = Some(sealed);
            // Hand the result out exactly once.
            sqlx::query("DELETE FROM pairing_channels WHERE id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(Some(view))
    }

    async fn join_pairing(
        &self,
        id: &str,
        account_id: Uuid,
        device_id: Uuid,
        public_key: &[u8],
    ) -> ApiResult<PairingJoined> {
        let joined: Option<(Vec<u8>, Option<Vec<u8>>)> = sqlx::query_as(
            "UPDATE pairing_channels SET account_id = $2, joined_by = $3, existing_public_key = $4
             WHERE id = $1 AND expires_at > now() AND account_id IS NULL
             RETURNING new_public_key, new_device_meta",
        )
        .bind(id)
        .bind(account_id)
        .bind(device_id)
        .bind(public_key)
        .fetch_optional(&self.pool)
        .await?;
        let Some((new_public_key, new_device_meta)) = joined else {
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pairing_channels WHERE id = $1 AND expires_at > now())",
            )
            .bind(id)
            .fetch_one(&self.pool)
            .await?;
            return Err(if exists {
                ApiError::Conflict(
                    "already_joined",
                    "another device already joined this pairing".into(),
                )
            } else {
                ApiError::NotFound
            });
        };
        Ok(PairingJoined {
            new_public_key,
            new_device_meta,
        })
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
             WHERE id = $1 AND joined_by = $2 AND sealed IS NULL AND expires_at > now() FOR UPDATE",
        )
        .bind(id)
        .bind(approver)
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
}
