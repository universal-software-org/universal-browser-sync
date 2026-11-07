//! Background cleanup: expired records, commands and pairing channels, and
//! very old tombstones.

use std::ops::ControlFlow;
use std::time::Duration;

use crate::AppState;
use crate::store::{OpsStore, Store};

pub use crate::store::PurgeReport;

/// Tombstones tell devices that were offline what was deleted. A device away
/// for longer than this learns of purged ones from the collection's
/// `tombstones_purged_until` and re-reads everything instead.
pub const TOMBSTONE_RETENTION_DAYS: i32 = 90;

pub fn spawn(state: AppState, every: Duration) {
    crate::periodic::spawn(Duration::ZERO, every, move || {
        let state = state.clone();
        async move {
            match purge(&state.store).await {
                Ok(r) => {
                    state.metrics.purged(&r);
                    if r != PurgeReport::default() {
                        tracing::info!(?r, "purged expired data");
                    }
                }
                Err(e) => {
                    state.metrics.purge_failed();
                    tracing::warn!(error = format!("{e:#}"), "purge failed");
                }
            }
            state.limits.prune();
            ControlFlow::Continue(())
        }
    });
}

pub async fn purge(store: &Store) -> anyhow::Result<PurgeReport> {
    Ok(store.purge().await?)
}
