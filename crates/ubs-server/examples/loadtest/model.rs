//! The parts of the extension's behaviour that need no server: the changes the
//! push channel brought (`extension/src/sync/offers.ts`), which record a tab
//! change uploads (`extension/src/collections/tabs.ts`) and how long to wait
//! before reconnecting (`extension/src/background/push.ts`).

use std::time::Duration;

use ubs_proto::RecordChange;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub since: i64,
    pub last_modified: i64,
    pub epoch: String,
    pub records: usize,
}

impl From<&RecordChange> for Offer {
    fn from(change: &RecordChange) -> Self {
        Offer {
            since: change.since,
            last_modified: change.page.last_modified,
            epoch: change.page.epoch.clone(),
            records: change.page.records.len(),
        }
    }
}

/// What one collection has heard since its last sync: `None` if nothing,
/// `Some(None)` if something wasn't brought along, so it has to be pulled.
pub type News = Option<Option<Offer>>;

/// More records than this are better pulled.
const MAX_OFFERED: usize = 500;

/// Adds what the channel brought, joined with what it brought before.
pub fn offer(news: &mut News, next: Offer) {
    *news = Some(match news.take() {
        None => Some(next),
        Some(before) => before.and_then(|before| join(before, next)),
    });
}

/// Both changes as one, as a single pull would get them; `None` if they don't
/// follow on each other.
fn join(first: Offer, second: Offer) -> Option<Offer> {
    let records = first.records + second.records;
    let follows = second.since == first.last_modified && second.epoch == first.epoch;
    (follows && records <= MAX_OFFERED).then_some(Offer {
        since: first.since,
        records,
        ..second
    })
}

/// Changes to a snapshot before the next one (`MAX_CHANGES`).
pub const MAX_CHANGES: usize = 64;
/// A sealed change record's size.
pub const CHANGE_LEN: usize = 550;

/// Which change since the snapshot is uploaded next; `None` for a new snapshot.
pub fn next_change(changes: usize, snapshot_len: usize) -> Option<usize> {
    let next = changes + 1;
    // Whoever looks at the tabs downloads the snapshot and its changes.
    let worth_it = CHANGE_LEN <= snapshot_len / 2 && next * CHANGE_LEN <= 2 * snapshot_len;
    (next <= MAX_CHANGES && worth_it).then_some(next)
}

/// The wait before the `failures`th attempt in a row to reconnect, counting
/// from 1. `random` is from 0 to 1.
pub fn reconnect_delay(failures: usize, random: f64) -> Duration {
    const BACKOFF: [f64; 6] = [1.0, 2.0, 5.0, 10.0, 30.0, 60.0];
    let base = BACKOFF[failures.saturating_sub(1).min(BACKOFF.len() - 1)];
    // The first attempts after a server restart are what needs spreading.
    let jitter = if failures == 1 {
        0.5 + 4.5 * random
    } else {
        0.75 + 0.5 * random
    };
    Duration::from_secs_f64(base * jitter)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(since: i64, last_modified: i64, records: usize) -> Offer {
        Offer {
            since,
            last_modified,
            epoch: "e".into(),
            records,
        }
    }

    #[test]
    fn changes_that_follow_on_each_other_join() {
        let mut news = None;
        offer(&mut news, change(1, 2, 3));
        offer(&mut news, change(2, 5, 1));
        assert_eq!(news, Some(Some(change(1, 5, 4))));
    }

    #[test]
    fn a_gap_or_too_many_records_need_a_pull() {
        for second in [change(3, 5, 1), change(2, 5, 500)] {
            let mut news = None;
            offer(&mut news, change(1, 2, 1));
            offer(&mut news, second);
            assert_eq!(news, Some(None));
            offer(&mut news, change(5, 6, 1));
            assert_eq!(news, Some(None), "stays a pull");
        }
    }

    #[test]
    fn a_snapshot_follows_64_changes() {
        assert_eq!(next_change(0, 24 * 1024), Some(1));
        assert_eq!(next_change(63, 24 * 1024), Some(64));
        assert_eq!(next_change(64, 24 * 1024), None);
    }

    #[test]
    fn a_small_snapshot_is_renewed_sooner() {
        assert_eq!(next_change(0, 1000), None, "a change over half of it");
        assert_eq!(next_change(6, 2000), Some(7));
        assert_eq!(next_change(7, 2000), None, "changes over twice it");
    }

    #[test]
    fn the_first_reconnect_is_spread_widest() {
        let secs = |n, r| reconnect_delay(n, r).as_secs_f64();
        assert_eq!((secs(1, 0.0), secs(1, 1.0)), (0.5, 5.0));
        assert_eq!((secs(2, 0.0), secs(2, 1.0)), (1.5, 2.5));
        assert_eq!(secs(20, 0.5), 60.0);
    }
}
