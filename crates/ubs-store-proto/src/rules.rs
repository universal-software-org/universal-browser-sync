//! Storage rules every backend applies the same way.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ubs_proto::RecordUpload;

use crate::{AccountLimits, DefaultLimits, StoreError};

/// Storage charged per record on top of its payload, for the row and its ID.
/// Without it, empty tombstones would be free and could fill the database.
pub const RECORD_OVERHEAD_BYTES: i64 = 128;

/// The timestamp for a new write: now, but strictly after anything the account
/// has already been given, so `modified` stays monotonic across clock steps.
pub fn next_modified(now_ms: i64, account_last: i64) -> i64 {
    now_ms.max(account_last + 1)
}

/// Bytes a batch charges against the quota: payloads plus per-record overhead.
pub fn batch_cost(batch: &[RecordUpload]) -> i64 {
    let payload: i64 = batch.iter().map(|r| r.payload.len() as i64).sum();
    payload + RECORD_OVERHEAD_BYTES * batch.len() as i64
}

/// The account's usage after a write that adds `added` bytes and replaces
/// `replaced`. Shrinking writes (deletions, smaller records) are always allowed.
pub fn usage_after(used: i64, replaced: i64, added: i64, quota: i64) -> Result<i64, StoreError> {
    let after = used - replaced + added;
    if added > replaced && after > quota {
        return Err(StoreError::QuotaExceeded);
    }
    Ok(after)
}

impl AccountLimits {
    pub fn quota_bytes(&self, defaults: &DefaultLimits) -> i64 {
        self.quota_bytes.unwrap_or(defaults.quota_bytes)
    }

    pub fn denied_collections<'a>(&'a self, defaults: &'a DefaultLimits) -> &'a [String] {
        self.denied_collections
            .as_deref()
            .unwrap_or(&defaults.denied_collections)
    }

    pub fn retention_days(&self, defaults: &DefaultLimits) -> u32 {
        self.retention_days.unwrap_or(defaults.retention_days)
    }

    pub fn max_file_bytes(&self, defaults: &DefaultLimits) -> i64 {
        self.max_file_bytes.unwrap_or(defaults.max_file_bytes)
    }
}

/// The largest `max_file_bytes` a server or account may have: a cap chosen to stay clear of
/// 32-bit sizes in browsers' download code, not a limit of the protocol or the server, which
/// keep one chunk in memory at a time. The server and CLI are tested at 2 GiB.
pub const MAX_FILE_BYTES_CEILING: i64 = 2 * 1024 * 1024 * 1024;

/// What a file of `size` bytes charges against the quota while it waits: its sealed chunks,
/// plus the per-record overhead for its row.
pub fn blob_cost(size: u64) -> i64 {
    let chunks = ubs_proto::file_chunk_count(size);
    (size + chunks * ubs_proto::FILE_CHUNK_OVERHEAD) as i64 + RECORD_OVERHEAD_BYTES
}

/// Refuses a file over the account's limit (which may be 0: no files at all).
pub fn check_file_size(size: u64, max_file_bytes: i64) -> Result<(), StoreError> {
    if max_file_bytes <= 0 || size > max_file_bytes as u64 {
        return Err(StoreError::FileTooLarge);
    }
    Ok(())
}

/// Refuses a write that adds `added` bytes and replaces `replaced` to a
/// collection the account may not grow. Shrinking writes (deletions, smaller
/// records) are still allowed, so what is stored can be cleared or left to expire.
pub fn check_collection(
    denied: &[String],
    collection: &str,
    replaced: i64,
    added: i64,
) -> Result<(), StoreError> {
    if added > replaced && denied.iter().any(|d| d == collection) {
        return Err(StoreError::CollectionDenied);
    }
    Ok(())
}

/// A record's time to live, at most the account's retention.
pub fn clamp_ttl(ttl_secs: Option<u32>, retention_days: u32) -> Option<u32> {
    let max = retention_days.saturating_mul(24 * 3600);
    ttl_secs.map(|ttl| ttl.min(max))
}

