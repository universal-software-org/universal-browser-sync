//! Storage rules every backend applies the same way.

use ubs_proto::RecordUpload;

use crate::{AccountLimits, DefaultLimits, StoreError};

/// Storage charged per record on top of its payload, for the row and its ID.
/// Without it, empty tombstones would be free and could fill the database.
pub const RECORD_OVERHEAD_BYTES: i64 = 128;

/// Most collections one account may hold at once.
pub const MAX_COLLECTIONS_PER_ACCOUNT: i64 = 64;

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
    let base = used - replaced;
    if added > replaced {
        let after = base.checked_add(added).ok_or(StoreError::QuotaExceeded)?;
        if after > quota {
            return Err(StoreError::QuotaExceeded);
        }
        Ok(after)
    } else {
        Ok(base + added)
    }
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

/// Minimum storage charged per file: an empty file still takes a directory and
/// a chunk file on disk (~8 KiB and two inodes).
pub const MIN_BLOB_COST: i64 = 8 * 1024;

/// What a file of `size` bytes charges against the quota while it waits: its sealed chunks,
/// plus the per-record overhead for its row (at least [`MIN_BLOB_COST`]).
pub fn blob_cost(size: u64) -> i64 {
    let chunks = ubs_proto::file_chunk_count(size);
    let actual = (size + chunks * ubs_proto::FILE_CHUNK_OVERHEAD) as i64 + RECORD_OVERHEAD_BYTES;
    actual.max(MIN_BLOB_COST)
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
        // Overflowing i64 on a growing write is rejected rather than panicking.
        assert_eq!(
            usage_after(i64::MAX - 10, 0, 20, i64::MAX),
            Err(StoreError::QuotaExceeded)
        );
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
        // Each 1 MiB chunk carries 41 bytes of envelope; an empty file is one empty chunk,
        // and tiny files still charge at least 8 KiB for their directory and file on disk.
        let mib = ubs_proto::FILE_CHUNK_LEN;
        assert_eq!(blob_cost(0), 8 * 1024);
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
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_next_modified() {
        let now_ms: i64 = kani::any();
        let account_last: i64 = kani::any();
        kani::assume(account_last < i64::MAX);
        let res = next_modified(now_ms, account_last);
        assert!(res >= now_ms);
        assert!(res > account_last);
    }

    #[kani::proof]
    fn verify_usage_after() {
        let used: i64 = kani::any();
        let replaced: i64 = kani::any();
        let added: i64 = kani::any();
        let quota: i64 = kani::any();
        kani::assume(used >= 0 && replaced >= 0 && replaced <= used && added >= 0 && quota >= 0);

        match usage_after(used, replaced, added, quota) {
            Ok(after) => {
                assert!(after >= 0);
                if added <= replaced {
                    assert!(after <= used);
                } else {
                    assert!(after <= quota);
                }
            }
            Err(StoreError::QuotaExceeded) => {
                assert!(added > replaced);
            }
            Err(_) => unreachable!(),
        }
    }

    #[kani::proof]
    fn verify_blob_cost() {
        let size: u64 = kani::any();
        let size2: u64 = kani::any();
        kani::assume(size <= MAX_FILE_BYTES_CEILING as u64);
        kani::assume(size2 <= MAX_FILE_BYTES_CEILING as u64);
        kani::assume(size <= size2);

        let cost = blob_cost(size);
        let cost2 = blob_cost(size2);
        assert!(cost >= MIN_BLOB_COST);
        assert!(cost as u64 >= size);
        assert!(cost2 >= cost);
    }

    #[kani::proof]
    fn verify_check_file_size() {
        let size: u64 = kani::any();
        let max_file_bytes: i64 = kani::any();

        match check_file_size(size, max_file_bytes) {
            Ok(()) => {
                assert!(max_file_bytes > 0);
                assert!(size <= max_file_bytes as u64);
            }
            Err(StoreError::FileTooLarge) => {
                assert!(max_file_bytes <= 0 || size > max_file_bytes as u64);
            }
            Err(_) => unreachable!(),
        }
    }

    #[kani::proof]
    fn verify_clamp_ttl() {
        let ttl_secs: Option<u32> = kani::any();
        let retention_days: u32 = kani::any();

        let res = clamp_ttl(ttl_secs, retention_days);
        let max = retention_days.saturating_mul(24 * 3600);
        match (ttl_secs, res) {
            (None, None) => {}
            (Some(t), Some(c)) => {
                assert!(c <= t);
                assert!(c <= max);
            }
            _ => unreachable!(),
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn verify_check_collection() {
        let replaced: i64 = kani::any();
        let added: i64 = kani::any();
        let is_denied: bool = kani::any();

        let denied = if is_denied {
            vec!["history".to_owned()]
        } else {
            vec!["tabs".to_owned()]
        };

        match check_collection(&denied, "history", replaced, added) {
            Ok(()) => assert!(added <= replaced || !is_denied),
            Err(StoreError::CollectionDenied) => assert!(added > replaced && is_denied),
            Err(_) => unreachable!(),
        }
    }
}
