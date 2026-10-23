//! Postgres `LISTEN/NOTIFY` transport.
//!
//! Writers call [`notify`] inside their transaction. Postgres delivers it only
//! if the transaction commits, and to every server replica, so a client
//! connected to replica B hears about a write that went through replica A.

use std::sync::Weak;
use std::time::Duration;

use sqlx::PgPool;
use sqlx::postgres::PgListener;

use crate::error::ApiResult;
use crate::push::{Event, Hub};

const CHANNEL: &str = "ubs_events";

/// Queues `event` for delivery when `conn`'s transaction commits.
pub(crate) async fn notify(conn: &mut sqlx::PgConnection, event: &Event) -> ApiResult<()> {
    let payload = serde_json::to_string(event).map_err(anyhow::Error::from)?;
    sqlx::query("SELECT pg_notify($1, $2)")
        .bind(CHANNEL)
        .bind(payload)
        .execute(conn)
        .await?;
    Ok(())
}

pub(crate) async fn listen(db: PgPool, hub: Weak<Hub>) {
    let mut first = true;
    loop {
        let mut listener = match PgListener::connect_with(&db).await {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(error = %e, "push listener cannot connect; retrying");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        if let Err(e) = listener.listen(CHANNEL).await {
            tracing::warn!(error = %e, "LISTEN failed; retrying");
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }
        if !first {
            // Notifications sent while we were disconnected are gone.
            let Some(hub) = hub.upgrade() else { return };
            hub.resync_all();
        }
        first = false;
        loop {
            // try_recv returns Ok(None) when the connection dropped; reconnect then.
            match listener.try_recv().await {
                Ok(Some(n)) => {
                    let Some(hub) = hub.upgrade() else { return };
                    match serde_json::from_str::<Event>(n.payload()) {
                        Ok(event) => hub.dispatch(event),
                        Err(e) => tracing::warn!(error = %e, "malformed push event"),
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!(error = %e, "push listener failed; reconnecting");
                    break;
                }
            }
        }
    }
}
