//! The SQLite backend.
//!
//! One writer connection and a pool of read-only ones, on a database in WAL
//! mode: reads never wait for writes, and writes take turns. Taking turns does
//! the job of the row locks a database server would need (the account lock
//! that keeps timestamps monotonic, the device lock that bounds a command
//! queue), so write transactions read, check and write without them.

mod accounts;
mod blobs;
mod commands;
mod devices;
mod moves;
mod ops;
mod pairing;
mod records;
mod throttle;

use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use sqlx::sqlite::{
    SqliteAutoVacuum, SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions,
    SqliteSynchronous,
};
use sqlx::{Sqlite, Transaction};
use uuid::Uuid;

use crate::disk::Disk;
use crate::error::{ApiError, ApiResult};
use crate::store::{AccountLimits, OpsStore};

/// The database's migrations. Ones it doesn't know are left alone: migrations
/// are additive, so a server rolled back a release still runs on a database a
/// newer one migrated.
pub fn migrator() -> sqlx::migrate::Migrator {
    let mut migrator = sqlx::migrate!("./migrations");
    migrator.set_ignore_missing(true);
    migrator
}

/// How long a statement waits on a lock another process holds (`admin`
/// commands run beside the server) before failing as busy.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct SqliteStore {
    writer: SqlitePool,
    reader: SqlitePool,
    /// Kept in memory: `store-serve` is the one process in front of the
    /// database, so every server sharing it counts here. A restart forgets them.
    throttle: Arc<ubs_store_proto::throttle::Throttle>,
    /// Where the chunks of files in transit are kept: `<database>-files`.
    files: Arc<Path>,
    /// A serving process's shared lock on [`lock_path`], held while it runs.
    _serving: Option<Arc<File>>,
    /// A serving process's free disk space, which writes that add data check
    /// (see [`crate::disk`]). Admin commands don't hold space back.
    disk: Option<Arc<Disk>>,
}

