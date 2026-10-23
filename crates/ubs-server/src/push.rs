//! Real-time push over WebSocket.
//!
//! Writers call [`notify`] inside their transaction, which issues a Postgres
//! `NOTIFY`. Postgres delivers it only if the transaction commits, and to every
//! server replica, so a client connected to replica B hears about a write that
//! went through replica A. Each replica's [`Hub`] fans events out to its own
//! WebSocket connections, filtered by account and device.
//!
//! Push messages carry no data: clients react by syncing over HTTP. If events
//! might have been lost (listener reconnect, slow consumer), clients are told
//! to sync everything.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use sqlx::postgres::PgListener;
use tokio::sync::broadcast;
use ubs_proto::{ClientMessage, PushMessage};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{self, DeviceAuth};
use crate::error::ApiResult;

const CHANNEL: &str = "ubs_events";
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
const PING_INTERVAL: Duration = Duration::from_secs(30);
/// How often an open connection re-checks that its device still exists, in
/// case the revocation notification was missed.
const RECHECK_EVERY_PINGS: u32 = 10;
/// Close codes in the private range (4000-4999).
const CLOSE_UNAUTHORIZED: u16 = 4401;
const CLOSE_REVOKED: u16 = 4403;
const CLOSE_TOO_MANY: u16 = 4429;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub account: Uuid,
    /// Only this device should receive it.
    pub target: Option<Uuid>,
    /// Every device except this one (typically the writer) should receive it.
    pub exclude: Option<Uuid>,
    pub message: PushMessage,
}

impl Event {
    pub fn to_account(account: Uuid, message: PushMessage) -> Self {
        Event {
            account,
            target: None,
            exclude: None,
            message,
        }
    }

    fn is_for(&self, device: Uuid) -> bool {
        self.target.is_none_or(|t| t == device) && self.exclude != Some(device)
    }
}

/// Queues `event` for delivery when `conn`'s transaction commits.
pub async fn notify(conn: &mut sqlx::PgConnection, event: &Event) -> ApiResult<()> {
    let payload = serde_json::to_string(event).map_err(anyhow::Error::from)?;
    sqlx::query("SELECT pg_notify($1, $2)")
        .bind(CHANNEL)
        .bind(payload)
        .execute(conn)
        .await?;
    Ok(())
}

/// Per-replica fan-out of events to WebSocket connections.
#[derive(Default)]
pub struct Hub {
    accounts: Mutex<HashMap<Uuid, broadcast::Sender<Arc<Event>>>>,
}

impl Hub {
    /// Creates a hub fed by a background task that listens for notifications.
    pub fn start(db: PgPool) -> Arc<Hub> {
        let hub = Arc::new(Hub::default());
        tokio::spawn(listen(db, Arc::downgrade(&hub)));
        hub
    }

    /// Open connections for `account` on this replica.
    pub fn connections(&self, account: Uuid) -> usize {
        self.accounts
            .lock()
            .expect("hub lock")
            .get(&account)
            .map_or(0, |tx| tx.receiver_count())
    }

    /// Subscribes unless `account` already has `max` connections; checking and
    /// subscribing under one lock keeps simultaneous connects from overshooting.
    pub fn try_subscribe(self: &Arc<Self>, account: Uuid, max: usize) -> Option<Subscription> {
        let mut accounts = self.accounts.lock().expect("hub lock");
        let tx = accounts
            .entry(account)
            .or_insert_with(|| broadcast::channel(64).0);
        if tx.receiver_count() >= max {
            return None;
        }
        Some(Subscription {
            rx: tx.subscribe(),
            hub: self.clone(),
            account,
        })
    }

    pub fn subscribe(self: &Arc<Self>, account: Uuid) -> Subscription {
        let mut accounts = self.accounts.lock().expect("hub lock");
        let rx = accounts
            .entry(account)
            .or_insert_with(|| broadcast::channel(64).0)
            .subscribe();
        Subscription {
            rx,
            hub: self.clone(),
            account,
        }
    }

    fn dispatch(&self, event: Event) {
        let accounts = self.accounts.lock().expect("hub lock");
        if let Some(tx) = accounts.get(&event.account) {
            let _ = tx.send(Arc::new(event));
        }
    }

    /// Tells every connected device to sync everything.
    fn resync_all(&self) {
        let accounts = self.accounts.lock().expect("hub lock");
        for (&account, tx) in accounts.iter() {
            let _ = tx.send(Arc::new(Event::to_account(
                account,
                PushMessage::Changed {
                    collections: vec![],
                },
            )));
        }
    }
}

