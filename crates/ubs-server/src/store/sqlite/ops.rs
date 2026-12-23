use std::collections::HashMap;
use std::path::Path;

use sqlx::Connection;
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};
use uuid::Uuid;

use super::{LimitColumns, SqliteStore, limit_columns, limits_from_columns, limits_to_columns};
use crate::error::ApiResult;
use crate::maintenance::TOMBSTONE_RETENTION_DAYS;
use crate::routes::now_ms;
use crate::store::{AccountSummary, LimitsChange, OpsStore, PurgeReport, Totals};

const ACCOUNTS_PER_PASS: i64 = 500;
/// Expired records, and old tombstones, looked up at a time: enough that an hourly purge is normally
/// one pass, so each account is written once.
const RECORDS_PER_PASS: i64 = 50_000;

/// The records to purge, by their row. Two lookups rather than one `OR`, which SQLite answers by
/// reading every record on the server instead of using the index made for each.
const FIND_PURGEABLE: &str = "SELECT account_id, rowid FROM (SELECT account_id, rowid FROM records
                                    WHERE ttl_expires < $1 LIMIT $3)
     UNION
     SELECT account_id, rowid FROM (SELECT account_id, rowid FROM records
                                    WHERE deleted AND modified < $2 LIMIT $3)";

/// Deletes those of the rows `$5` that are still the account's and still to be purged: a device may
/// have written the record again since. The `+` keeps SQLite on the rows, where the account's index
/// would have it read all the account's records while every other write waits.
const PURGE_RECORDS: &str = "DELETE FROM records
     WHERE rowid IN (SELECT value FROM json_each($5)) AND +account_id = $1
       AND (ttl_expires < $2 OR (deleted AND modified < $3))
     RETURNING collection, deleted, modified, length(payload) + $4";
/// How long a cell remembers where a moved account went. A device away longer
/// signs in again.
const MOVED_TOKEN_DAYS: i64 = 90;
/// How long a file chunk directory no blob names is left alone, in case its
/// upload is still on its way to the database.
const BLOB_FILES_IDLE: std::time::Duration = std::time::Duration::from_secs(3600);

impl OpsStore for SqliteStore {
    async fn ping(&self) -> bool {
        sqlx::query("SELECT 1").execute(&self.reader).await.is_ok()
    }

