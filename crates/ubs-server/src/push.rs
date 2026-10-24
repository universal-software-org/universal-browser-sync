//! Real-time push over WebSocket.
//!
//! Store writes produce [`Event`]s, and once a write commits the
//! [`crate::bus::Bus`] hands them to the [`Hub`], which fans them out to
//! WebSocket connections, filtered by account and device.
//!
//! Push messages carry no data: clients react by syncing over HTTP. If events
//! might have been lost (a slow consumer), clients are told to sync everything.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use ubs_proto::{ClientMessage, PushMessage};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{self, DeviceAuth};
use crate::error::ApiError;
use crate::store::DeviceStore;

const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
/// Pings between checks that an open connection's device still exists, in
/// case the revocation notification was missed.
const RECHECK_EVERY_PINGS: u32 = 10;
/// Close codes in the private range (4000-4999).
const CLOSE_UNAUTHORIZED: u16 = 4401;
const CLOSE_REVOKED: u16 = 4403;
/// The account moved to another cell; the close reason is the cell.
const CLOSE_MOVED: u16 = 4421;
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

/// Fan-out of events to WebSocket connections.
#[derive(Default)]
pub struct Hub {
    accounts: Mutex<HashMap<Uuid, broadcast::Sender<Arc<Event>>>>,
}

impl Hub {
    /// Open connections for `account`.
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

    pub(crate) fn dispatch(&self, event: Event) {
        let accounts = self.accounts.lock().expect("hub lock");
        if let Some(tx) = accounts.get(&event.account) {
            let _ = tx.send(Arc::new(event));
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

/// `GET /v1/ws`: push channel. See [`ClientMessage`] for the handshake.
pub async fn ws(
    State(state): State<AppState>,
    slot: Option<axum::Extension<crate::limits::PendingPushSlot>>,
    upgrade: WebSocketUpgrade,
) -> Response {
    // Push traffic is a few small messages, but a server holds one channel per
    // browser. The library's defaults (a 128 KiB read buffer allocated up front)
    // made each idle channel cost ~130 KiB.
    upgrade
        .max_message_size(4096)
        .read_buffer_size(4096)
        // Messages are written as they're sent; nothing is worth batching.
        .write_buffer_size(0)
        // Writes only pile up while the socket is failing; don't let them grow without bound.
        .max_write_buffer_size(64 * 1024)
        .on_upgrade(move |socket| session(state, socket, slot.map(|s| s.0)))
}

fn json(msg: &PushMessage) -> Message {
    Message::Text(
        serde_json::to_string(msg)
            .expect("push messages serialize")
            .into(),
    )
}

async fn close(mut socket: WebSocket, code: u16, reason: impl Into<axum::extract::ws::Utf8Bytes>) {
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })))
        .await;
}

/// The device behind the first message's token, and the token's hash.
async fn authenticate(
    state: &AppState,
    socket: &mut WebSocket,
) -> Result<(DeviceAuth, [u8; 32]), ApiError> {
    let Ok(Some(Ok(Message::Text(text)))) = tokio::time::timeout(AUTH_TIMEOUT, socket.recv()).await
    else {
        return Err(ApiError::Unauthorized);
    };
    let Ok(ClientMessage::Auth { token }) = serde_json::from_str(&text) else {
        return Err(ApiError::Unauthorized);
    };
    let hash = auth::token_hash(&token).ok_or(ApiError::Unauthorized)?;
    Ok((state.store.authenticate(&hash).await?, hash))
}

/// Whether a device that no longer exists here was revoked or moved away.
async fn gone(state: &AppState, mut socket: WebSocket, token_hash: &[u8]) {
    match state.store.moved_to(token_hash).await {
        Ok(Some(cell)) => moved(socket, cell).await,
        _ => {
            let _ = socket.send(json(&PushMessage::DeviceRevoked)).await;
            close(socket, CLOSE_REVOKED, "device revoked").await
        }
    }
}

async fn moved(mut socket: WebSocket, cell: String) {
    let _ = socket
        .send(json(&PushMessage::AccountMoved { cell: cell.clone() }))
        .await;
    close(socket, CLOSE_MOVED, cell).await
}

async fn device_exists(state: &AppState, device: Uuid) -> bool {
    // A DB hiccup is not a revocation.
    state.store.device_exists(device).await.unwrap_or(true)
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

async fn session(
    state: AppState,
    mut socket: WebSocket,
    slot: Option<crate::limits::PendingPushSlot>,
) {
    let auth = authenticate(&state, &mut socket).await;
    // Authenticated or not, it no longer counts as waiting.
    drop(slot);
    let (auth, token_hash) = match auth {
        Ok(found) => found,
        Err(ApiError::AccountMoved(cell)) => return moved(socket, cell).await,
        Err(_) => return close(socket, CLOSE_UNAUTHORIZED, "unauthorized").await,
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

    let mut ping = tokio::time::interval(state.settings.limits.push_ping_interval);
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
                if let PushMessage::AccountMoved { cell } = message {
                    return moved(socket, cell).await;
                }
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
                if pings.is_multiple_of(RECHECK_EVERY_PINGS) && !device_exists(&state, auth.device_id).await {
                    return gone(&state, socket, &token_hash).await;
                }
                if socket.send(Message::Ping(Default::default())).await.is_err() {
                    return;
                }
            }
        }
    }
}
