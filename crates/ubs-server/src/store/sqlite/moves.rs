use ubs_proto::PushMessage;
use ubs_store_proto::{Account, AccountExport, Collection, Command, Device, EXPORT_FORMAT, Record};
use uuid::Uuid;

use super::{LimitColumns, SqliteStore, limit_columns, limits_from_columns, limits_to_columns};
use crate::error::{ApiError, ApiResult};
use crate::push::Event;
use crate::routes::now_ms;
use crate::store::{Committed, MoveStore};

/// The `accounts` columns an export carries, besides the limits.
#[derive(sqlx::FromRow)]
struct AccountRow {
    id: Uuid,
    login: String,
    auth_hash: String,
    recovery_auth_hash: String,
    kdf_salt: Vec<u8>,
    kdf_alg: String,
    kdf_m_cost: i64,
    kdf_t_cost: i64,
    kdf_p_cost: i64,
    wrapped_ak: Vec<u8>,
    wrapped_ak_recovery: Vec<u8>,
    last_modified: i64,
    used_bytes: i64,
    sync_epoch: String,
    created_at: i64,
}

impl MoveStore for SqliteStore {
    async fn set_frozen(&self, login: &str, frozen: bool) -> ApiResult<bool> {
        let mut tx = self.write().await?;
        let updated = sqlx::query("UPDATE accounts SET frozen = $2 WHERE login = $1")
            .bind(login)
            .bind(frozen)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(updated.rows_affected() == 1)
    }

