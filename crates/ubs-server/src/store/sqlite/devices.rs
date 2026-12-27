use ubs_proto::{Device, PushMessage};
use ubs_store_proto::StoreError;
use uuid::Uuid;

use super::SqliteStore;
use crate::auth::DeviceAuth;
use crate::error::{ApiError, ApiResult};
use crate::push::Event;
use crate::routes::now_ms;
use crate::store::{Committed, DeviceStore};

/// How old `last_seen` gets before a request refreshes it.
const LAST_SEEN_STALE_MS: i64 = 5 * 60 * 1000;

/// Deletes what a revoked device leaves behind: the commands it queued for other
/// devices (whoever held a stolen token could otherwise leave links behind), the
/// files it sent or was sent, and its open tabs snapshot, freeing the storage they
/// counted for. Devices read the tabs collection in full each time, so the snapshot
/// needs no tombstone.
pub(super) async fn forget_device(
    conn: &mut sqlx::SqliteConnection,
    account_id: Uuid,
    device_id: Uuid,
) -> ApiResult<()> {
    sqlx::query("DELETE FROM commands WHERE account_id = $1 AND sender_device = $2")
        .bind(account_id)
        .bind(device_id)
        .execute(&mut *conn)
        .await?;
    let blob_costs: Vec<i64> = sqlx::query_scalar(
        "DELETE FROM blobs WHERE account_id = $1 AND (sender_device = $2 OR target_device = $2)
         RETURNING cost",
    )
    .bind(account_id)
    .bind(device_id)
    .fetch_all(&mut *conn)
    .await?;
    super::refund(conn, account_id, blob_costs.iter().sum()).await?;
    // `<device>` and `<device>.<n>`; '/' is the character after '.'.
    let freed: Vec<i64> = sqlx::query_scalar(
        "DELETE FROM records WHERE account_id = $1 AND collection = 'tabs'
           AND (id = $2 OR (id > $2 || '.' AND id < $2 || '/'))
         RETURNING length(payload) + $3",
    )
    .bind(account_id)
    .bind(device_id.to_string())
    .bind(crate::RECORD_OVERHEAD_BYTES)
    .fetch_all(&mut *conn)
    .await?;
    super::refund(conn, account_id, freed.iter().sum()).await
}

/// Registers a device under a known token hash. The device starts unnamed; it
/// sets its own name later.
pub(super) async fn insert_device(
    tx: &mut sqlx::SqliteConnection,
    max_devices: i64,
    account_id: Uuid,
    token_hash: &[u8],
    now: i64,
) -> ApiResult<Uuid> {
    let devices: i64 = sqlx::query_scalar("SELECT count(*) FROM devices WHERE account_id = $1")
        .bind(account_id)
        .fetch_one(&mut *tx)
        .await?;
    if devices >= max_devices {
        return Err(ApiError::Conflict(
            "too_many_devices",
            "this account has too many devices; remove some first".into(),
        ));
    }
    // Random, not time-ordered: a UUIDv7 would put the creation time in the ID.
    let device_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO devices (id, account_id, token_hash, last_seen) VALUES ($1, $2, $3, $4)",
    )
    .bind(device_id)
    .bind(account_id)
    .bind(token_hash)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(|e| match e {
        sqlx::Error::Database(db) if db.is_unique_violation() => {
            ApiError::Conflict("token_in_use", "this device token is already in use".into())
        }
        e => e.into(),
    })?;
    Ok(device_id)
}

impl DeviceStore for SqliteStore {
    async fn authenticate(&self, token_hash: &[u8]) -> ApiResult<DeviceAuth> {
        let now = now_ms();
        let found: Option<(Uuid, Uuid, i64)> =
            sqlx::query_as("SELECT id, account_id, last_seen FROM devices WHERE token_hash = $1")
                .bind(token_hash)
                .fetch_optional(&self.reader)
                .await?;
        let Some((device_id, account_id, last_seen)) = found else {
            return Err(match self.moved_to(token_hash).await? {
                Some(cell) => ApiError::Store(StoreError::AccountMoved(cell)),
                None => ApiError::Store(StoreError::Unauthorized),
            });
        };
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
        caller: Uuid,
        device_id: Uuid,
        meta: &[u8],
    ) -> ApiResult<bool> {
        let mut tx = self.write_device(account_id, caller).await?;
        let result = sqlx::query("UPDATE devices SET meta = $1 WHERE id = $2 AND account_id = $3")
            .bind(meta)
            .bind(device_id)
            .bind(account_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(result.rows_affected() > 0)
    }

    async fn revoke_device(&self, account_id: Uuid, device_id: Uuid) -> ApiResult<Committed<()>> {
        let mut tx = self.write_account(account_id).await?;
        let result = sqlx::query("DELETE FROM devices WHERE id = $1 AND account_id = $2")
            .bind(device_id)
            .bind(account_id)
            .execute(&mut *tx)
            .await?;
        if result.rows_affected() == 0 {
            return Err(ApiError::Store(StoreError::NotFound));
        }
        forget_device(&mut tx, account_id, device_id).await?;
        tx.commit().await?;
        self.forget_blob_files().await;
        // Disconnects the revoked device's push channel right away.
        Ok(Committed {
            value: (),
            events: vec![Event {
                account: account_id,
                target: Some(device_id),
                exclude: None,
                message: PushMessage::DeviceRevoked,
                detail: None,
            }],
        })
    }

    async fn moved_to(&self, token_hash: &[u8]) -> ApiResult<Option<String>> {
        Ok(
            sqlx::query_scalar("SELECT cell FROM moved_tokens WHERE token_hash = $1")
                .bind(token_hash)
                .fetch_optional(&self.reader)
                .await?,
        )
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