/// How long a throttle counts attempts before starting over.
pub const THROTTLE_WINDOW: Duration = Duration::from_secs(60);
/// Bound on tracked keys, so a flood of made-up logins can't grow the map without limit.
pub const THROTTLE_MAX_KEYS: usize = 100_000;
/// When the map is full of live windows, this many of the oldest are dropped at once,
/// so the cost of finding them is spread over many new keys.
const THROTTLE_EVICT: usize = THROTTLE_MAX_KEYS / 10;

/// Counts attempts per key (a login, an account, invite codes as a whole) in
/// fixed one-minute windows. It lives with the store, so every server sharing
/// the store counts together: guesses spread over servers and addresses still
/// meet one limit.
///
/// A key is tracked whether or not the login behind it exists, so the throttle
/// reveals nothing about which accounts do. The cost is that someone can keep a
/// victim's login throttled by failing on purpose.
#[derive(Default)]
pub struct Throttle {
    attempts: Mutex<HashMap<String, (u32, Instant)>>,
}

impl Throttle {
    /// Reserves an attempt for `key`, or answers false once the window's `max`
    /// are used up. Counting here, before the slow check, is what stops parallel
    /// guesses from all passing a check that only looks at earlier failures.
    /// An attempt that succeeds is returned through [`give_back`](Self::give_back).
    pub fn take(&self, key: &str, max: u32) -> bool {
        let mut map = self.attempts.lock().expect("throttle lock");
        if map.len() >= THROTTLE_MAX_KEYS && !map.contains_key(key) {
            map.retain(|_, (_, since)| since.elapsed() < THROTTLE_WINDOW);
            if map.len() >= THROTTLE_MAX_KEYS {
                // Full of live windows: a flood. Refusing new keys would lock out
                // every real user and sign-up, so forget the oldest windows instead.
                // That gives a flooder back a few guesses per hundred thousand
                // requests, nothing more.
                let mut started: Vec<Instant> = map.values().map(|(_, since)| *since).collect();
                let (_, cutoff, _) = started.select_nth_unstable(THROTTLE_EVICT);
                let cutoff = *cutoff;
                map.retain(|_, (_, since)| *since > cutoff);
            }
        }
        let entry = map.entry(key.to_owned()).or_insert((0, Instant::now()));
        if entry.1.elapsed() >= THROTTLE_WINDOW {
            *entry = (0, Instant::now());
        }
        if entry.0 >= max.max(1) {
            return false;
        }
        entry.0 += 1;
        true
    }

    /// Returns one attempt that succeeded, so only failures count.
    pub fn give_back(&self, key: &str) {
        let mut map = self.attempts.lock().expect("throttle lock");
        if let Some(entry) = map.get_mut(key) {
            entry.0 = entry.0.saturating_sub(1);
        }
    }

