use sha2::{Digest, Sha256};
use ubs_proto::{PairedSession, PairingJoined, PairingResult, PairingStatus, PushMessage};
use ubs_store_proto::StoreError;
use uuid::Uuid;

use super::SqliteStore;
use super::accounts::account_keys;
use super::devices::{forget_device, insert_device};
use crate::error::{ApiError, ApiResult};
use crate::push::Event;
use crate::routes::now_ms;
use crate::store::{Committed, PairingStore};

/// The joining device's key commitment, public key and sealed details, as far as it has got.
type JoinerRow = (Option<Vec<u8>>, Option<Vec<u8>>, Option<Vec<u8>>);

impl PairingStore for SqliteStore {
    async fn offer_pairing(
        &self,
        id: &str,
        account_id: Uuid,
        device_id: Uuid,
        join_hash: &[u8],
        meta: &[u8],
        ttl_secs: i64,
    ) -> ApiResult<i64> {
        let expires_at = now_ms() + ttl_secs * 1000;
        // A device added while the account is copied to another cell would be lost.
        let mut tx = self.write_device(account_id, device_id).await?;
        sqlx::query(
            "INSERT INTO pairing_channels
                 (id, account_id, created_by, join_hash, existing_meta, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(id)
        .bind(account_id)
        .bind(device_id)
        .bind(join_hash)
        .bind(meta)
        .bind(expires_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(expires_at)
    }

    async fn join_pairing(
        &self,
        id: &str,
        join_hash: &[u8],
        public_key_hash: &[u8],
        token_hash: &[u8],
        meta: &[u8],
    ) -> ApiResult<PairingJoined> {
        let now = now_ms();
        let mut tx = self.write().await?;
        // Check channel + join_hash before checking token_in_use so unauthenticated callers
        // cannot probe whether an arbitrary token hash is registered.
        let channel: Option<(Vec<u8>, bool)> = sqlx::query_as(
            "SELECT existing_meta, new_public_key_hash IS NOT NULL FROM pairing_channels
             WHERE id = $1 AND join_hash = $2 AND expires_at > $3",
        )
        .bind(id)
        .bind(join_hash)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((existing_meta, already_joined)) = channel else {
            return Err(ApiError::Store(StoreError::NotFound));
        };
        if already_joined {
            return Err(ApiError::Conflict(
                "already_joined",
                "another device already joined this pairing".into(),
            ));
        }
        let in_use: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM devices WHERE token_hash = $1)")
                .bind(token_hash)
                .fetch_one(&mut *tx)
                .await?;
        if in_use {
            return Err(ApiError::Conflict(
                "token_in_use",
                "this device token is already in use".into(),
            ));
        }
        sqlx::query(
            "UPDATE pairing_channels SET new_public_key_hash = $2, token_hash = $3, new_meta = $4
             WHERE id = $1",
        )
        .bind(id)
        .bind(public_key_hash)
        .bind(token_hash)
        .bind(meta)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(PairingJoined { existing_meta })
    }

    // Respond and reveal are idempotent: a retry after a lost response must not end the pairing.
    async fn respond_pairing(
        &self,
        id: &str,
        device_id: Uuid,
        public_key: &[u8],
    ) -> ApiResult<bool> {
        let result = sqlx::query(
            "UPDATE pairing_channels SET existing_public_key = $3
             WHERE id = $1 AND created_by = $2
               AND (existing_public_key IS NULL OR existing_public_key = $3)
               AND new_public_key_hash IS NOT NULL AND expires_at > $4",
        )
        .bind(id)
        .bind(device_id)
        .bind(public_key)
        .bind(now_ms())
        .execute(&self.writer)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn reveal_pairing(
        &self,
        id: &str,
        token_hash: &[u8],
        public_key: &[u8],
    ) -> ApiResult<bool> {
        let committed: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT new_public_key_hash FROM pairing_channels
             WHERE id = $1 AND token_hash = $2
               AND existing_public_key IS NOT NULL AND expires_at > $3",
        )
        .bind(id)
        .bind(token_hash)
        .bind(now_ms())
        .fetch_optional(&self.reader)
        .await?
        .flatten();
        if committed.as_deref() != Some(Sha256::digest(public_key).as_slice()) {
            return Ok(false);
        }
        let result = sqlx::query(
            "UPDATE pairing_channels SET new_public_key = $3
             WHERE id = $1 AND token_hash = $2",
        )
        .bind(id)
        .bind(token_hash)
        .bind(public_key)
        .execute(&self.writer)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn pairing_status(&self, id: &str, device_id: Uuid) -> ApiResult<Option<PairingStatus>> {
        let row: Option<JoinerRow> = sqlx::query_as(
            "SELECT new_public_key_hash, new_public_key, new_meta FROM pairing_channels
             WHERE id = $1 AND created_by = $2 AND expires_at > $3",
        )
        .bind(id)
        .bind(device_id)
        .bind(now_ms())
        .fetch_optional(&self.reader)
        .await?;
        Ok(row.map(
            |(new_public_key_hash, new_public_key, new_meta)| PairingStatus {
                new_public_key_hash,
                new_public_key,
                new_meta,
            },
        ))
    }

    async fn complete_pairing(
        &self,
        id: &str,
        account_id: Uuid,
        approver: Uuid,
        sealed: &[u8],
        replaces: Option<Uuid>,
    ) -> ApiResult<Committed<()>> {
        let now = now_ms();
        let mut tx = self.write_account(account_id).await?;
        // Inside the write, a device that revocation or recovery removed no
        // longer exists, so it can't approve a new one.
        let found: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM devices WHERE id = $1 AND account_id = $2)",
        )
        .bind(approver)
        .bind(account_id)
        .fetch_one(&mut *tx)
        .await?;
        if !found {
            return Err(ApiError::Store(StoreError::Unauthorized));
        }
        let row: Option<(Vec<u8>,)> = sqlx::query_as(
            "SELECT token_hash FROM pairing_channels
             WHERE id = $1 AND created_by = $2 AND account_id = $3 AND new_public_key IS NOT NULL
               AND sealed IS NULL AND expires_at > $4",
        )
        .bind(id)
        .bind(approver)
        .bind(account_id)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let (token_hash,) = row.ok_or(ApiError::Store(StoreError::NotFound))?;
        // The browser being set up again goes first, so its place is free for the new device.
        let mut events = Vec::new();
        if let Some(old) = replaces {
            let gone = sqlx::query("DELETE FROM devices WHERE id = $1 AND account_id = $2")
                .bind(old)
                .bind(account_id)
                .execute(&mut *tx)
                .await?;
            if gone.rows_affected() == 0 {
                return Err(ApiError::Store(StoreError::NotFound));
            }
            forget_device(&mut tx, account_id, old).await?;
            events.push(Event {
                account: account_id,
                target: Some(old),
                exclude: None,
                message: PushMessage::DeviceRevoked,
                detail: None,
            });
        }
        // The device is registered under the hash the new device sent; the server never holds its token.
        let device_id =
            insert_device(&mut tx, self.max_devices, account_id, &token_hash, now).await?;
        sqlx::query("UPDATE pairing_channels SET sealed = $2, device_id = $3 WHERE id = $1")
            .bind(id)
            .bind(sealed)
            .bind(device_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        if replaces.is_some() {
            self.forget_blob_files().await;
        }
        Ok(Committed { value: (), events })
    }

    async fn cancel_pairing(&self, id: &str, device_id: Uuid) -> ApiResult<bool> {
        // Once approved the new device is registered; it is removed like any other device.
        let result = sqlx::query(
            "DELETE FROM pairing_channels WHERE id = $1 AND created_by = $2 AND sealed IS NULL",
        )
        .bind(id)
        .bind(device_id)
        .execute(&self.writer)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn pairing_result(
        &self,
        id: &str,
        token_hash: &[u8],
    ) -> ApiResult<Option<PairingResult>> {
        // The new device polls this until approval, so it reads without the
        // write lock until there is something to hand out.
        let approved: Option<(bool, Option<Vec<u8>>)> = sqlx::query_as(
            "SELECT sealed IS NOT NULL, existing_public_key FROM pairing_channels
             WHERE id = $1 AND token_hash = $2 AND expires_at > $3",
        )
        .bind(id)
        .bind(token_hash)
        .bind(now_ms())
        .fetch_optional(&self.reader)
        .await?;
        match approved {
            None => return Ok(None),
            Some((false, existing_public_key)) => {
                return Ok(Some(PairingResult {
                    existing_public_key,
                    ..PairingResult::default()
                }));
            }
            Some((true, _)) => {}
        }
        let mut tx = self.write().await?;
        // Hand the result out exactly once: a second poll finds the channel gone.
        let taken: Option<(Vec<u8>, Uuid, Uuid)> = sqlx::query_as(
            "DELETE FROM pairing_channels WHERE id = $1 AND token_hash = $2 AND sealed IS NOT NULL
             RETURNING sealed, account_id, device_id",
        )
        .bind(id)
        .bind(token_hash)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((sealed, account_id, device_id)) = taken else {
            return Ok(None);
        };
        let keys = account_keys(&mut *tx, account_id).await?;
        tx.commit().await?;
        Ok(Some(PairingResult {
            session: Some(PairedSession {
                account_id: account_id.to_string(),
                device_id: device_id.to_string(),
                wrapped_ak: keys.wrapped_ak.clone(),
            }),
            keys: Some(keys),
            sealed: Some(sealed),
            existing_public_key: None,
        }))
    }
}
