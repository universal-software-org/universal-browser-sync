//! `ubs-server admin ...`: operator commands that work directly on the database.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};

use crate::store::{OpsStore, Store};

pub use crate::store::AccountSummary;

pub fn invite_hash(code: &str) -> Vec<u8> {
    Sha256::digest(code.trim().as_bytes()).to_vec()
}

/// Creates single-use invite codes valid for `days`. Only their hashes are stored.
pub async fn create_invites(store: &Store, count: u32, days: u32) -> anyhow::Result<Vec<String>> {
    let mut codes = Vec::new();
    for _ in 0..count {
        let mut raw = [0u8; 16];
        OsRng.fill_bytes(&mut raw);
        let code = URL_SAFE_NO_PAD.encode(raw);
        store.insert_invite(&invite_hash(&code), days).await?;
        codes.push(code);
    }
    Ok(codes)
}

/// Sets an account's storage quota; `None` restores the server default.
pub async fn set_quota(store: &Store, login: &str, bytes: Option<i64>) -> anyhow::Result<()> {
    let updated = store.set_quota(&login.trim().to_lowercase(), bytes).await?;
    anyhow::ensure!(updated, "no account with login {login}");
    Ok(())
}

pub async fn list_accounts(store: &Store) -> anyhow::Result<Vec<AccountSummary>> {
    Ok(store.list_accounts().await?)
}

pub async fn delete_account(store: &Store, login: &str) -> anyhow::Result<()> {
    let deleted = store
        .delete_account_by_login(&login.trim().to_lowercase())
        .await?;
    anyhow::ensure!(deleted, "no account with login {login}");
    Ok(())
}
