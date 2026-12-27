//! The SQLite backend.
//!
//! One writer connection and a pool of read-only ones, on a database in WAL
//! mode: reads never wait for writes, and writes take turns. Taking turns does
//! the job of the row locks a database server would need (the account lock
//! that keeps timestamps monotonic, the device lock that bounds a command
//! queue), so write transactions read, check and write without them.

mod accounts;
mod blob_files;
mod blobs;
mod commands;
mod devices;
mod moves;
mod open;
mod ops;
mod pairing;
mod records;
mod throttle;

pub use open::{files_dir, lock_path, migrator};

/// How many devices an account may have unless [`SqliteStore::set_max_devices`] says otherwise.
pub const DEFAULT_MAX_DEVICES: i64 = 50;

/// What accounts without their own limits get unless [`SqliteStore::set_default_limits`] says otherwise.
pub fn default_account_limits() -> crate::store::DefaultLimits {
    crate::store::DefaultLimits {
        quota_bytes: 2048 * 1024 * 1024,
        denied_collections: vec![],
        retention_days: 90,
        max_file_bytes: 1024 * 1024 * 1024,
    }
}

/// What a device's command queue holds unless [`SqliteStore::set_command_limits`] says otherwise.
pub const DEFAULT_COMMAND_LIMITS: crate::store::CommandLimits = crate::store::CommandLimits {
    max_pending_commands: 200,
    max_pending_command_bytes: 8 * 1024 * 1024,
    command_ttl_secs: 14 * 24 * 3600,
};

/// How long files may take unless [`SqliteStore::set_blob_limits`] says otherwise.
pub const DEFAULT_BLOB_LIMITS: crate::store::BlobLimits = crate::store::BlobLimits {
    upload_ttl_secs: 3600,
    max_upload_secs: 24 * 3600,
    ttl_secs: 7 * 24 * 3600,
};

use std::fs::File;
use std::path::Path;
use std::sync::Arc;
use ubs_store_proto::StoreError;

use sqlx::sqlite::SqlitePool;
use sqlx::{Sqlite, Transaction};
use uuid::Uuid;

use crate::disk::Disk;
use crate::error::{ApiError, ApiResult};
use crate::store::AccountLimits;

#[derive(Clone)]
pub struct SqliteStore {
    writer: SqlitePool,
    reader: SqlitePool,
    /// Kept in memory: `store-serve` is the one process in front of the
    /// database, so every server sharing it counts here. A restart forgets them.
    throttle: Arc<ubs_store_proto::throttle::Throttle>,
    /// Where the chunks of files in transit are kept: `<database>-files`.
    files: blob_files::BlobFiles,
    /// Devices an account may have; the store applies it, so it is not asked on every call.
    max_devices: i64,
    /// A device's queue of commands, set with [`SqliteStore::set_command_limits`].
    commands: crate::store::CommandLimits,
    /// The limits of accounts without their own, set with [`SqliteStore::set_default_limits`].
    defaults: crate::store::DefaultLimits,
    /// How long files take to upload and wait for their device, set with [`SqliteStore::set_blob_limits`].
    blobs: crate::store::BlobLimits,
    /// A serving process's shared lock on [`lock_path`], held while it runs.
    _serving: Option<Arc<File>>,
    /// A serving process's free disk space, which writes that add data check
    /// (see [`crate::disk`]). Admin commands don't hold space back.
    disk: Option<Arc<Disk>>,
}

impl SqliteStore {
    /// Sets the limits of accounts that have none of their own.
    pub fn set_default_limits(&mut self, defaults: crate::store::DefaultLimits) {
        self.defaults = defaults;
    }

    /// Sets the limits on a device's queue of commands.
    pub fn set_command_limits(&mut self, limits: crate::store::CommandLimits) {
        self.commands = limits;
    }

    /// Sets how long a file may take to upload, and then wait for its device.
    pub fn set_blob_limits(&mut self, limits: crate::store::BlobLimits) {
        self.blobs = limits;
    }

    /// Sets how many devices an account may have.
    pub fn set_max_devices(&mut self, max: i64) {
        self.max_devices = max;
    }

    /// Holds `reserve` bytes of the disk back from writes that add data,
    /// reading its free space every [`crate::disk::REFRESH`].
    pub fn keep_free(&mut self, reserve: u64) {
        let disk = Disk::new(self.data_dir(), reserve);
        disk.spawn_refresh();
        self.disk = Some(disk);
    }

    /// The disk this serving process keeps space free on.
    pub fn disk(&self) -> Option<&Arc<Disk>> {
        self.disk.as_ref()
    }

    /// Refuses a write adding about `bytes` while the disk is too full for it.
    fn check_disk(&self, bytes: u64) -> ApiResult<()> {
        self.disk.as_ref().map_or(Ok(()), |d| d.check(bytes))
    }

