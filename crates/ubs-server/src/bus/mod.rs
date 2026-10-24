//! How push events reach WebSocket connections.
//!
//! Store writes return the events they produced; once the write has
//! committed, the bus hands them to the [`Hub`], which fans them out to the
//! connections. With SQLite the server is one process, so that is a function
//! call.
//!
//! With a remote store, other servers write to the same accounts, so the bus
//! also follows the store's event stream and delivers their writes' events
//! (not this server's own, which it delivered already). Events sent while the
//! stream reconnects are lost; devices catch up on their next sync.

use std::sync::{Arc, Weak};
use std::time::Duration;

use ubs_store_proto::client::StoreClient;

use crate::push::{Event, Hub};
use crate::store::Store;

#[derive(Clone)]
pub struct Bus {
    /// Weak, because the hub lives in the same `AppState` as the bus.
    hub: Weak<Hub>,
}

impl Bus {
    /// A bus delivering to `hub`, following `store`'s other writers if it has any.
    pub fn start(hub: &Arc<Hub>, store: &Store) -> Bus {
        let bus = Bus {
            hub: Arc::downgrade(hub),
        };
        if let Store::Remote(remote) = store {
            tokio::spawn(follow(remote.client().clone(), bus.hub.clone()));
        }
        bus
    }

    /// Delivers events from a write that has committed.
    pub async fn publish(&self, events: Vec<Event>) {
        let Some(hub) = self.hub.upgrade() else {
            return;
        };
        for event in events {
            hub.dispatch(event);
        }
    }
}

/// Delivers the events of other servers' writes, reconnecting until the hub is gone.
async fn follow(client: StoreClient, hub: Weak<Hub>) {
    let me = client.replica();
    while hub.strong_count() > 0 {
        let followed = client
            .follow_events(|published| {
                if published.origin == Some(me) {
                    return;
                }
                if let Some(hub) = hub.upgrade() {
                    for event in published.events {
                        hub.dispatch(event);
                    }
                }
            })
            .await;
        if let Err(e) = followed {
            tracing::warn!(error = %e, "store event stream lost; reconnecting");
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}
