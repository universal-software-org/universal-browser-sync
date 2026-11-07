//! Putting a backup (or any copy of a UBS database) back, while no server runs on the database. Backups themselves are in `backup.rs`.

use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::Context;
use sqlx::Connection;
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};

use super::lock_path;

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
            &format!(
                ".before-restore-{}",
                super::backup::timestamp(SystemTime::now())
            ),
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
    super::backup::create_private(tmp).with_context(|| format!("creating {}", tmp.display()))?;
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
pub(super) fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}
