//! Background cleanup: expired records, commands and pairing channels, and
//! very old tombstones. Safe to run on every replica at once.

use std::time::Duration;

use sqlx::PgPool;
use uuid::Uuid;

use crate::AppState;

/// Tombstones tell devices that were offline what was deleted. A device away
/// for longer than this may resurrect a deleted item.
pub const TOMBSTONE_RETENTION_DAYS: i32 = 365;
const ACCOUNTS_PER_PASS: i64 = 500;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PurgeReport {
    pub records: u64,
    pub commands: u64,
    pub pairing_channels: u64,
}

pub fn spawn(state: AppState, every: Duration) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        loop {
            tick.tick().await;
            match purge(&state.db).await {
                Ok(r) if r != PurgeReport::default() => tracing::info!(?r, "purged expired data"),
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "purge failed"),
            }
            state.limits.prune();
        }
    });
}

pub async fn purge(db: &PgPool) -> anyhow::Result<PurgeReport> {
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
            sqlx::query("SELECT 1 FROM accounts WHERE id = $1 FOR NO KEY UPDATE")
                .bind(account)
                .execute(&mut *tx)
                .await?;
            let (count, bytes): (i64, i64) = sqlx::query_as(
                "WITH gone AS (
                     DELETE FROM records
                     WHERE account_id = $1 AND (ttl_expires < now()
                        OR (deleted AND modified < (extract(epoch FROM now() - make_interval(days => $2)) * 1000)::bigint))
                     RETURNING octet_length(payload) + $3 AS n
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
    report.pairing_channels = sqlx::query("DELETE FROM pairing_channels WHERE expires_at < now()")
        .execute(db)
        .await?
        .rows_affected();
    sqlx::query("DELETE FROM invites WHERE expires_at < now() AND used_by IS NULL")
        .execute(db)
        .await?;
    Ok(report)
}