pub struct Subscription {
    rx: broadcast::Receiver<Arc<Event>>,
    hub: Arc<Hub>,
    account: Uuid,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut accounts = self.hub.accounts.lock().expect("hub lock");
        // Our own receiver is still alive here, hence `<= 1`.
        if accounts
            .get(&self.account)
            .is_some_and(|tx| tx.receiver_count() <= 1)
        {
            accounts.remove(&self.account);
        }
    }
}

async fn listen(db: PgPool, hub: std::sync::Weak<Hub>) {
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

/// `GET /v1/ws`: push channel. See [`ClientMessage`] for the handshake.
pub async fn ws(State(state): State<AppState>, upgrade: WebSocketUpgrade) -> Response {
    upgrade
        .max_message_size(4096)
        .on_upgrade(move |socket| session(state, socket))
}

fn json(msg: &PushMessage) -> Message {
    Message::Text(
        serde_json::to_string(msg)
            .expect("push messages serialize")
            .into(),
    )
}

async fn close(mut socket: WebSocket, code: u16, reason: &'static str) {
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })))
        .await;
}

async fn authenticate(state: &AppState, socket: &mut WebSocket) -> Option<DeviceAuth> {
    let Ok(Some(Ok(Message::Text(text)))) = tokio::time::timeout(AUTH_TIMEOUT, socket.recv()).await
    else {
        return None;
    };
    let Ok(ClientMessage::Auth { token }) = serde_json::from_str(&text) else {
        return None;
    };
    auth::authenticate(&state.db, &token).await.ok()
}

async fn device_exists(db: &PgPool, device: Uuid) -> bool {
    sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT 1 FROM devices WHERE id = $1)")
        .bind(device)
        .fetch_one(db)
        .await
        .unwrap_or(true) // a DB hiccup is not a revocation
}

/// Keeps the open-connections metric right however the session ends.
struct ConnectionGauge(Arc<crate::metrics::Metrics>);

impl ConnectionGauge {
    fn new(state: &AppState) -> Self {
        state
            .metrics
            .push_connections
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        ConnectionGauge(state.metrics.clone())
    }
}

impl Drop for ConnectionGauge {
    fn drop(&mut self) {
        self.0
            .push_connections
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

async fn session(state: AppState, mut socket: WebSocket) {
    let Some(auth) = authenticate(&state, &mut socket).await else {
        return close(socket, CLOSE_UNAUTHORIZED, "unauthorized").await;
    };
    // Subscribe before acknowledging, so no event between "ready" and now is lost.
    let Some(mut sub) = state.hub.try_subscribe(
        auth.account_id,
        state.settings.limits.max_push_connections_per_account,
    ) else {
        return close(socket, CLOSE_TOO_MANY, "too many connections").await;
    };
    let _gauge = ConnectionGauge::new(&state);
    if socket.send(json(&PushMessage::Ready)).await.is_err() {
        return;
    }

    let mut ping = tokio::time::interval(PING_INTERVAL);
    ping.tick().await;
    let mut pings = 0u32;
    loop {
        tokio::select! {
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    if matches!(serde_json::from_str(&text), Ok(ClientMessage::Ping))
                        && socket.send(json(&PushMessage::Pong)).await.is_err()
                    {
                        return;
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return,
                Some(Ok(_)) => {}
            },
            event = sub.rx.recv() => {
                let message = match event {
                    Ok(event) if event.is_for(auth.device_id) => event.message.clone(),
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Lagged(_)) => PushMessage::Changed { collections: vec![] },
                    Err(broadcast::error::RecvError::Closed) => return,
                };
                let revoked = message == PushMessage::DeviceRevoked;
                if socket.send(json(&message)).await.is_err() {
                    return;
                }
                if revoked {
                    return close(socket, CLOSE_REVOKED, "device revoked").await;
                }
            }
            _ = ping.tick() => {
                pings += 1;
                if pings.is_multiple_of(RECHECK_EVERY_PINGS) && !device_exists(&state.db, auth.device_id).await {
                    let _ = socket.send(json(&PushMessage::DeviceRevoked)).await;
                    return close(socket, CLOSE_REVOKED, "device revoked").await;
                }
                if socket.send(Message::Ping(Default::default())).await.is_err() {
                    return;
                }
            }
        }
    }
}
