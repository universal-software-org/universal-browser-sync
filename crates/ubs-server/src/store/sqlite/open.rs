//! Opening the database: connecting and migrating, the lock a serving process holds against a restore, compacting at start, and the
//! directories beside the database.

use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use sqlx::sqlite::{
    SqliteAutoVacuum, SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous,
};
use uuid::Uuid;

use super::{SqliteStore, parent_dir};
use crate::store::OpsStore;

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
pub(super) fn check_writable(dir: &Path) -> anyhow::Result<()> {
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

/// Restricts the database, its WAL/SHM/lock sidecars, and its files directory to the owner on Unix.
fn tighten_permissions(database: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mut sidecars = vec![database.to_path_buf(), lock_path(database)];
        for suffix in ["-wal", "-shm"] {
            let mut p = database.as_os_str().to_owned();
            p.push(suffix);
            sidecars.push(p.into());
        }
        for file in sidecars {
            if file.exists() {
                let _ = std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600));
            }
        }
        let files = files_dir(database);
        if files.is_dir() {
            let _ = std::fs::set_permissions(&files, std::fs::Permissions::from_mode(0o700));
        }
    }
    #[cfg(not(unix))]
    let _ = database;
}

impl SqliteStore {
    /// Opens (creating it if needed) and migrates the database at `path`,
    /// with `readers` read-only connections.
    pub async fn connect(path: impl AsRef<Path>, readers: u32) -> anyhow::Result<Self> {
        let path = path.as_ref();
        check_writable(parent_dir(path))?;
        // Create the database file owner-only before SQLite opens it, so it is never
        // world-readable under a default umask (022).
        if !path.exists() {
            let _ = crate::private_file::create_new(path);
        }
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
        tighten_permissions(path);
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
            files: super::blob_files::BlobFiles::new(files_dir(path)),
            max_devices: super::DEFAULT_MAX_DEVICES,
            commands: super::DEFAULT_COMMAND_LIMITS,
            defaults: super::default_account_limits(),
            blobs: super::DEFAULT_BLOB_LIMITS,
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::SqlitePool;
    use sqlx::sqlite::{SqliteAutoVacuum, SqliteConnectOptions, SqlitePoolOptions};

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

    #[cfg(unix)]
    #[tokio::test]
    async fn database_is_owner_only_on_unix() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("ubs-perms-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ubs.db");
        let store = SqliteStore::connect(&path, 1).await.unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        store.close().await;
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
