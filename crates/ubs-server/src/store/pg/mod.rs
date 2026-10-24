//! The Postgres backend.

mod accounts;
mod commands;
mod devices;
mod ops;
mod pairing;
mod records;

use std::time::Duration;

use anyhow::Context;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

use crate::bus;
use crate::error::{ApiError, ApiResult};
use crate::push::Event;
use crate::store::OpsStore;

pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

#[derive(Clone)]
pub struct PgStore {
    pool: PgPool,
}

impl PgStore {
    /// Wraps a pool whose database is already migrated.
    pub fn new(pool: PgPool) -> Self {
        PgStore { pool }
    }

    /// Connects and runs migrations.
    pub async fn connect(url: &str, max_connections: u32) -> anyhow::Result<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(max_connections)
            .acquire_timeout(Duration::from_secs(10))
            .connect(url)
            .await
            .context("connecting to Postgres")?;
        MIGRATOR.run(&pool).await.context("running migrations")?;
        let store = PgStore { pool };
        if store.start_sync_epoch(false).await? {
            tracing::info!("started a new sync epoch: a new database, or one restored from a dump");
        }
        Ok(store)
    }

    /// The underlying pool, for the push listener and for tests.
    #[doc(hidden)]
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }
}

/// Sends `event` with the transaction (see [`bus::pg`]) and records it for the caller.
async fn emit(
    conn: &mut sqlx::PgConnection,
    events: &mut Vec<Event>,
    event: Event,
) -> ApiResult<()> {
    bus::pg::notify(conn, &event).await?;
    events.push(event);
    Ok(())
}

/// Takes the account row lock that serialises device changes, uploads and purges.
///
/// `FOR NO KEY UPDATE` still excludes the other writers, but unlike `FOR UPDATE`
/// it does not conflict with the `FOR KEY SHARE` lock a foreign-key check takes.
/// With `FOR UPDATE`, revoking a device while another device was sending it a
/// command deadlocked: the sender held the device row and needed the account's
/// key-share lock, the revoker held the account and needed the device row.
async fn lock_account(conn: &mut sqlx::PgConnection, account_id: Uuid) -> ApiResult<()> {
    sqlx::query("SELECT 1 FROM accounts WHERE id = $1 FOR NO KEY UPDATE")
        .bind(account_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// Registers a device under a known token hash. The device starts unnamed; it
/// sets its own name later.
async fn insert_device(
    tx: &mut sqlx::PgConnection,
    max_devices: i64,
    account_id: Uuid,
    token_hash: &[u8],
) -> ApiResult<Uuid> {
    // The account lock orders this against revocation and recovery, so a device
    // can't be added after they have swept the account's devices.
    lock_account(tx, account_id).await?;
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
    sqlx::query("INSERT INTO devices (id, account_id, token_hash) VALUES ($1, $2, $3)")
        .bind(device_id)
        .bind(account_id)
        .bind(token_hash)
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
