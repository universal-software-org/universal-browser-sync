//! Backups the server takes of its own database (`UBS_BACKUP_DIR`).
//!
//! Each is a complete SQLite database named `ubs-<UTC time>.db`, marked as a
//! backup: a server started on a restored one gives every account a new sync
//! epoch, and devices upload what the backup lacks.
//!
//! [`restore`] puts one back, while no server runs on the database.

use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::Context;
use sqlx::Connection;
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};

use crate::metrics::Metrics;
use crate::store::{Store, lock_path};

const PREFIX: &str = "ubs-";
const SUFFIX: &str = ".db";

/// Backs up into `dir` at start (unless the newest backup is younger than `every`) and then
/// every `every`, keeping the newest `keep`.
pub fn spawn(store: Store, dir: PathBuf, every: Duration, keep: usize, metrics: Arc<Metrics>) {
    tokio::spawn(async move {
        let newest = newest(&dir);
        if let Some((at, bytes)) = newest {
            metrics.backed_up(at, bytes);
        }
        // A restart soon after a backup must not take another: a crash loop would
        // otherwise replace every older backup with copies of the current state.
        let first = match newest.and_then(|(at, _)| at.elapsed().ok()) {
            Some(age) if age < every => every - age,
            _ => Duration::ZERO,
        };
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + first, every);
        loop {
            tick.tick().await;
            match run(&store, &dir, keep).await {
                Ok(path) => {
                    let bytes = std::fs::metadata(&path).map_or(0, |m| m.len());
                    metrics.backed_up(SystemTime::now(), bytes);
                    tracing::info!(path = %path.display(), "backed up");
                }
                Err(e) => {
                    metrics.backup_failed();
                    tracing::warn!(error = format!("{e:#}"), "backup failed");
                }
            }
        }
    });
}

/// Writes one backup into `dir` and deletes all but the newest `keep` (at
/// least this one). Returns the new backup's path.
pub async fn run(store: &Store, dir: &Path, keep: usize) -> anyhow::Result<PathBuf> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    // A copy that can't fit would fill the disk halfway and then be deleted.
    if let Some(sqlite) = store.sqlite() {
        let need = sqlite.used_bytes().await?;
        let free = crate::disk::available_space(dir)
            .with_context(|| format!("reading the free space in {}", dir.display()))?;
        anyhow::ensure!(
            free >= need,
            "not enough free space in {}: a backup needs about {} MiB and {} MiB is free",
            dir.display(),
            need.div_ceil(1024 * 1024),
            free / (1024 * 1024)
        );
    }
    let name = format!("{PREFIX}{}{SUFFIX}", timestamp(SystemTime::now()));
    let path = dir.join(&name);
    // Written under another name and renamed when complete, so a backup that
    // exists is never half-written.
    let tmp = dir.join(format!("{name}.tmp"));
    let _ = std::fs::remove_file(&tmp);
    create_private(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
    let written = store
        .backup_to(&tmp)
        .await
        .with_context(|| format!("writing {}", tmp.display()));
    // A failed run must not leave a full-size copy behind.
    let renamed = written.and_then(|()| std::fs::rename(&tmp, &path).map_err(Into::into));
    if renamed.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    renamed?;
    prune(dir, keep.max(1))?;
    Ok(path)
}

/// Creates the empty file the copy is written into, readable only by its owner from the start:
/// it holds logins and wrapped keys. (`VACUUM INTO` accepts an empty existing file.)
fn create_private(path: &Path) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path).map(drop)
}

/// The backup `which` names: `latest`, a backup in `dir` by name (with or
/// without `ubs-` and `.db`), or the path of any copy of a database.
pub fn resolve(dir: Option<&Path>, which: &str) -> anyhow::Result<PathBuf> {
    if which.contains('/') || which.contains(std::path::MAIN_SEPARATOR) {
        return Ok(PathBuf::from(which));
    }
    let dir = dir.context("set UBS_BACKUP_DIR or --dir, or give the backup's path")?;
    let backups = list(dir).with_context(|| format!("reading {}", dir.display()))?;
    if which == "latest" {
        return backups
            .last()
            .cloned()
            .with_context(|| format!("no backups in {}", dir.display()));
    }
    let stem = which.trim_start_matches(PREFIX).trim_end_matches(SUFFIX);
    let name = format!("{PREFIX}{stem}{SUFFIX}");
    backups
        .into_iter()
        .find(|p| p.file_name().is_some_and(|n| n == name.as_str()))
        .with_context(|| {
            format!(
                "no backup {name} in {}; `admin backup list` shows them. \
                 For a file elsewhere, give a path with a slash, such as ./{which}",
                dir.display()
            )
        })
}