impl SqliteStore {
    /// Opens (creating it if needed) and migrates the database at `path`,
    /// with `readers` read-only connections.
    pub async fn connect(path: impl AsRef<Path>, readers: u32) -> anyhow::Result<Self> {
        let path = path.as_ref();
        check_writable(parent_dir(path))?;
        let options = SqliteConnectOptions::new()
            .filename(path)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(BUSY_TIMEOUT);
        let writer = SqlitePoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(10))
            // Freed pages are reused by later writes. Auto-vacuum would give
            // them back to the disk, but costs every write enough to lower
            // how many users a server holds; see `compact_on_start` instead.
            .connect_with(
                options
                    .clone()
                    .create_if_missing(true)
                    .auto_vacuum(SqliteAutoVacuum::None),
            )
            .await
            .with_context(|| format!("opening {}", path.display()))?;
        migrator()
            .run(&writer)
            .await
            .context("running migrations")?;
        let reader = SqlitePoolOptions::new()
            .max_connections(readers.max(1))
            .acquire_timeout(Duration::from_secs(10))
            .connect_with(options.read_only(true))
            .await
            .with_context(|| format!("opening {} to read", path.display()))?;
        let store = SqliteStore {
            writer,
            reader,
            throttle: Arc::default(),
            files: files_dir(path).into(),
            _serving: None,
            disk: None,
        };
        if store.start_sync_epoch(false).await? {
            tracing::info!(
                "started new sync epochs: a new database, or one restored from a backup"
            );
        }
        Ok(store)
    }

    /// Opens the database at `path` for a server to serve from: as
    /// [`SqliteStore::connect`], holding a shared lock on [`lock_path`] for as
    /// long as the store lives, so a restore can't replace the file under it.
    pub async fn connect_to_serve(path: impl AsRef<Path>, readers: u32) -> anyhow::Result<Self> {
        let path = path.as_ref();
        check_writable(parent_dir(path))?;
        let lock_path = lock_path(path);
        let lock = File::create(&lock_path)
            .with_context(|| format!("creating {}", lock_path.display()))?;
        match lock.try_lock_shared() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                anyhow::bail!("a backup is being restored into {}", path.display())
            }
            Err(TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("locking {}", lock_path.display()));
            }
        }
        let mut store = SqliteStore::connect(path, readers).await?;
        store._serving = Some(Arc::new(lock));
        Ok(store)
    }

    /// Rewrites the database, before a server takes requests, when that is
    /// worth it: when at least [`COMPACT_FREE_SHARE`] of the file is free pages
    /// (after a large account left, say), or when it still uses auto-vacuum,
    /// which only a rewrite turns off. `VACUUM` holds the writer for as long as
    /// it takes and needs free disk the size of the database, so it runs only
    /// while nothing waits on it: never beside a running server.
    /// Skipped, with a warning, while the disk has less free space than the
    /// database takes: a server low on disk must still start.
    pub async fn compact_on_start(&self) -> anyhow::Result<()> {
        let free = crate::disk::available_space(self.data_dir()).ok();
        self.compact_if_room(free).await
    }

    async fn compact_if_room(&self, disk_free: Option<u64>) -> anyhow::Result<()> {
        let pragma = |name: &'static str| async move {
            sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!("PRAGMA {name}")))
                .fetch_one(&self.writer)
                .await
        };
        let (mode, pages, free) = (
            pragma("auto_vacuum").await?,
            pragma("page_count").await?,
            pragma("freelist_count").await?,
        );
        if mode == 0 && (free as f64) < COMPACT_FREE_SHARE * pages as f64 {
            return Ok(());
        }
        let page_size = pragma("page_size").await?;
        let mib = |pages: i64| pages * page_size / (1024 * 1024);
        if disk_free.is_some_and(|free| free < (pages * page_size) as u64) {
            tracing::warn!(
                size_mib = mib(pages),
                disk_free_mib = disk_free.unwrap_or(0) / (1024 * 1024),
                "not compacting the database: compacting needs free disk the size of the database"
            );
            return Ok(());
        }
        tracing::info!(
            size_mib = mib(pages),
            free_mib = mib(free),
            auto_vacuum = mode != 0,
            "compacting the database before serving"
        );
        let start = std::time::Instant::now();
        sqlx::query("VACUUM")
            .execute(&self.writer)
            .await
            .context("compacting the database")?;
        tracing::info!(
            size_mib = mib(pragma("page_count").await?),
            secs = start.elapsed().as_secs_f64(),
            "compacted the database"
        );
        Ok(())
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
        parent_dir(&self.files)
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
            return Err(ApiError::AccountMoving);
        }
        Ok(tx)
    }
}

/// The share of the database file that must be free pages for a server's
/// start to compact it.
pub const COMPACT_FREE_SHARE: f64 = 0.25;

/// The file beside the database at `path` that serving processes hold a
/// shared lock on, and a restore an exclusive one: `<database>.lock`.
pub fn lock_path(path: &Path) -> PathBuf {
    let mut lock = path.as_os_str().to_owned();
    lock.push(".lock");
    lock.into()
}

/// The directory the database at `path` is in.
fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// The directory beside the database at `path` that holds file chunks.
pub fn files_dir(path: &Path) -> PathBuf {
    let mut dir = path.as_os_str().to_owned();
    dir.push("-files");
    dir.into()
}

/// Fails with advice when this process can't create files in `dir`, which
/// holds the database and its write-ahead log. A container's bind-mounted data
/// directory belongs to whoever made it on the host, often not the user the
/// server runs as, and SQLite would only say "unable to open database file".
fn check_writable(dir: &Path) -> anyhow::Result<()> {
    let probe = dir.join(format!(".ubs-write-check-{}", Uuid::new_v4().simple()));
    match std::fs::File::create(&probe) {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            Ok(())
        }
        Err(e) => {
            let user =
                current_uid().map_or_else(|| "this user".to_owned(), |uid| format!("uid {uid}"));
            anyhow::bail!(
                "cannot write to {} as {user} ({e}). Make the directory writable by that user, \
                 or run the server as its owner: on Unraid add \"--user 99:100\" to Extra \
                 Parameters; with docker compose set UBS_UID and UBS_GID in .env",
                dir.display()
            )
        }
    }
}

