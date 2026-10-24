use ubs_proto::{Device, PushMessage};
use uuid::Uuid;

use super::SqliteStore;
use crate::auth::DeviceAuth;
use crate::error::{ApiError, ApiResult};
use crate::push::Event;
use crate::routes::now_ms;
use crate::store::{Committed, DeviceStore};

/// How old `last_seen` gets before a request refreshes it.
const LAST_SEEN_STALE_MS: i64 = 5 * 60 * 1000;

impl DeviceStore for SqliteStore {
    async fn authenticate(&self, token_hash: &[u8]) -> ApiResult<DeviceAuth> {
        let now = now_ms();
        let (device_id, account_id, last_seen): (Uuid, Uuid, i64) =
            sqlx::query_as("SELECT id, account_id, last_seen FROM devices WHERE token_hash = $1")
                .bind(token_hash)
                .fetch_optional(&self.reader)
                .await?
                .ok_or(ApiError::Unauthorized)?;
        // Only write last_seen occasionally so reads stay read-only.
        if last_seen < now - LAST_SEEN_STALE_MS {
            sqlx::query("UPDATE devices SET last_seen = $2 WHERE id = $1")
                .bind(device_id)
                .bind(now)
                .execute(&self.writer)
                .await?;
        }
        Ok(DeviceAuth {
            account_id,
            device_id,
        })
    }

    async fn list_devices(&self, account_id: Uuid, current: Uuid) -> ApiResult<Vec<Device>> {
        let rows: Vec<(Uuid, Vec<u8>, i64)> = sqlx::query_as(
            "SELECT id, meta, last_seen FROM devices WHERE account_id = $1 ORDER BY id",
        )
        .bind(account_id)
        .fetch_all(&self.reader)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(id, meta, last_seen)| Device {
                id: id.to_string(),
                meta: (!meta.is_empty()).then_some(meta),
                last_seen,
                current: id == current,
            })
            .collect())
    }

    async fn set_device_meta(
        &self,
        account_id: Uuid,
        device_id: Uuid,
        meta: &[u8],
    ) -> ApiResult<bool> {
        let result = sqlx::query("UPDATE devices SET meta = $1 WHERE id = $2 AND account_id = $3")
            .bind(meta)
            .bind(device_id)
            .bind(account_id)
            .execute(&self.writer)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn revoke_device(&self, account_id: Uuid, device_id: Uuid) -> ApiResult<Committed<()>> {
        let mut tx = self.write().await?;
        let result = sqlx::query("DELETE FROM devices WHERE id = $1 AND account_id = $2")
            .bind(device_id)
            .bind(account_id)
            .execute(&mut *tx)
            .await?;
        if result.rows_affected() == 0 {
            return Err(ApiError::NotFound);
        }
        // Anything it queued for other devices goes with it.
        sqlx::query("DELETE FROM commands WHERE account_id = $1 AND sender_device = $2")
            .bind(account_id)
            .bind(device_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        // Disconnects the revoked device's push channel right away.
        Ok(Committed {
            value: (),
            events: vec![Event {
                account: account_id,
                target: Some(device_id),
                exclude: None,
                message: PushMessage::DeviceRevoked,
            }],
        })
    }

    async fn device_exists(&self, device_id: Uuid) -> ApiResult<bool> {
        Ok(
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM devices WHERE id = $1)")
                .bind(device_id)
                .fetch_one(&self.reader)
                .await?,
        )
    }

    async fn token_in_use(&self, token_hash: &[u8]) -> ApiResult<bool> {
        Ok(
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM devices WHERE token_hash = $1)")
                .bind(token_hash)
                .fetch_one(&self.reader)
                .await?,
        )
    }
}
