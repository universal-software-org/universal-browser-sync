//! The slot an unauthenticated push connection holds while it authenticates.

use std::net::IpAddr;
use std::sync::Arc;

use super::RateLimits;

/// A push connection's slot while it authenticates; the slot is given back
/// when this drops. Shared through the request's extensions, hence `Arc`.
#[derive(Clone)]
pub struct PendingPushSlot(pub Arc<PendingPush>);

pub struct PendingPush {
    pub(super) limits: Arc<RateLimits>,
    pub(super) ip: IpAddr,
}

impl Drop for PendingPush {
    fn drop(&mut self) {
        let mut pending = self.limits.pending_push.lock().expect("pending push lock");
        if let Some(n) = pending.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                pending.remove(&self.ip);
            }
        }
    }
}