    async fn export_account(&self, login: &str) -> ApiResult<Option<AccountExport>> {
        // One read transaction is one snapshot, so the parts agree.
        let mut tx = self.reader.begin().await?;
        let row: Option<AccountRow> = sqlx::query_as(
            "SELECT id, login, auth_hash, recovery_auth_hash, kdf_salt, kdf_alg, kdf_m_cost,
                    kdf_t_cost, kdf_p_cost, wrapped_ak, wrapped_ak_recovery, last_modified, used_bytes,
                    sync_epoch, created_at
             FROM accounts WHERE login = $1",
        )
        .bind(login)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let id = row.id;
        let limits: LimitColumns = sqlx::query_as(concat!(
            "SELECT ",
            limit_columns!(),
            " FROM accounts WHERE id = $1"
        ))
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        // Files waiting for a device stay behind (the target finds them gone and drops them),
        // so neither does the storage they were charged travel.
        let blob_costs: i64 =
            sqlx::query_scalar("SELECT coalesce(sum(cost), 0) FROM blobs WHERE account_id = $1")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        let account = Account {
            id,
            login: row.login,
            auth_hash: row.auth_hash,
            recovery_auth_hash: row.recovery_auth_hash,
            kdf_salt: row.kdf_salt,
            kdf_alg: row.kdf_alg,
            kdf_m_cost: row.kdf_m_cost,
            kdf_t_cost: row.kdf_t_cost,
            kdf_p_cost: row.kdf_p_cost,
            wrapped_ak: row.wrapped_ak,
            wrapped_ak_recovery: row.wrapped_ak_recovery,
            last_modified: row.last_modified,
            used_bytes: (row.used_bytes - blob_costs).max(0),
            limits: limits_from_columns(limits)?,
            sync_epoch: row.sync_epoch,
            created_at: row.created_at,
        };
        let devices = sqlx::query_as(
            "SELECT id, meta, token_hash, last_seen FROM devices WHERE account_id = $1 ORDER BY id",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .map(|(id, meta, token_hash, last_seen)| Device {
            id,
            meta,
            token_hash,
            last_seen,
        })
        .collect();
        let collections = sqlx::query_as(
            "SELECT name, last_modified, tombstones_purged_until, restored_until
             FROM collections WHERE account_id = $1 ORDER BY name",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .map(
            |(name, last_modified, tombstones_purged_until, restored_until)| Collection {
                name,
                last_modified,
                tombstones_purged_until,
                restored_until,
            },
        )
        .collect();
        let records = sqlx::query_as(
            "SELECT collection, id, modified, schema, deleted, payload, ttl_expires
             FROM records WHERE account_id = $1 ORDER BY collection, modified, id",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .map(
            |(collection, id, modified, schema, deleted, payload, ttl_expires)| Record {
                collection,
                id,
                modified,
                schema,
                deleted,
                payload,
                ttl_expires,
            },
        )
        .collect();
        let commands = sqlx::query_as(
            "SELECT id, target_device, sender_device, payload, created_at, expires_at
             FROM commands WHERE account_id = $1 ORDER BY created_at, id",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .map(
            |(id, target_device, sender_device, payload, created_at, expires_at)| Command {
                id,
                target_device,
                sender_device,
                payload,
                created_at,
                expires_at,
            },
        )
        .collect();
        tx.commit().await?;
        Ok(Some(AccountExport {
            format: EXPORT_FORMAT,
            account,
            devices,
            collections,
            records,
            commands,
        }))
    }

    async fn import_account(&self, export: &AccountExport) -> ApiResult<()> {
        if export.format != EXPORT_FORMAT {
            return Err(ApiError::bad_request(format!(
                "unknown export format {}",
                export.format
            )));
        }
        let a = &export.account;
        let (quota, denied, retention, max_file) = limits_to_columns(&a.limits);
        let mut tx = self.write().await?;
        let taken: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM accounts WHERE id = $1 OR login = $2)",
        )
        .bind(a.id)
        .bind(&a.login)
        .fetch_one(&mut *tx)
        .await?;
        if taken {
            return Err(ApiError::Conflict(
                "account_exists",
                "an account with this ID or login is already here".into(),
            ));
        }
        // It arrives frozen, like the copy it came from: unfreeze it once
        // requests come here instead.
        sqlx::query(
            "INSERT INTO accounts (id, login, auth_hash, recovery_auth_hash, kdf_salt, kdf_alg,
                                   kdf_m_cost, kdf_t_cost, kdf_p_cost, wrapped_ak, wrapped_ak_recovery,
                                   last_modified, used_bytes, quota_bytes, denied_collections,
                                   retention_days, max_file_bytes, sync_epoch, frozen, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, 1,
                     $19)",
        )
        .bind(a.id)
        .bind(&a.login)
        .bind(&a.auth_hash)
        .bind(&a.recovery_auth_hash)
        .bind(&a.kdf_salt)
        .bind(&a.kdf_alg)
        .bind(a.kdf_m_cost)
        .bind(a.kdf_t_cost)
        .bind(a.kdf_p_cost)
        .bind(&a.wrapped_ak)
        .bind(&a.wrapped_ak_recovery)
        .bind(a.last_modified)
        .bind(a.used_bytes)
        .bind(quota)
        .bind(denied)
        .bind(retention)
        .bind(max_file)
        .bind(&a.sync_epoch)
        .bind(a.created_at)
        .execute(&mut *tx)
        .await?;
        for d in &export.devices {
            // An account that comes back to a cell it left is no longer "moved" here.
            sqlx::query("DELETE FROM moved_tokens WHERE token_hash = $1")
                .bind(&d.token_hash)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "INSERT INTO devices (id, account_id, meta, token_hash, last_seen)
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(d.id)
            .bind(a.id)
            .bind(&d.meta)
            .bind(&d.token_hash)
            .bind(d.last_seen)
            .execute(&mut *tx)
            .await
            .map_err(taken_elsewhere)?;
        }
        for c in &export.collections {
            sqlx::query(
                "INSERT INTO collections (account_id, name, last_modified, tombstones_purged_until, restored_until)
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(a.id)
            .bind(&c.name)
            .bind(c.last_modified)
            .bind(c.tombstones_purged_until)
            .bind(c.restored_until)
            .execute(&mut *tx)
            .await?;
        }
        for r in &export.records {
            sqlx::query(
                "INSERT INTO records (account_id, collection, id, modified, schema, deleted, payload, ttl_expires)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
            )
            .bind(a.id)
            .bind(&r.collection)
            .bind(&r.id)
            .bind(r.modified)
            .bind(r.schema)
            .bind(r.deleted)
            .bind(&r.payload)
            .bind(r.ttl_expires)
            .execute(&mut *tx)
            .await?;
        }
        for c in &export.commands {
            sqlx::query(
                "INSERT INTO commands (id, account_id, target_device, sender_device, payload, created_at, expires_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
            )
            .bind(c.id)
            .bind(a.id)
            .bind(c.target_device)
            .bind(c.sender_device)
            .bind(&c.payload)
            .bind(c.created_at)
            .bind(c.expires_at)
            .execute(&mut *tx)
            .await
            .map_err(taken_elsewhere)?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn mark_moved(&self, login: &str, cell: &str) -> ApiResult<Committed<bool>> {
        let mut tx = self.write().await?;
        let found: Option<(Uuid, bool)> =
            sqlx::query_as("SELECT id, frozen FROM accounts WHERE login = $1")
                .bind(login)
                .fetch_optional(&mut *tx)
                .await?;
        let Some((account_id, frozen)) = found else {
            return Ok(Committed {
                value: false,
                events: vec![],
            });
        };
        // Unfrozen, the account may have taken writes the copy doesn't have.
        if !frozen {
            return Err(ApiError::Conflict(
                "not_frozen",
                "freeze the account before copying it, then mark it moved".into(),
            ));
        }
        sqlx::query(
            "INSERT INTO moved_tokens (token_hash, cell, moved_at)
             SELECT token_hash, $2, $3 FROM devices WHERE account_id = $1
             ON CONFLICT (token_hash) DO UPDATE SET cell = excluded.cell, moved_at = excluded.moved_at",
        )
        .bind(account_id)
        .bind(cell)
        .bind(now_ms())
        .execute(&mut *tx)
        .await?;
        // Devices, commands, collections and (through collections) records cascade.
        sqlx::query("DELETE FROM accounts WHERE id = $1")
            .bind(account_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        // Files in transit don't move with the account.
        self.forget_blob_files().await;
        // Sends open push channels to the new cell straight away.
        Ok(Committed {
            value: true,
            events: vec![Event::to_account(
                account_id,
                PushMessage::AccountMoved { cell: cell.into() },
            )],
        })
    }
}

/// A device or command ID that another account here already uses: astronomically
/// unlikely for random IDs, but the import must not half-succeed.
fn taken_elsewhere(e: sqlx::Error) -> ApiError {
    match &e {
        sqlx::Error::Database(db) if db.is_unique_violation() => ApiError::Conflict(
            "account_exists",
            "a device or command in this account is already here".into(),
        ),
        _ => e.into(),
    }
}
