use uuid::Uuid;

use super::{PgStore, lock_account};
use crate::error::ApiResult;
use crate::maintenance::TOMBSTONE_RETENTION_DAYS;
use crate::store::{AccountSummary, OpsStore, PurgeReport, Totals};

const ACCOUNTS_PER_PASS: i64 = 500;

impl OpsStore for PgStore {
    async fn ping(&self) -> bool {
        sqlx::query("SELECT 1").execute(&self.pool).await.is_ok()
    }

    async fn totals(&self) -> ApiResult<Totals> {
        let (accounts, devices, stored_bytes): (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM accounts), (SELECT count(*) FROM devices),
                    (SELECT coalesce(sum(used_bytes), 0)::bigint FROM accounts)",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(Totals {
            accounts,
            devices,
            stored_bytes,
        })
    }

    async fn purge(&self) -> ApiResult<PurgeReport> {
        let db = &self.pool;
        let mut report = PurgeReport::default();
        // Records go per account under the account lock, so storage accounting
        // cannot race an upload of the same records.
        loop {
            let accounts: Vec<Uuid> = sqlx::query_scalar(
                "SELECT DISTINCT account_id FROM records
                 WHERE ttl_expires < now() OR (deleted AND modified < (extract(epoch FROM now() - make_interval(days => $1)) * 1000)::bigint)
                 LIMIT $2",
            )
            .bind(TOMBSTONE_RETENTION_DAYS)
            .bind(ACCOUNTS_PER_PASS)
            .fetch_all(db)
            .await?;
            if accounts.is_empty() {
                break;
            }
            for account in accounts {
                let mut tx = db.begin().await?;
                lock_account(&mut tx, account).await?;
                // Purged tombstones advance each collection's marker, which
                // tells devices that were away longer to re-read everything.
                let (count, bytes): (i64, i64) = sqlx::query_as(
                    "WITH gone AS (
                         DELETE FROM records
                         WHERE account_id = $1 AND (ttl_expires < now()
                            OR (deleted AND modified < (extract(epoch FROM now() - make_interval(days => $2)) * 1000)::bigint))
                         RETURNING collection, deleted, modified, octet_length(payload) + $3 AS n
                     ), marked AS (
                         UPDATE collections c
                         SET tombstones_purged_until = greatest(c.tombstones_purged_until, g.newest)
                         FROM (SELECT collection, max(modified) AS newest FROM gone WHERE deleted GROUP BY collection) g
                         WHERE c.account_id = $1 AND c.name = g.collection
                     )
                     SELECT count(*), coalesce(sum(n), 0)::bigint FROM gone",
                )
                .bind(account)
                .bind(TOMBSTONE_RETENTION_DAYS)
                .bind(crate::RECORD_OVERHEAD_BYTES)
                .fetch_one(&mut *tx)
                .await?;
                sqlx::query(
                    "UPDATE accounts SET used_bytes = greatest(used_bytes - $2, 0) WHERE id = $1",
                )
                .bind(account)
                .bind(bytes)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                report.records += count as u64;
            }
        }
        report.commands = sqlx::query("DELETE FROM commands WHERE expires_at < now()")
            .execute(db)
            .await?
            .rows_affected();
        report.pairing_channels =
            sqlx::query("DELETE FROM pairing_channels WHERE expires_at < now()")
                .execute(db)
                .await?
                .rows_affected();
        sqlx::query("DELETE FROM invites WHERE expires_at < now() AND used_by IS NULL")
            .execute(db)
            .await?;
        Ok(report)
    }

    async fn insert_invite(&self, code_hash: &[u8], days: u32) -> ApiResult<()> {
        sqlx::query(
            "INSERT INTO invites (code_hash, expires_at) VALUES ($1, now() + make_interval(days => $2))",
        )
        .bind(code_hash)
        .bind(days as i32)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn set_quota(&self, login: &str, bytes: Option<i64>) -> ApiResult<bool> {
        let updated = sqlx::query("UPDATE accounts SET quota_bytes = $2 WHERE login = $1")
            .bind(login)
            .bind(bytes)
            .execute(&self.pool)
            .await?;
        Ok(updated.rows_affected() == 1)
    }

    async fn list_accounts(&self) -> ApiResult<Vec<AccountSummary>> {
        let rows: Vec<(String, i64, i64, Option<i64>, String)> = sqlx::query_as(
            "SELECT a.login, (SELECT count(*) FROM devices d WHERE d.account_id = a.id), a.used_bytes, a.quota_bytes,
                    to_char(a.created_at, 'YYYY-MM-DD')
             FROM accounts a ORDER BY a.created_at",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(
                |(login, devices, used_bytes, quota_bytes, created)| AccountSummary {
                    login,
                    devices,
                    used_bytes,
                    quota_bytes,
                    created,
                },
            )
            .collect())
    }

    async fn delete_account_by_login(&self, login: &str) -> ApiResult<bool> {
        let deleted = sqlx::query("DELETE FROM accounts WHERE login = $1")
            .bind(login)
            .execute(&self.pool)
            .await?;
        Ok(deleted.rows_affected() == 1)
    }

    async fn start_sync_epoch(&self, restored: bool) -> ApiResult<bool> {
        // One statement, so replicas starting together agree on one epoch.
        let started: bool = sqlx::query_scalar(
            "WITH started AS (
                 INSERT INTO sync_epoch (epoch) VALUES (gen_random_uuid())
                 ON CONFLICT (only_row) DO UPDATE SET epoch = excluded.epoch WHERE $1
                 RETURNING 1
             ), marked AS (
                 UPDATE collections SET restored_until = last_modified
                 WHERE EXISTS (SELECT 1 FROM started)
             )
             SELECT EXISTS (SELECT 1 FROM started)",
        )
        .bind(restored)
        .fetch_one(&self.pool)
        .await?;
        Ok(started)
    }
}
