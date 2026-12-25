use ubs_proto::{AccountKeys, KdfParams, NewPassphrase, PushMessage};
use ubs_store_proto::StoreError;
use uuid::Uuid;

use super::devices::{forget_device, insert_device};
use super::{SqliteStore, limit_columns, limits_from_columns};
use crate::error::{ApiError, ApiResult};
use crate::push::Event;
use crate::routes::now_ms;
use crate::store::{AccountStore, Committed, DefaultLimits, LoginRow, NewAccount, RecoveryRow};

/// Whether an invite code is unused and unexpired. `signup` runs the same statement inside its write transaction, so a concurrent signup
/// with the same code finds it used.
const INVITE_IS_OPEN: &str = "SELECT EXISTS (SELECT 1 FROM invites WHERE code_hash = $1 AND used_at IS NULL AND expires_at > $2)";

impl AccountStore for SqliteStore {
    async fn prelogin(&self, login: &str) -> ApiResult<Option<(Vec<u8>, KdfParams)>> {
        let row: Option<(Vec<u8>, String, i32, i32, i32)> = sqlx::query_as(
            "SELECT kdf_salt, kdf_alg, kdf_m_cost, kdf_t_cost, kdf_p_cost FROM accounts WHERE login = $1",
        )
        .bind(login)
        .fetch_optional(&self.reader)
        .await?;
        Ok(row.map(|(salt, alg, m, t, p)| {
            (
                salt,
                KdfParams {
                    alg,
                    m_cost: m as u32,
                    t_cost: t as u32,
                    p_cost: p as u32,
                },
            )
        }))
    }

    async fn invite_is_open(&self, code_hash: &[u8]) -> ApiResult<bool> {
        Ok(sqlx::query_scalar(INVITE_IS_OPEN)
            .bind(code_hash)
            .bind(now_ms())
            .fetch_one(&self.reader)
            .await?)
    }