/// What [`restore`] did.
pub struct Restored {
    /// Where the database that was replaced now is, if there was one.
    pub previous: Option<PathBuf>,
}

/// Replaces the database at `database` with a copy of `source`, which must
/// be a UBS database. Refuses while a server runs on it (one holds a lock on
/// [`lock_path`]). The database it replaces is renamed aside, not deleted.
///
/// The copy is marked as a backup whether or not `source` was, so a server
/// started on it gives every account a new sync epoch.
pub async fn restore(database: &Path, source: &Path) -> anyhow::Result<Restored> {
    let lock_path = lock_path(database);
    let lock =
        File::create(&lock_path).with_context(|| format!("creating {}", lock_path.display()))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => anyhow::bail!(
            "a server is running on {} (it holds {}): stop it first",
            database.display(),
            lock_path.display()
        ),
        Err(TryLockError::Error(e)) => {
            return Err(e).with_context(|| format!("locking {}", lock_path.display()));
        }
    }

    let tmp = with_suffix(database, ".restoring");
    let prepared = prepare(source, &tmp).await;
    if prepared.is_err() {
        for leftover in [
            tmp.clone(),
            with_suffix(&tmp, "-wal"),
            with_suffix(&tmp, "-shm"),
        ] {
            let _ = std::fs::remove_file(leftover);
        }
    }
    prepared?;

    let previous = if database.exists() {
        let aside = with_suffix(
            database,
            &format!(".before-restore-{}", timestamp(SystemTime::now())),
        );
        std::fs::rename(database, &aside)
            .with_context(|| format!("moving {} aside", database.display()))?;
        // The log goes with it, so the pair still opens with all it held. If
        // it can't, the database goes back: apart, the log's last writes are
        // lost, and beside the restored copy it would corrupt it.
        let wal = with_suffix(database, "-wal");
        if wal.exists()
            && let Err(e) = std::fs::rename(&wal, with_suffix(&aside, "-wal"))
        {
            let _ = std::fs::rename(&aside, database);
            return Err(e).with_context(|| format!("moving {} aside", wal.display()));
        }
        Some(aside)
    } else {
        None
    };
    let _ = std::fs::remove_file(with_suffix(database, "-shm"));
    if let Err(e) = std::fs::rename(&tmp, database) {
        // Put back what was moved aside, so the server starts as it was.
        if let Some(aside) = &previous {
            let _ = std::fs::rename(with_suffix(aside, "-wal"), with_suffix(database, "-wal"));
            let _ = std::fs::rename(aside, database);
        }
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("moving the copy to {}", database.display()));
    }
    Ok(Restored { previous })
}

/// Copies `source` to `tmp`, checks it is a UBS database and marks it as a
/// backup.
async fn prepare(source: &Path, tmp: &Path) -> anyhow::Result<()> {
    let _ = std::fs::remove_file(tmp);
    create_private(tmp).with_context(|| format!("creating {}", tmp.display()))?;
    let mut from = File::open(source).with_context(|| format!("opening {}", source.display()))?;
    let mut to = std::fs::OpenOptions::new().write(true).open(tmp)?;
    std::io::copy(&mut from, &mut to)
        .with_context(|| format!("copying {} to {}", source.display(), tmp.display()))?;
    drop(to);

    // Checked on the copy, so the source is only ever read.
    let not_ubs = || format!("{} is not a UBS database", source.display());
    let mut copy = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(tmp))
        .await
        .with_context(not_ubs)?;
    let check: String = sqlx::query_scalar("PRAGMA quick_check")
        .fetch_one(&mut copy)
        .await
        .with_context(not_ubs)?;
    anyhow::ensure!(check == "ok", "{} is damaged: {check}", source.display());
    let marker: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'restore_marker'",
    )
    .fetch_one(&mut copy)
    .await?;
    anyhow::ensure!(marker == 1, not_ubs());
    sqlx::query("DELETE FROM restore_marker")
        .execute(&mut copy)
        .await?;
    copy.close().await?;
    File::open(tmp)?.sync_all()?;
    Ok(())
}

