//! `ubs-server admin ...`: operator commands that work directly on the database.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

pub fn invite_hash(code: &str) -> Vec<u8> {
    Sha256::digest(code.trim().as_bytes()).to_vec()
}

/// Creates single-use invite codes valid for `days`. Only their hashes are stored.
pub async fn create_invites(db: &PgPool, count: u32, days: u32) -> anyhow::Result<Vec<String>> {
    let mut codes = Vec::new();
    for _ in 0..count {
        let mut raw = [0u8; 16];
        OsRng.fill_bytes(&mut raw);
        let code = URL_SAFE_NO_PAD.encode(raw);
        sqlx::query("INSERT INTO invites (code_hash, expires_at) VALUES ($1, now() + make_interval(days => $2))")
            .bind(invite_hash(&code))
            .bind(days as i32)
            .execute(db)
            .await?;
        codes.push(code);
    }
    Ok(codes)
}

/// Sets an account's storage quota; `None` restores the server default.
pub async fn set_quota(db: &PgPool, login: &str, bytes: Option<i64>) -> anyhow::Result<()> {
    let updated = sqlx::query("UPDATE accounts SET quota_bytes = $2 WHERE login = $1")
        .bind(login.trim().to_lowercase())
        .bind(bytes)
        .execute(db)
        .await?;
    anyhow::ensure!(
        updated.rows_affected() == 1,
        "no account with login {login}"
    );
    Ok(())
}

#[derive(Debug)]
pub struct AccountSummary {
    pub login: String,
    pub devices: i64,
    pub used_bytes: i64,
    pub quota_bytes: Option<i64>,
    pub created: String,
}

pub async fn list_accounts(db: &PgPool) -> anyhow::Result<Vec<AccountSummary>> {
    let rows: Vec<(String, i64, i64, Option<i64>, String)> = sqlx::query_as(
        "SELECT a.login, (SELECT count(*) FROM devices d WHERE d.account_id = a.id), a.used_bytes, a.quota_bytes,
                to_char(a.created_at, 'YYYY-MM-DD')
         FROM accounts a ORDER BY a.created_at",
    )
    .fetch_all(db)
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

pub async fn delete_account(db: &PgPool, login: &str) -> anyhow::Result<()> {
    let deleted = sqlx::query("DELETE FROM accounts WHERE login = $1")
        .bind(login.trim().to_lowercase())
        .execute(db)
        .await?;
    anyhow::ensure!(
        deleted.rows_affected() == 1,
        "no account with login {login}"
    );
    Ok(())
}