    async fn totals(&self) -> ApiResult<Totals> {
        let (accounts, devices, stored_bytes): (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM accounts), (SELECT count(*) FROM devices),
                    (SELECT coalesce(sum(used_bytes), 0) FROM accounts)",
        )
        .fetch_one(&self.reader)
        .await?;
        Ok(Totals {
            accounts,
            devices,
            stored_bytes,
        })
    }

    async fn purge(&self) -> ApiResult<PurgeReport> {
        self.throttle.prune();
        let now = now_ms();
        let records = self.purge_records(now).await?;
        let mut report = PurgeReport {
            records,
            ..PurgeReport::default()
        };
        report.commands = sqlx::query("DELETE FROM commands WHERE expires_at < $1")
            .bind(now)
            .execute(&self.writer)
            .await?
            .rows_affected();
        report.blobs = self.purge_blobs(now).await?;
        report.pairing_channels = sqlx::query("DELETE FROM pairing_channels WHERE expires_at < $1")
            .bind(now)
            .execute(&self.writer)
            .await?
            .rows_affected();
        sqlx::query("DELETE FROM invites WHERE expires_at < $1 AND used_by IS NULL")
            .bind(now)
            .execute(&self.writer)
            .await?;
        sqlx::query("DELETE FROM moved_tokens WHERE moved_at < $1")
            .bind(now - MOVED_TOKEN_DAYS * 24 * 3600 * 1000)
            .execute(&self.writer)
            .await?;
        // The chunks of every file deleted since, and any a crash left behind.
        self.empty_blob_trash().await?;
        self.sweep_blob_files(BLOB_FILES_IDLE).await?;
        Ok(report)
    }

    async fn insert_invite(&self, code_hash: &[u8], days: u32) -> ApiResult<()> {
        let now = now_ms();
        sqlx::query("INSERT INTO invites (code_hash, created_at, expires_at) VALUES ($1, $2, $3)")
            .bind(code_hash)
            .bind(now)
            .bind(now + i64::from(days) * 24 * 3600 * 1000)
            .execute(&self.writer)
            .await?;
        Ok(())
    }

    async fn set_limits(&self, login: &str, change: &LimitsChange) -> ApiResult<bool> {
        let mut tx = self.write().await?;
        let current: Option<LimitColumns> = sqlx::query_as(concat!(
            "SELECT ",
            limit_columns!(),
            " FROM accounts WHERE login = $1"
        ))
        .bind(login)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(current) = current else {
            return Ok(false);
        };
        let mut limits = limits_from_columns(current)?;
        let change = change.clone();
        limits.quota_bytes = change.quota_bytes.apply(limits.quota_bytes);
        limits.denied_collections = change.denied_collections.apply(limits.denied_collections);
        limits.retention_days = change.retention_days.apply(limits.retention_days);
        limits.max_file_bytes = change.max_file_bytes.apply(limits.max_file_bytes);
        let (quota, denied, retention, max_file) = limits_to_columns(&limits);
        sqlx::query(
            "UPDATE accounts SET quota_bytes = $2, denied_collections = $3, retention_days = $4,
                                 max_file_bytes = $5
             WHERE login = $1",
        )
        .bind(login)
        .bind(quota)
        .bind(denied)
        .bind(retention)
        .bind(max_file)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    async fn list_accounts(&self) -> ApiResult<Vec<AccountSummary>> {
        #[derive(sqlx::FromRow)]
        struct Row {
            login: String,
            devices: i64,
            used_bytes: i64,
            quota_bytes: Option<i64>,
            denied_collections: Option<String>,
            retention_days: Option<i64>,
            max_file_bytes: Option<i64>,
            created: String,
        }
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT a.login, (SELECT count(*) FROM devices d WHERE d.account_id = a.id) AS devices, a.used_bytes,
                    a.quota_bytes, a.denied_collections, a.retention_days, a.max_file_bytes,
                    strftime('%Y-%m-%d', a.created_at / 1000, 'unixepoch') AS created
             FROM accounts a ORDER BY a.created_at",
        )
        .fetch_all(&self.reader)
        .await?;
        rows.into_iter()
            .map(|r| {
                Ok(AccountSummary {
                    login: r.login,
                    devices: r.devices,
                    used_bytes: r.used_bytes,
                    limits: limits_from_columns((
                        r.quota_bytes,
                        r.denied_collections,
                        r.retention_days,
                        r.max_file_bytes,
                    ))?,
                    created: r.created,
                })
            })
            .collect()
    }

    async fn delete_account_by_login(&self, login: &str) -> ApiResult<bool> {
        let deleted = sqlx::query("DELETE FROM accounts WHERE login = $1")
            .bind(login)
            .execute(&self.writer)
            .await?;
        self.forget_blob_files().await;
        Ok(deleted.rows_affected() == 1)
    }

    async fn start_sync_epoch(&self, restored: bool) -> ApiResult<bool> {
        let mut tx = self.write().await?;
        let unmarked =
            sqlx::query("INSERT INTO restore_marker (only_row) VALUES (1) ON CONFLICT DO NOTHING")
                .execute(&mut *tx)
                .await?
                .rows_affected()
                > 0;
        let started = unmarked || restored;
        if started {
            // Each account its own, as if it had been restored alone.
            sqlx::query("UPDATE accounts SET sync_epoch = lower(hex(randomblob(16)))")
                .execute(&mut *tx)
                .await?;
            sqlx::query("UPDATE collections SET restored_until = last_modified")
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(started)
    }

    async fn start_account_epoch(&self, login: &str) -> ApiResult<bool> {
        let mut tx = self.write().await?;
        let id: Option<Uuid> = sqlx::query_scalar(
            "UPDATE accounts SET sync_epoch = lower(hex(randomblob(16))) WHERE login = $1 RETURNING id",
        )
            .bind(login)
            .fetch_optional(&mut *tx)
            .await?;
        if let Some(id) = id {
            sqlx::query(
                "UPDATE collections SET restored_until = last_modified WHERE account_id = $1",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(id.is_some())
    }
}

impl SqliteStore {
    /// Deletes expired records and old tombstones, per account, each in its own short write so the purge never holds the write lock long.
    async fn purge_records(&self, now: i64) -> ApiResult<u64> {
        let tombstones_before = now - i64::from(TOMBSTONE_RETENTION_DAYS) * 24 * 3600 * 1000;
        let mut records = 0u64;
        loop {
            let found: Vec<(Uuid, i64)> = sqlx::query_as(FIND_PURGEABLE)
                .bind(now)
                .bind(tombstones_before)
                .bind(RECORDS_PER_PASS)
                .fetch_all(&self.reader)
                .await?;
            if found.is_empty() {
                break;
            }
            let mut accounts: HashMap<Uuid, Vec<i64>> = HashMap::new();
            for (account, row) in found {
                accounts.entry(account).or_default().push(row);
            }
            for (account, rows) in accounts {
                let rows = serde_json::to_string(&rows).map_err(anyhow::Error::from)?;
                let mut tx = self.write().await?;
                let gone: Vec<(String, bool, i64, i64)> = sqlx::query_as(PURGE_RECORDS)
                    .bind(account)
                    .bind(now)
                    .bind(tombstones_before)
                    .bind(crate::RECORD_OVERHEAD_BYTES)
                    .bind(rows)
                    .fetch_all(&mut *tx)
                    .await?;
                // Purged tombstones advance each collection's marker, which
                // tells devices that were away longer to re-read everything.
                let mut newest: HashMap<&str, i64> = HashMap::new();
                for (collection, _, modified, _) in gone.iter().filter(|g| g.1) {
                    let newest = newest.entry(collection).or_insert(*modified);
                    *newest = (*newest).max(*modified);
                }
                for (collection, modified) in newest {
                    sqlx::query(
                        "UPDATE collections SET tombstones_purged_until = max(tombstones_purged_until, $3)
                         WHERE account_id = $1 AND name = $2",
                    )
                    .bind(account)
                    .bind(collection)
                    .bind(modified)
                    .execute(&mut *tx)
                    .await?;
                }
                let bytes: i64 = gone.iter().map(|g| g.3).sum();
                super::refund(&mut tx, account, bytes).await?;
                tx.commit().await?;
                records += gone.len() as u64;
            }
        }
        Ok(records)
    }

    /// Deletes expired files, per account, giving back the storage each was charged.
    async fn purge_blobs(&self, now: i64) -> ApiResult<u64> {
        let mut blobs = 0u64;
        loop {
            let accounts: Vec<Uuid> = sqlx::query_scalar(
                "SELECT DISTINCT account_id FROM blobs WHERE expires_at < $1 LIMIT $2",
            )
            .bind(now)
            .bind(ACCOUNTS_PER_PASS)
            .fetch_all(&self.reader)
            .await?;
            if accounts.is_empty() {
                break;
            }
            for account in accounts {
                let mut tx = self.write().await?;
                let costs: Vec<i64> = sqlx::query_scalar(
                    "DELETE FROM blobs WHERE account_id = $1 AND expires_at < $2 RETURNING cost",
                )
                .bind(account)
                .bind(now)
                .fetch_all(&mut *tx)
                .await?;
                super::refund(&mut tx, account, costs.iter().sum()).await?;
                tx.commit().await?;
                blobs += costs.len() as u64;
            }
        }
        Ok(blobs)
    }

    /// Writes a consistent copy of the database to `path`, which must be absent or empty, marked as a backup so a server started on it gives every account
    /// a new sync epoch.
    pub async fn backup_to(&self, path: &Path) -> ApiResult<()> {
        // A consistent copy, made from a reader so writes carry on meanwhile.
        sqlx::query("VACUUM INTO $1")
            .bind(path.to_string_lossy().into_owned())
            .execute(&self.reader)
            .await?;
        // Without the marker, a server started on the copy gives every account
        // a new epoch, and devices upload what the copy lacks.
        let mut copy =
            SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(path)).await?;
        sqlx::query("DELETE FROM restore_marker")
            .execute(&mut copy)
            .await?;
        copy.close().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How SQLite would run `sql`, one step a line.
    async fn plan(store: &SqliteStore, sql: &str) -> String {
        let steps: Vec<(i64, i64, i64, String)> =
            sqlx::query_as(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}")))
                .fetch_all(&store.reader)
                .await
                .unwrap();
        steps.into_iter().map(|s| s.3 + "\n").collect()
    }

    /// The purge runs beside everyone's syncing, so what it reads must follow what there is to
    /// purge, not what the server or the account holds.
    #[tokio::test]
    async fn the_purge_reads_only_what_it_deletes() {
        let dir = std::env::temp_dir().join(format!("ubs-purge-plan-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SqliteStore::connect(dir.join("ubs.db"), 1).await.unwrap();
        let find = plan(&store, FIND_PURGEABLE).await;
        assert!(find.contains("records_ttl (ttl_expires<?)"), "{find}");
        assert!(find.contains("records_tombstones (modified<?)"), "{find}");
        assert!(!find.contains("SCAN records"), "{find}");
        let purge = plan(&store, PURGE_RECORDS).await;
        assert!(
            purge.contains("SEARCH records USING INTEGER PRIMARY KEY (rowid=?)"),
            "{purge}"
        );
        store.close().await;
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
