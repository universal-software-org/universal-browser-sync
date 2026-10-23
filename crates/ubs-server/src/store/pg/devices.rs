use ubs_proto::{Device, PushMessage};
use uuid::Uuid;

use super::{PgStore, emit, lock_account};
use crate::auth::DeviceAuth;
use crate::error::{ApiError, ApiResult};
use crate::push::Event;
use crate::store::{Committed, DeviceStore};

impl DeviceStore for PgStore {
    async fn authenticate(&self, token_hash: &[u8]) -> ApiResult<DeviceAuth> {
        let (device_id, account_id, stale): (Uuid, Uuid, bool) = sqlx::query_as(
            "SELECT id, account_id, last_seen < now() - interval '5 minutes' FROM devices WHERE token_hash = $1",
        )
        .bind(token_hash)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(ApiError::Unauthorized)?;
        // Only write last_seen occasionally so reads stay read-only.
        if stale {
            sqlx::query("UPDATE devices SET last_seen = now() WHERE id = $1")
                .bind(device_id)
                .execute(&self.pool)
                .await?;
        }
        Ok(DeviceAuth {
            account_id,
            device_id,
        })
    }

    async fn list_devices(&self, account_id: Uuid, current: Uuid) -> ApiResult<Vec<Device>> {
        let rows: Vec<(Uuid, Vec<u8>, i64)> = sqlx::query_as(
            "SELECT id, meta, (extract(epoch FROM last_seen) * 1000)::bigint
             FROM devices WHERE account_id = $1 ORDER BY id",
        )
        .bind(account_id)
        .fetch_all(&self.pool)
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
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn revoke_device(&self, account_id: Uuid, device_id: Uuid) -> ApiResult<Committed<()>> {
        let mut tx = self.pool.begin().await?;
        lock_account(&mut tx, account_id).await?;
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
        // Disconnects the revoked device's push channel right away.
        let mut events = Vec::with_capacity(1);
        emit(
            &mut tx,
            &mut events,
            Event {
                account: account_id,
                target: Some(device_id),
                exclude: None,
                message: PushMessage::DeviceRevoked,
            },
        )
        .await?;
        tx.commit().await?;
        Ok(Committed { value: (), events })
    }

    async fn device_exists(&self, device_id: Uuid) -> ApiResult<bool> {
        Ok(
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM devices WHERE id = $1)")
                .bind(device_id)
                .fetch_one(&self.pool)
                .await?,
        )
    }

    async fn token_in_use(&self, token_hash: &[u8]) -> ApiResult<bool> {
        Ok(
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM devices WHERE token_hash = $1)")
                .bind(token_hash)
                .fetch_one(&self.pool)
                .await?,
        )
    }
}
