//! Backups the server takes of its own database (`UBS_BACKUP_DIR`).
//!
//! Each is a complete SQLite database named `ubs-<UTC time>.db`, marked as a
//! backup: a server started on a restored one gives every account a new sync
//! epoch, and devices upload what the backup lacks.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::Context;

use crate::store::Store;

const PREFIX: &str = "ubs-";
const SUFFIX: &str = ".db";

/// Backs up into `dir` at start (unless the newest backup is younger than `every`) and then
/// every `every`, keeping the newest `keep`.
pub fn spawn(store: Store, dir: PathBuf, every: Duration, keep: usize) {
    tokio::spawn(async move {
        // A restart soon after a backup must not take another: a crash loop would
        // otherwise replace every older backup with copies of the current state.
        let first = match newest_age(&dir) {
            Some(age) if age < every => every - age,
            _ => Duration::ZERO,
        };
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + first, every);
        loop {
            tick.tick().await;
            match run(&store, &dir, keep).await {
                Ok(path) => tracing::info!(path = %path.display(), "backed up"),
                Err(e) => tracing::warn!(error = format!("{e:#}"), "backup failed"),
            }
        }
    });
}

/// Writes one backup into `dir` and deletes all but the newest `keep`.
/// Returns the new backup's path.
pub async fn run(store: &Store, dir: &Path, keep: usize) -> anyhow::Result<PathBuf> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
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
    prune(dir, keep)?;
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

/// The backups in `dir`, oldest first (the names sort by time).
fn list(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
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
fn newest_age(dir: &Path) -> Option<Duration> {
    let newest = list(dir).ok()?.pop()?;
    std::fs::metadata(newest)
        .ok()?
        .modified()
        .ok()?
        .elapsed()
        .ok()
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