/// The real user ID, from `/proc` (Linux only).
fn current_uid() -> Option<u32> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with("Uid:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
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

/// Deletes what a revoked device leaves behind: the commands it queued for other
/// devices (whoever held a stolen token could otherwise leave links behind), the
/// files it sent or was sent, and its open tabs snapshot, freeing the storage they
/// counted for. Devices read the tabs collection in full each time, so the snapshot
/// needs no tombstone.
async fn forget_device(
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
    blobs::refund(conn, account_id, blob_costs.iter().sum()).await?;
    let freed: Option<i64> = sqlx::query_scalar(
        "DELETE FROM records WHERE account_id = $1 AND collection = 'tabs' AND id = $2
         RETURNING length(payload) + $3",
    )
    .bind(account_id)
    .bind(device_id.to_string())
    .bind(crate::RECORD_OVERHEAD_BYTES)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(freed) = freed {
        sqlx::query("UPDATE accounts SET used_bytes = max(used_bytes - $2, 0) WHERE id = $1")
            .bind(account_id)
            .bind(freed)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// Registers a device under a known token hash. The device starts unnamed; it
/// sets its own name later.
async fn insert_device(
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unwritable_directories_are_explained() {
        let missing = std::env::temp_dir().join(format!("ubs-missing-{}", Uuid::new_v4()));
        let err = check_writable(&missing).unwrap_err().to_string();
        assert!(err.contains("cannot write to"), "{err}");
        assert!(err.contains("--user 99:100"), "{err}");
        assert!(err.contains("uid "), "{err}");
        check_writable(&std::env::temp_dir()).unwrap();
    }

    async fn pragma(pool: &SqlitePool, name: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("PRAGMA {name}")))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_start_compacts_a_mostly_empty_database_and_turns_auto_vacuum_off() {
        let dir = std::env::temp_dir().join(format!("ubs-compact-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ubs.db");
        let old = SqlitePoolOptions::new()
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&path)
                    .create_if_missing(true)
                    .auto_vacuum(SqliteAutoVacuum::Incremental),
            )
            .await
            .unwrap();
        assert_eq!(pragma(&old, "auto_vacuum").await, 2);
        old.close().await;

        let store = SqliteStore::connect(&path, 1).await.unwrap();
        let pool = store.pool();
        store.compact_on_start().await.unwrap();
        assert_eq!(pragma(pool, "auto_vacuum").await, 0);

        sqlx::query("CREATE TABLE filler (data BLOB)")
            .execute(pool)
            .await
            .unwrap();
        for _ in 0..8 {
            sqlx::query("INSERT INTO filler VALUES (zeroblob(1048576))")
                .execute(pool)
                .await
                .unwrap();
        }
        let full = pragma(pool, "page_count").await;
        // A little free space is left for later writes to reuse.
        sqlx::query("DELETE FROM filler WHERE rowid = 1")
            .execute(pool)
            .await
            .unwrap();
        store.compact_on_start().await.unwrap();
        assert_eq!(pragma(pool, "page_count").await, full);
        // Most of it free, a start gives it back, but only with room to rewrite it.
        sqlx::query("DELETE FROM filler")
            .execute(pool)
            .await
            .unwrap();
        store.compact_if_room(Some(1024 * 1024)).await.unwrap();
        assert_eq!(pragma(pool, "page_count").await, full);
        store.compact_on_start().await.unwrap();
        assert_eq!(pragma(pool, "freelist_count").await, 0);
        assert!(pragma(pool, "page_count").await < full / 4);
        store.close().await;
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
