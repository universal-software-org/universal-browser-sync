//! How push events travel between server replicas.
//!
//! Store writes return the events they produced; the bus carries them to
//! every replica's [`Hub`], which fans them out to WebSocket connections.

pub(crate) mod pg;

use std::sync::Arc;

use crate::push::{Event, Hub};
use crate::store::Store;

#[derive(Clone)]
pub enum Bus {
    /// Postgres `NOTIFY`. The store sends it inside the writing transaction,
    /// so it is delivered exactly when the write commits, and publishing
    /// afterwards has nothing left to do.
    PgNotify,
}

impl Bus {
    /// Starts feeding `hub` from the bus.
    pub fn start(store: &Store, hub: &Arc<Hub>) -> Bus {
        tokio::spawn(pg::listen(store.pool().clone(), Arc::downgrade(hub)));
        Bus::PgNotify
    }

    /// Delivers events from a write that has committed.
    pub async fn publish(&self, events: Vec<Event>) {
        match self {
            Bus::PgNotify => drop(events),
        }
    }
}