    /// The directory the database and its files are in.
    fn data_dir(&self) -> &Path {
        parent_dir(self.files.root())
    }

    /// Bytes a copy of the database takes (without its free pages, as a backup leaves them out).
    pub async fn used_bytes(&self) -> anyhow::Result<u64> {
        let (pages, free, size): (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT page_count FROM pragma_page_count()),
                    (SELECT freelist_count FROM pragma_freelist_count()),
                    (SELECT page_size FROM pragma_page_size())",
        )
        .fetch_one(&self.reader)
        .await?;
        Ok(((pages - free) * size).max(0) as u64)
    }

    /// The writer connection, for tests that reach into the database.
    #[doc(hidden)]
    pub fn pool(&self) -> &SqlitePool {
        &self.writer
    }

    /// Closes every connection, as tests do to simulate a lost database.
    #[doc(hidden)]
    pub async fn close(&self) {
        self.writer.close().await;
        self.reader.close().await;
    }

    /// Starts a write transaction. `IMMEDIATE` takes the write lock up front,
    /// so a transaction never has to upgrade a read lock that another
    /// process's write has made stale, which SQLite can only fail.
    async fn write(&self) -> ApiResult<Transaction<'static, Sqlite>> {
        Ok(self.writer.begin_with("BEGIN IMMEDIATE").await?)
    }

    /// A write to one account's data, refused while the account is frozen
    /// for a move. Freezing is a write too, so a write that starts after it
    /// sees it, and one that started before committed before it: nothing
    /// lands after the account is copied.
    async fn write_account(&self, account_id: Uuid) -> ApiResult<Transaction<'static, Sqlite>> {
        let mut tx = self.write().await?;
        let frozen: Option<bool> = sqlx::query_scalar("SELECT frozen FROM accounts WHERE id = $1")
            .bind(account_id)
            .fetch_optional(&mut *tx)
            .await?;
        if frozen == Some(true) {
            return Err(ApiError::Store(StoreError::AccountMoving));
        }
        Ok(tx)
    }

    /// Like [`write_account`](Self::write_account), and also re-checks inside the
    /// write transaction that the calling device has not been revoked while its
    /// request body was arriving, in a single statement.
    async fn write_device(
        &self,
        account_id: Uuid,
        device_id: Uuid,
    ) -> ApiResult<Transaction<'static, Sqlite>> {
        let mut tx = self.write().await?;
        let state: Option<(bool, bool)> = sqlx::query_as(
            "SELECT a.frozen, EXISTS (SELECT 1 FROM devices WHERE id = $2 AND account_id = $1)
             FROM accounts a WHERE a.id = $1",
        )
        .bind(account_id)
        .bind(device_id)
        .fetch_optional(&mut *tx)
        .await?;
        match state {
            Some((true, _)) => Err(ApiError::Store(StoreError::AccountMoving)),
            Some((false, true)) => Ok(tx),
            _ => Err(ApiError::Store(StoreError::Unauthorized)),
        }
    }
}

/// The directory the database at `path` is in.
fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// The limit columns of `accounts`: `quota_bytes`, `denied_collections` (JSON), `retention_days`
/// and `max_file_bytes`.
type LimitColumns = (Option<i64>, Option<String>, Option<i64>, Option<i64>);

/// The limit columns in [`LimitColumns`] order, for `SELECT`s built with `concat!`.
macro_rules! limit_columns {
    () => {
        "quota_bytes, denied_collections, retention_days, max_file_bytes"
    };
}
use limit_columns;

fn limits_from_columns(
    (quota_bytes, denied, retention, max_file_bytes): LimitColumns,
) -> ApiResult<AccountLimits> {
    Ok(AccountLimits {
        quota_bytes,
        denied_collections: denied
            .map(|json| serde_json::from_str(&json))
            .transpose()
            .map_err(anyhow::Error::from)?,
        retention_days: retention.map(|d| d.clamp(0, u32::MAX.into()) as u32),
        max_file_bytes,
    })
}

fn limits_to_columns(limits: &AccountLimits) -> LimitColumns {
    (
        limits.quota_bytes,
        limits
            .denied_collections
            .as_ref()
            .map(|d| serde_json::to_string(d).expect("strings serialize")),
        limits.retention_days.map(i64::from),
        limits.max_file_bytes,
    )
}

/// Sets an account's charged storage to `used_after`, as worked out by `rules` from what it was just read as. (A record batch does this
/// in its own statement, together with the collection's timestamp.)
pub(super) async fn set_used(
    conn: &mut sqlx::SqliteConnection,
    account_id: Uuid,
    used_after: i64,
) -> ApiResult<()> {
    sqlx::query("UPDATE accounts SET used_bytes = $2 WHERE id = $1")
        .bind(account_id)
        .bind(used_after)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Gives back storage an account was charged for what was deleted (blobs, a device's tabs record).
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
