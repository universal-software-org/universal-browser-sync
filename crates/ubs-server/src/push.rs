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
use ubs_store_proto::StoreError;

use std::net::IpAddr;

use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use tokio::sync::broadcast;
use tokio::time::Instant;
use ubs_proto::frame;
use ubs_proto::{
    ClientMessage, MAX_KEEPALIVE_MS, MAX_TUNNEL_REQUEST, PushMessage, PushOptions, TunnelMessage,
    close_code,
};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{self, DeviceAuth};
use crate::error::ApiError;
use crate::limits::ClientIp;
use crate::store::DeviceStore;
use crate::tunnel::{self, Requests, Tunnel};

const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
/// One-byte keepalive payload sent when the client opts into `keepalive: "server"`.
const SERVER_KEEPALIVE_FRAME: &str = " ";
/// Ping intervals between checks that an open connection's device still exists, in
/// case the revocation notification was missed.
const RECHECK_EVERY: u32 = 10;

pub use ubs_store_proto::Event;

/// Fan-out of events to WebSocket connections.
///
/// Invariant: `accounts` holds a sender only while the account has a live [`Subscription`]. `try_subscribe` creates the entry and
/// `Subscription::drop` removes it when the last receiver goes, so the map can't grow with accounts that have disconnected. Both run
/// under the one lock, so a connect racing a disconnect never leaves an entry nobody will remove.
#[derive(Default)]
pub struct Hub {
    accounts: Mutex<HashMap<Uuid, broadcast::Sender<Arc<Event>>>>,
}

impl Hub {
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
        // Refuse before creating an entry, so a refused connect leaves nothing for nobody to remove.
        let open = accounts.get(&account).map_or(0, |tx| tx.receiver_count());
        if open >= max {
            return None;
        }
        let tx = accounts
            .entry(account)
            .or_insert_with(|| broadcast::channel(64).0);
        Some(Subscription {
            rx: tx.subscribe(),
            hub: self.clone(),
            account,
        })
    }

    pub(crate) fn dispatch(&self, event: Event) {
        let accounts = self.accounts.lock().expect("hub lock");
        if let Some(tx) = accounts.get(&event.account) {
            let _ = tx.send(Arc::new(event));
        }
    }
}