    async fn signup(
        &self,
        account: NewAccount<'_>,
        invite: Option<&[u8]>,
        token_hash: &[u8],
    ) -> ApiResult<Uuid> {
        let now = now_ms();
        let mut tx = self.write().await?;
        if let Some(hash) = invite {
            // Checked inside the write: a concurrent signup with the same code
            // runs after this one commits, and finds it used.
            let open: bool = sqlx::query_scalar(INVITE_IS_OPEN)
                .bind(hash)
                .bind(now)
                .fetch_one(&mut *tx)
                .await?;
            if !open {
                return Err(ApiError::Store(StoreError::InvalidInvite));
            }
        }
        let inserted = sqlx::query(
            "INSERT INTO accounts (id, login, auth_hash, kdf_salt, kdf_alg, kdf_m_cost, kdf_t_cost, kdf_p_cost,
                                   wrapped_ak, wrapped_ak_recovery, recovery_auth_hash, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) ON CONFLICT (login) DO NOTHING",
        )
        .bind(account.id)
        .bind(account.login)
        .bind(account.auth_hash)
        .bind(account.salt)
        .bind(&account.kdf.alg)
        .bind(account.kdf.m_cost as i32)
        .bind(account.kdf.t_cost as i32)
        .bind(account.kdf.p_cost as i32)
        .bind(account.wrapped_ak)
        .bind(account.wrapped_ak_recovery)
        .bind(account.recovery_auth_hash)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        if inserted.rows_affected() == 0 {
            return Err(ApiError::Conflict(
                "login_taken",
                "an account with this login already exists".into(),
            ));
        }
        if let Some(hash) = invite {
            sqlx::query("UPDATE invites SET used_by = $2, used_at = $3 WHERE code_hash = $1")
                .bind(hash)
                .bind(account.id)
                .bind(now)
                .execute(&mut *tx)
                .await?;
        }
        let device_id =
            insert_device(&mut tx, self.max_devices, account.id, token_hash, now).await?;
        tx.commit().await?;
        Ok(device_id)
    }

    async fn login_lookup(&self, login: &str) -> ApiResult<Option<LoginRow>> {
        let row: Option<(Uuid, String, Vec<u8>)> =
            sqlx::query_as("SELECT id, auth_hash, wrapped_ak FROM accounts WHERE login = $1")
                .bind(login)
                .fetch_optional(&self.reader)
                .await?;
        Ok(row.map(|(account_id, auth_hash, wrapped_ak)| LoginRow {
            account_id,
            auth_hash,
            wrapped_ak,
        }))
    }

    async fn login_add_device(
        &self,
        account_id: Uuid,
        verified_hash: &str,
        token_hash: &[u8],
    ) -> ApiResult<Uuid> {
        let mut tx = self.write_account(account_id).await?;
        // The hash was checked outside the write. If a passphrase change or
        // recovery committed since, this login used the old passphrase: refuse
        // it rather than add a device that outlives the revocation, holding the
        // old key.
        let current: Option<String> =
            sqlx::query_scalar("SELECT auth_hash FROM accounts WHERE id = $1")
                .bind(account_id)
                .fetch_optional(&mut *tx)
                .await?;
        if current.as_deref() != Some(verified_hash) {
            return Err(ApiError::Store(StoreError::InvalidCredentials));
        }
        let device_id =
            insert_device(&mut tx, self.max_devices, account_id, token_hash, now_ms()).await?;
        tx.commit().await?;
        Ok(device_id)
    }

    async fn delete_account(
        &self,
        account_id: Uuid,
        device_id: Uuid,
        verified_hash: &str,
    ) -> ApiResult<Committed<()>> {
        let mut tx = self.write_account(account_id).await?;
        verify_device_and_hash(&mut tx, account_id, device_id, verified_hash).await?;
        // Devices, commands, collections and (through collections) records cascade.
        sqlx::query("DELETE FROM accounts WHERE id = $1")
            .bind(account_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        self.forget_blob_files().await;
        Ok(Committed {
            value: (),
            events: vec![Event::to_account(account_id, PushMessage::DeviceRevoked)],
        })
    }

    async fn account_keys(&self, account_id: Uuid) -> ApiResult<AccountKeys> {
        account_keys(&self.reader, account_id).await
    }

    async fn usage(&self, account_id: Uuid) -> ApiResult<(i64, DefaultLimits)> {
        #[derive(sqlx::FromRow)]
        struct Usage {
            used_bytes: i64,
            quota_bytes: Option<i64>,
            denied_collections: Option<String>,
            retention_days: Option<i64>,
            max_file_bytes: Option<i64>,
        }
        let row: Usage = sqlx::query_as(concat!(
            "SELECT used_bytes, ",
            limit_columns!(),
            " FROM accounts WHERE id = $1"
        ))
        .bind(account_id)
        .fetch_one(&self.reader)
        .await?;
        let limits = limits_from_columns((
            row.quota_bytes,
            row.denied_collections,
            row.retention_days,
            row.max_file_bytes,
        ))?;
        let defaults = &self.defaults;
        Ok((
            row.used_bytes,
            DefaultLimits {
                quota_bytes: limits.quota_bytes(defaults),
                denied_collections: limits.denied_collections(defaults).to_vec(),
                retention_days: limits.retention_days(defaults),
                max_file_bytes: limits.max_file_bytes(defaults),
            },
        ))
    }

    async fn auth_hash(&self, account_id: Uuid) -> ApiResult<String> {
        Ok(
            sqlx::query_scalar("SELECT auth_hash FROM accounts WHERE id = $1")
                .bind(account_id)
                .fetch_one(&self.reader)
                .await?,
        )
    }

    async fn change_passphrase(
        &self,
        account_id: Uuid,
        verified_hash: &str,
        auth_hash: &str,
        new: &NewPassphrase,
        current: Uuid,
        revoke_others: bool,
    ) -> ApiResult<Committed<()>> {
        let mut tx = self.write_account(account_id).await?;
        verify_device_and_hash(&mut tx, account_id, current, verified_hash).await?;
        set_passphrase(&mut tx, account_id, auth_hash, new).await?;
        let mut events = Vec::new();
        if revoke_others {
            revoke_devices(&mut tx, &mut events, account_id, Some(current)).await?;
        }
        tx.commit().await?;
        if revoke_others {
            self.forget_blob_files().await;
        }
        Ok(Committed { value: (), events })
    }

    async fn recovery_lookup(&self, login: &str) -> ApiResult<Option<RecoveryRow>> {
        let row: Option<(Uuid, String, Vec<u8>)> = sqlx::query_as(
            "SELECT id, recovery_auth_hash, wrapped_ak_recovery FROM accounts WHERE login = $1",
        )
        .bind(login)
        .fetch_optional(&self.reader)
        .await?;
        Ok(row.map(
            |(account_id, recovery_auth_hash, wrapped_ak_recovery)| RecoveryRow {
                account_id,
                recovery_auth_hash,
                wrapped_ak_recovery,
            },
        ))
    }

    async fn recover(
        &self,
        account_id: Uuid,
        auth_hash: &str,
        new: &NewPassphrase,
        token_hash: &[u8],
    ) -> ApiResult<Committed<Uuid>> {
        let mut tx = self.write_account(account_id).await?;
        set_passphrase(&mut tx, account_id, auth_hash, new).await?;
        let mut events = Vec::new();
        revoke_devices(&mut tx, &mut events, account_id, None).await?;
        let device_id =
            insert_device(&mut tx, self.max_devices, account_id, token_hash, now_ms()).await?;
        tx.commit().await?;
        self.forget_blob_files().await;
        Ok(Committed {
            value: device_id,
            events,
        })
    }
}

