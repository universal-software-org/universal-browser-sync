//! How push events reach WebSocket connections.
//!
//! Store writes return the events they produced; once the write has
//! committed, the bus hands them to the [`Hub`], which fans them out to the
//! connections. The server is one process, so that is a function call.

use std::sync::{Arc, Weak};

use crate::push::{Event, Hub};

#[derive(Clone)]
pub struct Bus {
    /// Weak, because the hub lives in the same `AppState` as the bus.
    hub: Weak<Hub>,
}

impl Bus {
    /// A bus delivering to `hub`.
    pub fn start(hub: &Arc<Hub>) -> Bus {
        Bus {
            hub: Arc::downgrade(hub),
        }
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