/// One connection's place in the hub. Dropping it is what unregisters the connection (see [`Hub`]).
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
    tunnel: Option<axum::Extension<Tunnel>>,
    axum::Extension(ClientIp(ip)): axum::Extension<ClientIp>,
    upgrade: WebSocketUpgrade,
) -> Response {
    // Push traffic is a few small messages, but a server holds one channel per
    // browser. The library's defaults (a 128 KiB read buffer allocated up front)
    // made each idle channel cost ~130 KiB.
    upgrade
        .max_message_size(MAX_TUNNEL_REQUEST)
        .read_buffer_size(4096)
        // Messages are written as they're sent; nothing is worth batching.
        .write_buffer_size(0)
        // Writes only pile up while the socket is failing; don't let them grow without bound.
        .max_write_buffer_size(2 * tunnel::MAX_FRAME)
        .on_upgrade(move |socket| {
            session(state, socket, slot.map(|s| s.0), tunnel.map(|t| t.0), ip)
        })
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

/// A push channel whose client has proven which device it is.
struct Authenticated {
    device: DeviceAuth,
    token: String,
    token_hash: [u8; 32],
    options: PushOptions,
}

/// Longer than any packed login once unpacked.
const MAX_AUTH: usize = 4096;

/// The device behind the first message's token, and what the client asks of the channel.
async fn authenticate(state: &AppState, socket: &mut WebSocket) -> Result<Authenticated, ApiError> {
    let first = tokio::time::timeout(AUTH_TIMEOUT, socket.recv()).await;
    let message = match &first {
        Ok(Some(Ok(Message::Text(text)))) => serde_json::from_str(text).ok(),
        Ok(Some(Ok(Message::Binary(frame)))) => frame::unpack(frame, MAX_AUTH)
            .and_then(|message| ciborium::from_reader(&*message).ok()),
        _ => None,
    };
    let Some(ClientMessage::Auth { token, options }) = message else {
        return Err(ApiError::Store(StoreError::Unauthorized));
    };
    let token_hash = auth::token_hash(&token).ok_or(ApiError::Store(StoreError::Unauthorized))?;
    Ok(Authenticated {
        device: state.store.authenticate(&token_hash).await?,
        token,
        token_hash,
        options,
    })
}

/// Whether a device that no longer exists here was revoked or moved away.
async fn gone(state: &AppState, mut socket: WebSocket, token_hash: &[u8]) {
    match state.store.moved_to(token_hash).await {
        Ok(Some(cell)) => moved(socket, cell).await,
        _ => {
            let _ = socket.send(json(&PushMessage::DeviceRevoked)).await;
            close(socket, close_code::REVOKED, "device revoked").await
        }
    }
}

async fn moved(mut socket: WebSocket, cell: String) {
    let _ = socket
        .send(json(&PushMessage::AccountMoved { cell: cell.clone() }))
        .await;
    close(socket, close_code::MOVED, cell).await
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
    tunnel: Option<Tunnel>,
    ip: IpAddr,
) {
    let found = authenticate(&state, &mut socket).await;
    // Authenticated or not, it no longer counts as waiting.
    drop(slot);
    let Authenticated {
        device: auth,
        token,
        token_hash,
        options,
    } = match found {
        Ok(found) => found,
        Err(ApiError::Store(StoreError::AccountMoved(cell))) => return moved(socket, cell).await,
        Err(_) => return close(socket, close_code::UNAUTHORIZED, "unauthorized").await,
    };
    // Subscribe before acknowledging, so no event between "ready" and now is lost.
    let Some(mut sub) = state.hub.try_subscribe(
        auth.account_id,
        state.settings.limits.push.max_push_connections_per_account,
    ) else {
        return close(socket, close_code::TOO_MANY, "too many connections").await;
    };
    let _gauge = ConnectionGauge::new(&state);
    let server_keepalive = options.keepalive.as_deref() == Some("server");
    let requests = tunnel
        .filter(|_| options.requests)
        .and_then(|Tunnel(router)| {
            Some(Requests {
                router,
                authorization: format!("Bearer {token}").parse().ok()?,
                client: options.client.and_then(|c| c.parse().ok()),
                ip,
            })
        });
    let ready = match &requests {
        Some(_) => tunnel_ready(&state, auth, options.known.as_deref()).await,
        None => json(&PushMessage::Ready),
    };
    if socket.send(ready).await.is_err() {
        return;
    }

    let pings = state.settings.limits.push.push_ping_interval;
    // One-way keepalives only have to stop proxies from dropping a silent connection, which many do
    // after a minute: 45 s by default.
    let least = if server_keepalive {
        pings * 3 / 2
    } else {
        pings
    };
    let asked = |ms: Option<u32>| {
        let ms = ms.filter(|_| server_keepalive).unwrap_or(0);
        least.max(Duration::from_millis(ms.min(MAX_KEEPALIVE_MS).into()))
    };
    let mut ping = quiet_timer(asked(options.keepalive_ms));
    let mut checked = Instant::now();
    let mut watch = options.watch;
    // Requests being handled. They don't hold up events, and end with the connection.
    let mut answers = FuturesUnordered::new();
    let exit = loop {
        let step = tokio::select! {
            incoming = socket.recv(), if answers.len() < tunnel::MAX_AT_ONCE => match (incoming, &requests) {
                (Some(Ok(Message::Binary(frame))), Some(requests)) => {
                    answers.push(async move { requests.answer(&frame).await });
                    Ok(())
                }
                (incoming, _) => match client_message(&mut socket, incoming).await {
                    Ok(Some(Change::Watch(collections))) => {
                        watch = Some(collections);
                        Ok(())
                    }
                    Ok(Some(Change::Keepalive(ms))) => {
                        ping = quiet_timer(asked(Some(ms)));
                        Ok(())
                    }
                    Ok(None) => Ok(()),
                    Err(exit) => Err(exit),
                },
            },
            Some(answer) = answers.next() => match answer {
                Some(answer) => {
                    // The connection was in use both ways.
                    ping.reset();
                    socket.send(answer).await.map_err(|_| Exit::Silent)
                }
                None => Ok(()),
            },
            event = sub.rx.recv() => hub_event(&mut socket, event, auth.device_id, watch.as_ref(), requests.is_some()).await,
            _ = ping.tick() => {
                let recheck = checked.elapsed() >= pings * RECHECK_EVERY;
                if recheck {
                    checked = Instant::now();
                }
                heartbeat(&state, &mut socket, auth.device_id, recheck, server_keepalive).await
            }
        };
        if let Err(exit) = step {
            break exit;
        }
    };
    match exit {
        Exit::Silent => {}
        Exit::Close(code, reason) => close(socket, code, reason).await,
        Exit::Moved(cell) => moved(socket, cell).await,
        Exit::Gone => gone(&state, socket, &token_hash).await,
    }
}

/// The first message of a channel that carries requests: the state is read after the channel
/// subscribed, so nothing that changes later goes unannounced.
async fn tunnel_ready(state: &AppState, device: DeviceAuth, known: Option<&str>) -> Message {
    let found = crate::routes::state_of(state, device, known).await.ok();
    let ready = |state| tunnel::encode(&TunnelMessage::Ready { state });
    ready(found.map(Box::new))
        .or_else(|| ready(None))
        .expect("a ready without a state is small")
}

/// How a connection ends, once the loop stops.
enum Exit {
    /// The peer left or the socket failed: nothing to say.
    Silent,
    /// Close with a code the client acts on.
    Close(u16, &'static str),
    /// The account moved to another cell.
    Moved(String),
    /// The device is gone from the store.
    Gone,
}

/// Ticks once nothing reset it for `gap`.
fn quiet_timer(gap: Duration) -> tokio::time::Interval {
    tokio::time::interval_at(Instant::now() + gap, gap)
}

/// What a client changed about its channel.
enum Change {
    Watch(Vec<String>),
    Keepalive(u32),
}

/// A text message from the client: only `Ping` is answered.
async fn client_message(
    socket: &mut WebSocket,
    incoming: Option<Result<Message, axum::Error>>,
) -> Result<Option<Change>, Exit> {
    match incoming {
        Some(Ok(Message::Text(text))) => match serde_json::from_str(&text) {
            Ok(ClientMessage::Ping) => socket
                .send(json(&PushMessage::Pong))
                .await
                .map(|()| None)
                .map_err(|_| Exit::Silent),
            Ok(ClientMessage::Watch { collections }) => Ok(Some(Change::Watch(collections))),
            Ok(ClientMessage::Keepalive { ms }) => Ok(Some(Change::Keepalive(ms))),
            _ => Ok(None),
        },
        Some(Ok(Message::Close(_))) | None | Some(Err(_)) => Err(Exit::Silent),
        Some(Ok(_)) => Ok(None),
    }
}

/// Whether the client wants to hear of `message`: any but a change to collections it doesn't watch.
fn wanted(message: &PushMessage, watch: Option<&Vec<String>>) -> bool {
    match (message, watch) {
        (PushMessage::Changed { collections }, Some(watch)) => {
            collections.is_empty() || collections.iter().any(|c| watch.contains(c))
        }
        _ => true,
    }
}

/// An event from the hub: forwarded if it is for this device; a lagging receiver is told to sync everything.
/// `binary`: the client takes [`TunnelMessage`]s, so an event comes with its details where it has any.
async fn hub_event(
    socket: &mut WebSocket,
    event: Result<std::sync::Arc<Event>, broadcast::error::RecvError>,
    device_id: Uuid,
    watch: Option<&Vec<String>>,
    binary: bool,
) -> Result<(), Exit> {
    let message = match event {
        Ok(event) if event.is_for(device_id) && wanted(&event.message, watch) => {
            let detail = event.detail.as_ref().filter(|_| binary);
            if let Some(frame) = detail.and_then(tunnel::encode) {
                return socket.send(frame).await.map_err(|_| Exit::Silent);
            }
            event.message.clone()
        }
        Ok(_) => return Ok(()),
        Err(broadcast::error::RecvError::Lagged(_)) => PushMessage::Changed {
            collections: vec![],
        },
        Err(broadcast::error::RecvError::Closed) => return Err(Exit::Silent),
    };
    if let PushMessage::AccountMoved { cell } = message {
        return Err(Exit::Moved(cell));
    }
    let revoked = message == PushMessage::DeviceRevoked;
    if socket.send(json(&message)).await.is_err() {
        return Err(Exit::Silent);
    }
    if revoked {
        return Err(Exit::Close(close_code::REVOKED, "device revoked"));
    }
    Ok(())
}

/// The keepalive on a quiet channel; with `recheck`, also checks the device still exists.
async fn heartbeat(
    state: &AppState,
    socket: &mut WebSocket,
    device_id: Uuid,
    recheck: bool,
    server_keepalive: bool,
) -> Result<(), Exit> {
    if recheck && !device_exists(state, device_id).await {
        return Err(Exit::Gone);
    }
    let frame = if server_keepalive {
        Message::Text(SERVER_KEEPALIVE_FRAME.into())
    } else {
        Message::Ping(Default::default())
    };
    if socket.send(frame).await.is_err() {
        return Err(Exit::Silent);
    }
    Ok(())
}

#[cfg(test)]
mod hub_tests {
    use super::*;

    /// The invariant on [`Hub`]: no entry outlives its last subscription, and a refused connect leaves none behind.
    #[test]
    fn the_hub_keeps_no_entry_without_a_subscription() {
        let hub = Arc::new(Hub::default());
        let account = Uuid::new_v4();
        let first = hub.try_subscribe(account, 2).unwrap();
        let second = hub.try_subscribe(account, 2).unwrap();
        assert!(hub.try_subscribe(account, 2).is_none());
        assert_eq!(hub.connections(account), 2);
        drop(first);
        assert_eq!(hub.accounts.lock().unwrap().len(), 1);
        drop(second);
        assert!(hub.accounts.lock().unwrap().is_empty());
        // Even a connect refused outright (max 0) must not leave its entry.
        assert!(hub.try_subscribe(account, 0).is_none());
        assert!(
            hub.accounts.lock().unwrap().is_empty(),
            "a refused connect left an entry"
        );
    }
}
