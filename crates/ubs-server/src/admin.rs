//! `ubs-server admin ...`: operator commands that work directly on the database,
//! and the invite codes they hand out.

use data_encoding::BASE32_NOPAD;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use std::io::Write as _;
use std::path::Path;

use anyhow::Context as _;

use crate::store::{LimitsChange, MoveStore, OpsStore, Store};

pub use crate::store::AccountSummary;

/// Characters in a single-use code: 40 bits. Enough because wrong codes are
/// capped server-wide (`Limits::invite_failures_per_minute`) and the code
/// expires; at the default cap, 30 days of guessing finds a given code with
/// odds of about 1 in 400,000.
pub const SINGLE_USE_CODE_LEN: usize = 8;
/// Characters in a generated permanent code (60 bits), and the fewest accepted
/// in `UBS_INVITE_CODES`: it never expires.
pub const PERMANENT_CODE_LEN: usize = 12;

/// Invite codes are compared ignoring case, spaces and dashes, so they can be
/// read aloud, retyped and pasted with or without their grouping.
fn normalize_invite(code: &str) -> String {
    code.chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// What is stored or configured in place of an invite code: an HMAC keyed with
/// the server secret, which the database never holds. Codes are short, so a
/// plain hash would let anyone with a copy of the database try every code
/// offline.
pub fn invite_hash(server_secret: &[u8], code: &str) -> [u8; 32] {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(server_secret)
        .expect("HMAC accepts any key length");
    mac.update(b"ubs/invite\0");
    mac.update(normalize_invite(code).as_bytes());
    mac.finalize().into_bytes().into()
}

/// A random code of `len` base32 characters, in groups of four (`ABCD-EFGH`),
/// in the recovery key's alphabet.
pub fn new_invite_code(len: usize) -> String {
    let mut raw = vec![0u8; (len * 5).div_ceil(8)];
    getrandom::fill(&mut raw).expect("system random number generator");
    BASE32_NOPAD.encode(&raw).as_bytes()[..len]
        .chunks(4)
        .map(|c| std::str::from_utf8(c).expect("base32 is ASCII"))
        .collect::<Vec<_>>()
        .join("-")
}

/// Hashes a permanent code from `UBS_INVITE_CODES`, refusing weak ones.
pub fn permanent_invite_hash(server_secret: &[u8], code: &str) -> anyhow::Result<[u8; 32]> {
    let normalized = normalize_invite(code);
    anyhow::ensure!(
        !normalized.contains("CHANGEME"),
        "UBS_INVITE_CODES still has the placeholder from .env.example"
    );
    anyhow::ensure!(
        normalized.chars().count() >= PERMANENT_CODE_LEN,
        "each code in UBS_INVITE_CODES needs at least {PERMANENT_CODE_LEN} characters \
         (dashes and spaces don't count); generate one with `ubs-server admin generate-invite-code`"
    );
    Ok(invite_hash(server_secret, code))
}

/// Whether `hash` is one of `codes`, comparing every byte of each so the time
/// taken says nothing about how close a guess came.
pub fn is_permanent_invite(codes: &[[u8; 32]], hash: &[u8; 32]) -> bool {
    codes.iter().fold(false, |found, code| {
        let diff = code.iter().zip(hash).fold(0u8, |d, (a, b)| d | (a ^ b));
        found | (diff == 0)
    })
}

/// Creates single-use invite codes valid for `days`. Only their keyed hashes
/// are stored, so they stop working if the server secret changes.
pub async fn create_invites(
    store: &Store,
    server_secret: &[u8],
    count: u32,
    days: u32,
) -> anyhow::Result<Vec<String>> {
    anyhow::ensure!(days > 0, "--days must be at least 1");
    let mut codes = Vec::new();
    for _ in 0..count {
        let code = new_invite_code(SINGLE_USE_CODE_LEN);
        store
            .insert_invite(&invite_hash(server_secret, &code), days)
            .await?;
        codes.push(code);
    }
    Ok(codes)
}

/// Changes an account's limits (quota, denied collections, retention).
pub async fn set_limits(store: &Store, login: &str, change: &LimitsChange) -> anyhow::Result<()> {
    let updated = store
        .set_limits(&login.trim().to_lowercase(), change)
        .await?;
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

/// Starts a new sync epoch, for after restoring a backup that isn't marked as
/// one (a copy of the data directory, a snapshot, a full dump): devices that
/// had synced past the restored state upload what it lacks. With `login`, for
/// that account only.
pub async fn restored(store: &Store, login: Option<&str>) -> anyhow::Result<()> {
    match login {
        Some(login) => {
            let found = store
                .start_account_epoch(&login.trim().to_lowercase())
                .await?;
            anyhow::ensure!(found, "no account with login {login}");
        }
        None => {
            store.start_sync_epoch(true).await?;
        }
    }
    Ok(())
}

pub async fn set_frozen(store: &Store, login: &str, frozen: bool) -> anyhow::Result<()> {
    let found = store.set_frozen(&normalize_login(login), frozen).await?;
    anyhow::ensure!(found, "no account with login {login}");
    Ok(())
}

pub async fn export_account(store: &Store, login: &str, out: &Path) -> anyhow::Result<()> {
    let export = store
        .export_account(&normalize_login(login))
        .await?
        .with_context(|| format!("no account with login {login}"))?;
    let mut bytes = Vec::new();
    ciborium::into_writer(&export, &mut bytes)?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    // Hashes and ciphertext only, but still nobody else's business.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options
        .open(out)
        .with_context(|| format!("creating {}", out.display()))?;
    file.write_all(&bytes)?;
    Ok(())
}

pub async fn import_account(store: &Store, file: &Path) -> anyhow::Result<()> {
    let bytes = std::fs::read(file).with_context(|| format!("reading {}", file.display()))?;
    let export: ubs_store_proto::AccountExport =
        ciborium::from_reader(bytes.as_slice()).context("not an account export")?;
    store.import_account(&export).await?;
    Ok(())
}

pub async fn mark_moved(store: &Store, login: &str, cell: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        ubs_proto::cell::is_valid(cell),
        "the cell must be c1 to c{}",
        ubs_proto::cell::MAX
    );
    // From a separate process, the server's open push channels hear of it at
    // their next periodic check; the admin API tells them at once.
    let found = store.mark_moved(&normalize_login(login), cell).await?.value;
    anyhow::ensure!(found, "no account with login {login}");
    Ok(())
}

fn normalize_login(login: &str) -> String {
    login.trim().to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &[u8] = b"test-secret-test-secret-test-secret";

    #[test]
    fn codes_have_the_promised_length_and_alphabet() {
        for (len, shown) in [
            (SINGLE_USE_CODE_LEN, "XXXX-XXXX"),
            (PERMANENT_CODE_LEN, "XXXX-XXXX-XXXX"),
        ] {
            let code = new_invite_code(len);
            assert_eq!(code.len(), shown.len(), "{code}");
            assert_eq!(code.matches('-').count(), shown.matches('-').count());
            assert!(
                code.chars()
                    .all(|c| c == '-' || c.is_ascii_uppercase() || ('2'..='7').contains(&c))
            );
        }
    }

    #[test]
    fn codes_match_ignoring_case_spaces_and_dashes() {
        let code = new_invite_code(SINGLE_USE_CODE_LEN);
        let typed = format!(" {} ", code.to_lowercase().replace('-', " "));
        assert_eq!(invite_hash(SECRET, &typed), invite_hash(SECRET, &code));
        assert_ne!(
            invite_hash(SECRET, &new_invite_code(8)),
            invite_hash(SECRET, &code)
        );
    }

    #[test]
    fn hashes_depend_on_the_server_secret() {
        // Without the secret, a copy of the database can't be used to try codes offline.
        assert_ne!(
            invite_hash(SECRET, "ABCD-EFGH"),
            invite_hash(b"another-secret", "ABCD-EFGH")
        );
    }

    #[test]
    fn permanent_codes_must_be_strong() {
        assert!(permanent_invite_hash(SECRET, &new_invite_code(PERMANENT_CODE_LEN)).is_ok());
        assert!(permanent_invite_hash(SECRET, &new_invite_code(SINGLE_USE_CODE_LEN)).is_err());
        assert!(permanent_invite_hash(SECRET, "change-me-change-me").is_err());
        // Dashes don't count towards the length.
        assert!(permanent_invite_hash(SECRET, "abcd-efgh-ijk").is_err());
        assert!(permanent_invite_hash(SECRET, "abcd-efgh-ijkl").is_ok());
    }

    #[test]
    fn permanent_codes_are_looked_up_by_hash() {
        let codes = [
            invite_hash(SECRET, "first-code-aa"),
            invite_hash(SECRET, "second-code-b"),
        ];
        assert!(is_permanent_invite(
            &codes,
            &invite_hash(SECRET, "SECOND-CODE-B")
        ));
        assert!(!is_permanent_invite(
            &codes,
            &invite_hash(SECRET, "third-code-cc")
        ));
        assert!(!is_permanent_invite(&[], &invite_hash(SECRET, "anything")));
    }
}
