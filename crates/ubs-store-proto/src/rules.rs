//! Storage rules every backend applies the same way.

use ubs_proto::RecordUpload;

use crate::StoreError;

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
}