/// Checks inside a write transaction that the calling device still exists and the
/// passphrase hash verified outside the lock has not changed (e.g. via recovery).
async fn verify_device_and_hash(
    conn: &mut sqlx::SqliteConnection,
    account_id: Uuid,
    device_id: Uuid,
    verified_hash: &str,
) -> ApiResult<()> {
    let device_ok: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM devices WHERE id = $1 AND account_id = $2)",
    )
    .bind(device_id)
    .bind(account_id)
    .fetch_one(&mut *conn)
    .await?;
    if !device_ok {
        return Err(ApiError::Store(StoreError::Unauthorized));
    }
    let current: Option<String> =
        sqlx::query_scalar("SELECT auth_hash FROM accounts WHERE id = $1")
            .bind(account_id)
            .fetch_optional(&mut *conn)
            .await?;
    if current.as_deref() != Some(verified_hash) {
        return Err(ApiError::Store(StoreError::InvalidCredentials));
    }
    Ok(())
}

pub(super) async fn account_keys(
    db: impl sqlx::SqliteExecutor<'_>,
    account_id: Uuid,
) -> ApiResult<AccountKeys> {
    let (login, salt, alg, m, t, p, wrapped_ak): (String, Vec<u8>, String, i32, i32, i32, Vec<u8>) =
        sqlx::query_as(
            "SELECT login, kdf_salt, kdf_alg, kdf_m_cost, kdf_t_cost, kdf_p_cost, wrapped_ak
             FROM accounts WHERE id = $1",
        )
        .bind(account_id)
        .fetch_one(db)
        .await?;
    Ok(AccountKeys {
        login,
        salt,
        kdf: KdfParams {
            alg,
            m_cost: m as u32,
            t_cost: t as u32,
            p_cost: p as u32,
        },
        wrapped_ak,
    })
}

async fn set_passphrase(
    conn: &mut sqlx::SqliteConnection,
    account_id: Uuid,
    auth_hash: &str,
    new: &NewPassphrase,
) -> ApiResult<()> {
    sqlx::query(
        "UPDATE accounts SET auth_hash = $2, kdf_salt = $3, kdf_alg = $4, kdf_m_cost = $5, kdf_t_cost = $6,
                             kdf_p_cost = $7, wrapped_ak = $8
         WHERE id = $1",
    )
    .bind(account_id)
    .bind(auth_hash)
    .bind(&new.salt)
    .bind(&new.kdf.alg)
    .bind(new.kdf.m_cost as i32)
    .bind(new.kdf.t_cost as i32)
    .bind(new.kdf.p_cost as i32)
    .bind(&new.wrapped_ak)
    .execute(conn)
    .await?;
    Ok(())
}

/// Revokes every device of the account except `keep`, disconnecting their push channels.
async fn revoke_devices(
    conn: &mut sqlx::SqliteConnection,
    events: &mut Vec<Event>,
    account_id: Uuid,
    keep: Option<Uuid>,
) -> ApiResult<()> {
    let revoked: Vec<Uuid> = sqlx::query_scalar(
        "DELETE FROM devices WHERE account_id = $1 AND id IS NOT $2 RETURNING id",
    )
    .bind(account_id)
    .bind(keep)
    .fetch_all(&mut *conn)
    .await?;
    for device in revoked {
        forget_device(&mut *conn, account_id, device).await?;
        events.push(Event {
            account: account_id,
            target: Some(device),
            exclude: None,
            message: PushMessage::DeviceRevoked,
            detail: None,
        });
    }
    Ok(())
}