    /// Forgets keys whose window has passed; called periodically.
    pub fn prune(&self) {
        self.attempts
            .lock()
            .expect("throttle lock")
            .retain(|_, (_, since)| since.elapsed() < THROTTLE_WINDOW);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(len: usize) -> RecordUpload {
        RecordUpload {
            id: "a".into(),
            schema: 1,
            deleted: len == 0,
            payload: vec![0; len],
            ttl_secs: None,
        }
    }

    #[test]
    fn modified_is_monotonic() {
        assert_eq!(next_modified(1_000, 5), 1_000);
        assert_eq!(next_modified(1_000, 1_000), 1_001);
        // The clock stepped back: keep counting up from the last timestamp.
        assert_eq!(next_modified(900, 1_000), 1_001);
    }

    #[test]
    fn tombstones_are_not_free() {
        assert_eq!(batch_cost(&[record(0)]), RECORD_OVERHEAD_BYTES);
        assert_eq!(
            batch_cost(&[record(10), record(0)]),
            10 + 2 * RECORD_OVERHEAD_BYTES
        );
    }

    #[test]
    fn quota_blocks_only_growth() {
        assert_eq!(usage_after(50, 0, 50, 100).unwrap(), 100);
        assert_eq!(usage_after(50, 0, 51, 100), Err(StoreError::QuotaExceeded));
        // Over quota already, but this write shrinks usage: allowed.
        assert_eq!(usage_after(200, 80, 30, 100).unwrap(), 150);
    }

    #[test]
    fn limits_fall_back_to_defaults() {
        let defaults = DefaultLimits {
            quota_bytes: 100,
            denied_collections: vec!["history".into()],
            retention_days: 90,
            max_file_bytes: 25,
        };
        let none = AccountLimits::default();
        assert_eq!(none.quota_bytes(&defaults), 100);
        assert_eq!(none.denied_collections(&defaults), ["history"]);
        assert_eq!(none.retention_days(&defaults), 90);
        assert_eq!(none.max_file_bytes(&defaults), 25);
        let own = AccountLimits {
            quota_bytes: Some(5),
            denied_collections: Some(vec![]),
            retention_days: Some(365),
            max_file_bytes: Some(0),
        };
        assert_eq!(own.quota_bytes(&defaults), 5);
        assert!(own.denied_collections(&defaults).is_empty());
        assert_eq!(own.retention_days(&defaults), 365);
        assert_eq!(own.max_file_bytes(&defaults), 0);
    }

    #[test]
    fn file_limits() {
        assert_eq!(check_file_size(10, 10), Ok(()));
        assert_eq!(check_file_size(11, 10), Err(StoreError::FileTooLarge));
        assert_eq!(
            check_file_size(0, 0),
            Err(StoreError::FileTooLarge),
            "0 is off"
        );
        // Each 1 MiB chunk carries 41 bytes of envelope; an empty file is one empty chunk.
        let mib = ubs_proto::FILE_CHUNK_LEN;
        assert_eq!(blob_cost(0), 41 + RECORD_OVERHEAD_BYTES);
        assert_eq!(
            blob_cost(mib + 1),
            (mib + 1 + 2 * 41) as i64 + RECORD_OVERHEAD_BYTES
        );
    }

    #[test]
    fn denied_collections_may_only_shrink() {
        let denied = ["history".to_owned()];
        assert_eq!(
            check_collection(&denied, "history", 0, 10),
            Err(StoreError::CollectionDenied)
        );
        assert_eq!(check_collection(&denied, "history", 300, 128), Ok(()));
        assert_eq!(check_collection(&denied, "tabs", 0, 10), Ok(()));
    }

    #[test]
    fn ttl_is_clamped_to_retention() {
        assert_eq!(clamp_ttl(Some(100 * 86_400), 90), Some(90 * 86_400));
        assert_eq!(clamp_ttl(Some(60), 90), Some(60));
        // Records kept forever stay so: bookmarks have no TTL.
        assert_eq!(clamp_ttl(None, 90), None);
        assert_eq!(clamp_ttl(Some(u32::MAX), u32::MAX), Some(u32::MAX));
    }

    /// Moves every window of `t` a minute into the past.
    fn age(t: &Throttle) {
        for (_, since) in t.attempts.lock().unwrap().values_mut() {
            *since = since
                .checked_sub(THROTTLE_WINDOW)
                .expect("uptime over a minute");
        }
    }

    #[test]
    fn throttle_counts_attempts_per_key() {
        let t = Throttle::default();
        for _ in 0..3 {
            assert!(t.take("a", 3));
        }
        assert!(!t.take("a", 3));
        assert!(t.take("b", 3), "other keys are unaffected");
        // A success returns its own attempt, not the failures before it.
        t.give_back("a");
        assert!(t.take("a", 3));
        assert!(!t.take("a", 3));
        // A new window starts after a minute.
        age(&t);
        assert!(t.take("a", 3));
    }

    #[test]
    fn a_flood_of_keys_neither_grows_the_map_nor_locks_anyone_out() {
        let t = Throttle::default();
        for i in 0..THROTTLE_MAX_KEYS {
            assert!(t.take(&format!("login:bot{i}"), 3));
        }
        // New keys still get their attempts; the oldest windows make room.
        assert!(t.take("invite", 3));
        assert!(t.take("login:someone", 3));
        let map = t.attempts.lock().unwrap();
        assert!(map.len() <= THROTTLE_MAX_KEYS);
        assert!(map.len() > THROTTLE_MAX_KEYS - THROTTLE_EVICT - 2);
        assert!(map.contains_key("invite") && !map.contains_key("login:bot0"));
        drop(map);
        // Once the window has passed, pruning frees the space.
        age(&t);
        t.prune();
        assert!(t.attempts.lock().unwrap().is_empty());
    }
}
