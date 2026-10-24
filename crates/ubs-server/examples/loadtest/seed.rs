//! Creates load-test users directly in the database.
//!
//! Signing up thousands of accounts through the API would spend minutes in
//! Argon2 on both ends, and sign-up isn't what is being measured. The rows
//! written here are the ones sign-up, login and a first sync would leave.

use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use uuid::Uuid;

use ubs_server::RECORD_OVERHEAD_BYTES;

/// The auth key every seeded account accepts, for the login stage.
pub const AUTH_KEY: [u8; 32] = [7; 32];
const USERS_PER_BATCH: usize = 250;
const RECORD_BYTES: usize = 256;
const TABS_BYTES: usize = 1024;

pub struct SeedConfig {
    pub run: String,
    pub cell: String,
    pub devices_per_user: usize,
    pub history: usize,
    pub bookmarks: usize,
}

pub struct SeededDevice {
    pub id: Uuid,
    pub token: String,
}

pub struct SeededUser {
    pub index: usize,
    pub login: String,
    pub devices: Vec<SeededDevice>,
    /// Last-modified time of each collection after seeding: where a device
    /// that is already in sync starts its cursors.
    pub history: i64,
    pub bookmarks: i64,
    pub tabs: i64,
}

/// Payload bytes: slices of one random buffer. SQLite stores values
/// uncompressed, so their content doesn't matter, only their size.
struct Payloads(Vec<u8>);

impl Payloads {
    fn new() -> Self {
        let mut buf = vec![0u8; 64 * 1024];
        getrandom::fill(&mut buf).expect("system random number generator");
        Payloads(buf)
    }

    fn get(&self, n: usize, len: usize) -> Vec<u8> {
        let start = (n * 7919) % (self.0.len() - len);
        self.0[start..start + len].to_vec()
    }
}

pub fn login(run: &str, index: usize) -> String {
    format!("lt-{run}-{index}@example.com")
}

/// A seeded device's token secret; the token is `<cell>.<secret>`.
fn secret(run: &str, index: usize, device: usize) -> String {
    format!("lt-{run}-{index}-{device}")
}

/// Creates users `from..to`.
pub async fn seed(
    db: &SqlitePool,
    cfg: &SeedConfig,
    auth_hash: &str,
    from: usize,
    to: usize,
) -> anyhow::Result<Vec<SeededUser>> {
    let payloads = Payloads::new();
    let base = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis() as i64
        - 86_400_000;
    let mut users = Vec::with_capacity(to - from);
    let mut start = from;
    while start < to {
        let end = (start + USERS_PER_BATCH).min(to);
        users.extend(seed_batch(db, cfg, auth_hash, &payloads, base, start, end).await?);
        start = end;
    }
    Ok(users)
}

async fn seed_batch(
    db: &SqlitePool,
    cfg: &SeedConfig,
    auth_hash: &str,
    payloads: &Payloads,
    base: i64,
    from: usize,
    to: usize,
) -> anyhow::Result<Vec<SeededUser>> {
    let mut users = Vec::new();
    let (mut acc_ids, mut logins, mut used, mut last) = (vec![], vec![], vec![], vec![]);
    let (mut dev_ids, mut dev_accounts, mut dev_hashes) = (vec![], vec![], vec![]);
    let (mut col_accounts, mut col_names, mut col_last) = (vec![], vec![], vec![]);
    let (mut r_accounts, mut r_cols, mut r_ids, mut r_mod, mut r_payloads) =
        (vec![], vec![], vec![], vec![], vec![]);

    for index in from..to {
        let account_id = Uuid::new_v4();
        let mut bytes = 0i64;
        let mut modified = base;
        let mut add = |collection: &'static str, id: String, payload: Vec<u8>| {
            modified += 1;
            bytes += payload.len() as i64 + RECORD_OVERHEAD_BYTES;
            r_accounts.push(account_id);
            r_cols.push(collection);
            r_ids.push(id);
            r_mod.push(modified);
            r_payloads.push(payload);
            modified
        };
        let mut history = 0;
        for i in 0..cfg.history {
            history = add(
                "history",
                format!("h{i}"),
                payloads.get(index + i, RECORD_BYTES),
            );
        }
        let mut bookmarks = 0;
        for i in 0..cfg.bookmarks {
            bookmarks = add(
                "bookmarks",
                format!("b{i}"),
                payloads.get(index * 3 + i, RECORD_BYTES),
            );
        }
        let mut devices = Vec::new();
        let mut tabs = 0;
        for d in 0..cfg.devices_per_user {
            let id = Uuid::new_v4();
            let secret = secret(&cfg.run, index, d);
            let token = ubs_proto::cell::token(&cfg.cell, &secret);
            tabs = add("tabs", id.to_string(), payloads.get(index + d, TABS_BYTES));
            dev_ids.push(id);
            dev_accounts.push(account_id);
            dev_hashes.push(Sha256::digest(secret.as_bytes()).to_vec());
            devices.push(SeededDevice { id, token });
        }
        for (name, at) in [
            ("history", history),
            ("bookmarks", bookmarks),
            ("tabs", tabs),
        ] {
            if at > 0 {
                col_accounts.push(account_id);
                col_names.push(name);
                col_last.push(at);
            }
        }
        let login = login(&cfg.run, index);
        acc_ids.push(account_id);
        logins.push(login.clone());
        used.push(bytes);
        last.push(modified);
        users.push(SeededUser {
            index,
            login,
            devices,
            history,
            bookmarks,
            tabs,
        });
    }

    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let salt = vec![0u8; 16];
    let wrapped = payloads.get(1, 73);
    for i in 0..acc_ids.len() {
        sqlx::query(
            "INSERT INTO accounts (id, login, auth_hash, recovery_auth_hash, kdf_salt, kdf_m_cost, kdf_t_cost,
                                   kdf_p_cost, wrapped_ak, wrapped_ak_recovery, used_bytes, last_modified, created_at)
             VALUES ($1, $2, $3, $3, $4, 65536, 3, 1, $5, $5, $6, $7, $8)",
        )
        .bind(acc_ids[i])
        .bind(&logins[i])
        .bind(auth_hash)
        .bind(&salt)
        .bind(&wrapped)
        .bind(used[i])
        .bind(last[i])
        .bind(base)
        .execute(&mut *tx)
        .await?;
    }
    let meta = payloads.get(2, 297);
    for i in 0..dev_ids.len() {
        sqlx::query(
            "INSERT INTO devices (id, account_id, token_hash, meta, last_seen) VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(dev_ids[i])
        .bind(dev_accounts[i])
        .bind(&dev_hashes[i])
        .bind(&meta)
        .bind(base)
        .execute(&mut *tx)
        .await?;
    }
    for i in 0..col_accounts.len() {
        sqlx::query(
            "INSERT INTO collections (account_id, name, last_modified) VALUES ($1, $2, $3)",
        )
        .bind(col_accounts[i])
        .bind(col_names[i])
        .bind(col_last[i])
        .execute(&mut *tx)
        .await?;
    }
    for i in 0..r_accounts.len() {
        sqlx::query(
            "INSERT INTO records (account_id, collection, id, modified, schema, deleted, payload)
             VALUES ($1, $2, $3, $4, 1, false, $5)",
        )
        .bind(r_accounts[i])
        .bind(r_cols[i])
        .bind(&r_ids[i])
        .bind(r_mod[i])
        .bind(&r_payloads[i])
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(users)
}