/// `path` with `suffix` added to its file name.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// When the backup at `path` was taken, from its name: `2026-10-27 04:00:00 UTC`.
pub fn taken_at(path: &Path) -> Option<String> {
    let t = path
        .file_name()?
        .to_str()?
        .strip_prefix(PREFIX)?
        .strip_suffix(SUFFIX)?;
    (t.len() == 16 && t.is_ascii()).then(|| {
        format!(
            "{}-{}-{} {}:{}:{} UTC",
            &t[0..4],
            &t[4..6],
            &t[6..8],
            &t[9..11],
            &t[11..13],
            &t[13..15]
        )
    })
}

/// The backups in `dir`, oldest first (the names sort by time).
pub fn list(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut backups: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(PREFIX) && n.ends_with(SUFFIX))
        })
        .collect();
    backups.sort();
    Ok(backups)
}

/// How long ago the newest backup in `dir` was written, if there is one.
/// When the newest backup in `dir` was written, and its size.
fn newest(dir: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(list(dir).ok()?.pop()?).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// Deletes all but the newest `keep` backups in `dir`.
fn prune(dir: &Path, keep: usize) -> anyhow::Result<()> {
    let backups = list(dir)?;
    let excess = backups.len().saturating_sub(keep);
    for old in &backups[..excess] {
        std::fs::remove_file(old).with_context(|| format!("deleting {}", old.display()))?;
    }
    Ok(())
}

/// `YYYYMMDDTHHMMSSZ`, as the old pg_dump job named its dumps.
fn timestamp(at: SystemTime) -> String {
    let secs = at
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("clock after 1970")
        .as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// The proleptic Gregorian date of a day count since 1970-01-01
/// (Howard Hinnant's `civil_from_days`).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::SqliteStore;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ubs-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn open(path: &Path) -> SqliteConnection {
        SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(path))
            .await
            .unwrap()
    }

    async fn count(path: &Path, table: &str) -> i64 {
        let mut db = open(path).await;
        let n = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
            .fetch_one(&mut db)
            .await
            .unwrap();
        db.close().await.unwrap();
        n
    }

    /// A database with `notes` rows in a table of its own, and a backup taken
    /// after the first.
    async fn database_and_backup(dir: &Path, notes: usize) -> (PathBuf, PathBuf) {
        let path = dir.join("ubs.db");
        let store = SqliteStore::connect(&path, 1).await.unwrap();
        let note = || sqlx::query("INSERT INTO notes VALUES (1)").execute(store.pool());
        sqlx::query("CREATE TABLE notes (n INTEGER)")
            .execute(store.pool())
            .await
            .unwrap();
        note().await.unwrap();
        let backup = run(&Store::Sqlite(store.clone()), &dir.join("backups"), 14)
            .await
            .unwrap();
        for _ in 1..notes {
            note().await.unwrap();
        }
        store.close().await;
        (path, backup)
    }

    #[tokio::test]
    async fn restore_replaces_the_database_and_keeps_the_old_one() {
        let dir = temp_dir("restore");
        let (path, _) = database_and_backup(&dir, 2).await;
        let latest = resolve(Some(&dir.join("backups")), "latest").unwrap();
        let restored = restore(&path, &latest).await.unwrap();

        assert_eq!(count(&path, "notes").await, 1);
        // Marked as a backup: a server started on it starts new epochs.
        assert_eq!(count(&path, "restore_marker").await, 0);
        let previous = restored.previous.unwrap();
        assert!(
            previous
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("ubs.db.before-restore-")
        );
        assert_eq!(count(&previous, "notes").await, 2);
        assert!(!with_suffix(&path, ".restoring").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn restore_marks_a_plain_copy_as_a_backup() {
        let dir = temp_dir("restore-copy");
        let (path, backup) = database_and_backup(&dir, 1).await;
        let copy = dir.join("copy.db");
        std::fs::copy(&backup, &copy).unwrap();
        let mut db = open(&copy).await;
        sqlx::query("INSERT INTO restore_marker (only_row) VALUES (1)")
            .execute(&mut db)
            .await
            .unwrap();
        db.close().await.unwrap();

        restore(&path, &copy).await.unwrap();
        assert_eq!(count(&path, "restore_marker").await, 0);
        // The source is left as it was.
        assert_eq!(count(&copy, "restore_marker").await, 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_backup_is_kept_even_with_keep_0() {
        let dir = temp_dir("keep-0");
        let store = SqliteStore::connect(dir.join("ubs.db"), 1).await.unwrap();
        let backup = run(&Store::Sqlite(store.clone()), &dir.join("backups"), 0)
            .await
            .unwrap();
        assert!(backup.exists());
        store.close().await;
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn restore_refuses_while_a_server_runs() {
        let dir = temp_dir("restore-running");
        let (path, backup) = database_and_backup(&dir, 2).await;
        let server = Store::open_to_serve(&path, 1, 0).await.unwrap();

        let err = restore(&path, &backup).await.err().unwrap();
        assert!(err.to_string().contains("stop it first"), "{err:#}");
        assert_eq!(count(&path, "notes").await, 2);
        server.close().await;
        drop(server);

        restore(&path, &backup).await.unwrap();
        assert_eq!(count(&path, "notes").await, 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn restore_refuses_what_is_not_a_ubs_database() {
        let dir = temp_dir("restore-foreign");
        let (path, _) = database_and_backup(&dir, 2).await;
        let junk = dir.join("junk.db");
        std::fs::write(&junk, vec![7u8; 8192]).unwrap();
        let foreign = dir.join("foreign.db");
        let mut db = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(&foreign)
                .create_if_missing(true),
        )
        .await
        .unwrap();
        sqlx::query("CREATE TABLE t (x)")
            .execute(&mut db)
            .await
            .unwrap();
        db.close().await.unwrap();

        for source in [&junk, &foreign, &dir.join("missing.db")] {
            assert!(
                restore(&path, source).await.is_err(),
                "{}",
                source.display()
            );
            assert_eq!(count(&path, "notes").await, 2);
            assert!(!with_suffix(&path, ".restoring").exists());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resolve_finds_backups_by_name() {
        let dir = temp_dir("resolve");
        for name in ["ubs-20260101T000000Z.db", "ubs-20260102T000000Z.db"] {
            std::fs::write(dir.join(name), b"").unwrap();
        }
        let found = |which| resolve(Some(&dir), which).unwrap();
        assert_eq!(found("latest"), dir.join("ubs-20260102T000000Z.db"));
        assert_eq!(
            found("20260101T000000Z"),
            dir.join("ubs-20260101T000000Z.db")
        );
        assert_eq!(
            found("ubs-20260101T000000Z.db"),
            dir.join("ubs-20260101T000000Z.db")
        );
        assert_eq!(found("./elsewhere.db"), PathBuf::from("./elsewhere.db"));
        assert!(resolve(Some(&dir), "20250101T000000Z").is_err());
        assert!(resolve(None, "latest").is_err());
        assert!(resolve(Some(&dir.join("empty")), "latest").is_err());
        assert_eq!(
            taken_at(&dir.join("ubs-20260102T030405Z.db")).as_deref(),
            Some("2026-01-02 03:04:05 UTC")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn timestamps_sort_by_time() {
        let at = |secs| timestamp(SystemTime::UNIX_EPOCH + Duration::from_secs(secs));
        assert_eq!(at(0), "19700101T000000Z");
        assert_eq!(at(951_782_400), "20000229T000000Z");
        assert_eq!(at(1_792_800_000), "20261024T000000Z");
        assert_eq!(at(1_792_886_399), "20261024T235959Z");
        assert!(at(1_792_886_399) < at(1_792_886_400));
    }

    #[test]
    fn prune_keeps_the_newest() {
        let dir = std::env::temp_dir().join(format!("ubs-prune-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in [
            "ubs-20260101T000000Z.db",
            "ubs-20260102T000000Z.db",
            "ubs-20260103T000000Z.db",
            "notes.txt",
        ] {
            std::fs::write(dir.join(name), b"").unwrap();
        }
        prune(&dir, 2).unwrap();
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "notes.txt",
                "ubs-20260102T000000Z.db",
                "ubs-20260103T000000Z.db"
            ]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
