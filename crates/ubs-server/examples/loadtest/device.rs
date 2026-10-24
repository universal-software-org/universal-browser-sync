//! One simulated browser, behaving like the extension
//! (`extension/src/background/sync.ts`, `extension/src/background/controller.ts`,
//! `extension/src/sync/engine.ts`): a push channel kept open, a full sync every
//! five minutes, debounced syncs after local changes, and syncs when the push
//! channel says something changed. [`ClientModel`] picks which version of the
//! extension's request pattern to follow.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::net::{TcpSocket, TcpStream};
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use ubs_client::{Client, ClientError};
use ubs_proto::{ClientMessage, PushMessage, RecordQuery, RecordUpload};
use uuid::Uuid;

use crate::report::Stats;
use crate::seed::SeededUser;

const COLLECTIONS: [&str; 3] = ["history", "bookmarks", "tabs"];
const HISTORY: usize = 0;
const BOOKMARKS: usize = 1;
const TABS: usize = 2;
const WRITE_SHARDS: usize = 64;

/// Which request pattern the simulated extension follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum ClientModel {
    /// The extension before October 2026. Every trigger runs a full sync: each collection pulls before pushing,
    /// then the account keys, device list and commands are fetched. Push
    /// `Changed` syncs everything; a reconnect fetches commands twice.
    Full,
    /// The extension at `aefe9d6`. A local change syncs only its collection and uploads first, pulling
    /// only on a 412; push `Changed` pulls only the named collections; the
    /// account keys, device list and commands are fetched on full syncs only.
    Targeted,
    /// The current extension: `Targeted`, plus a full sync asks which
    /// collections changed (`GET /collections`) and pulls only those; the
    /// periodic sync runs every 15 minutes while the push channel is up; and
    /// the catch-up after a lost connection waits a random 0-10 s.
    Lean,
}

/// How a sync of one collection starts.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Start {
    Pull,
    /// Upload first and pull only on a 412; with nothing to upload, no request
    /// (unless the last pull didn't finish).
    Upload,
}

/// How often things happen to one device at `speed` 1, as means in seconds.
/// An actively browsing user; idle browsers only do the periodic sync.
#[derive(Clone)]
pub struct Behaviour {
    pub client: ClientModel,
    pub speed: f64,
    pub full_sync: f64,
    pub tab_change: f64,
    pub history_visit: f64,
    pub bookmark_change: f64,
    pub send_tab: f64,
}

impl Behaviour {
    fn scaled(&self, secs: f64) -> Duration {
        Duration::from_secs_f64(secs / self.speed)
    }
}

/// State every device shares.
pub struct Shared {
    pub stats: Stats,
    pub behaviour: Behaviour,
    /// When each user's devices last started an upload, per collection, so
    /// the other device can time how long the push took to reach it.
    writes: Vec<Mutex<HashMap<(usize, usize), Instant>>>,
    pub connected: AtomicUsize,
    pub storm_recovered: AtomicUsize,
    pub stop: watch::Receiver<bool>,
    /// Bumped to make every device drop and reopen its push channel at once.
    pub storm: watch::Receiver<u64>,
}

impl Shared {
    pub fn new(
        behaviour: Behaviour,
        stop: watch::Receiver<bool>,
        storm: watch::Receiver<u64>,
    ) -> Self {
        Shared {
            stats: Stats::default(),
            behaviour,
            writes: (0..WRITE_SHARDS).map(|_| Mutex::default()).collect(),
            connected: AtomicUsize::new(0),
            storm_recovered: AtomicUsize::new(0),
            stop,
            storm,
        }
    }

    fn wrote(&self, user: usize, collection: usize, at: Instant) {
        self.writes[user % WRITE_SHARDS]
            .lock()
            .unwrap()
            .insert((user, collection), at);
    }

    fn take_write(&self, user: usize, collection: usize) -> Option<Instant> {
        self.writes[user % WRITE_SHARDS]
            .lock()
            .unwrap()
            .remove(&(user, collection))
    }
}

/// One server address, with an HTTP client for it. Devices are spread over
/// shards: each server port, and each local address, has its own range of
/// client ports, so one machine can hold more connections than one range allows.
pub struct Shard {
    pub http: reqwest::Client,
    pub base_url: String,
    pub ws_url: String,
    pub server: SocketAddr,
    /// Binds client sockets to this address. Inside a sandbox that mediates
    /// `bind()`, this is slow enough to stall the generator; prefer more
    /// server ports there.
    pub local: Option<IpAddr>,
}

impl Shard {
    pub fn new(base_url: &str, server: SocketAddr, local: Option<IpAddr>) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .local_address(local)
            .tcp_nodelay(true)
            .pool_idle_timeout(Duration::from_secs(600))
            .build()?;
        Ok(Shard {
            http,
            base_url: base_url.to_owned(),
            ws_url: format!("{}/v1/ws", base_url.replacen("http", "ws", 1)),
            server,
            local,
        })
    }
}

/// A small fast PRNG; the randomness only shapes the workload.
struct Rng(u64);

impl Rng {
    fn new() -> Self {
        Rng(getrandom::u64().expect("system random number generator") | 1)
    }

    fn next_f64(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Time to the next event of a Poisson process with this mean.
    fn exp(&mut self, mean: Duration) -> Duration {
        mean.mul_f64(-(1.0 - self.next_f64()).ln())
    }
}

type Ws = WebSocketStream<TcpStream>;

pub struct Device {
    user: usize,
    id: Uuid,
    peer: Option<Uuid>,
    token: String,
    client: Client,
    shard: Arc<Shard>,
    cursors: [i64; 3],
    /// Whether the last pull of each collection reached its end, so an upload
    /// may go first: a conditional upload that succeeds proves nothing was missed.
    complete: [bool; 3],
    /// Local changes waiting to upload, per collection.
    dirty: [usize; 3],
    rng: Rng,
    history_counter: u64,
    last_full_sync: Instant,
    shared: Arc<Shared>,
    /// A request was told the account moved to this cell; followed at the top
    /// of the loop, like the extension rewriting its token.
    moved_to: Mutex<Option<String>>,
}

fn outcome(e: &ClientError) -> String {
    e.status()
        .map_or_else(|| "transport".to_owned(), |s| s.as_u16().to_string())
}

fn is_conflict(e: &ClientError) -> bool {
    e.status().is_some_and(|s| s.as_u16() == 412)
}

/// The extension's limit on retries after conflicts (`maxConflictRetries`).
const MAX_CONFLICTS: usize = 5;
const FAR: Duration = Duration::from_secs(1_000_000);

impl Device {
    pub fn new(user: &SeededUser, device: usize, shard: &Arc<Shard>, shared: Arc<Shared>) -> Self {
        let me = &user.devices[device];
        let peer = user.devices.iter().find(|d| d.id != me.id).map(|d| d.id);
        Device {
            user: user.index,
            id: me.id,
            peer,
            token: me.token.clone(),
            client: Client::with_http(&shard.base_url, shard.http.clone()).with_token(&me.token),
            shard: shard.clone(),
            cursors: [user.history, user.bookmarks, user.tabs],
            complete: [true; 3],
            dirty: [0; 3],
            rng: Rng::new(),
            history_counter: 0,
            last_full_sync: Instant::now(),
            shared,
            moved_to: Default::default(),
        }
    }

    /// Carries on in `cell` with the same secret. False if already there.
    fn follow(&mut self, cell: &str) -> bool {
        let Some((current, secret)) = ubs_proto::cell::split_token(&self.token) else {
            return false;
        };
        if current == cell {
            return false;
        }
        self.token = ubs_proto::cell::token(cell, secret);
        self.client = Client::with_http(&self.shard.base_url, self.shard.http.clone())
            .with_token(&self.token);
        true
    }

    /// Runs one request, recording its latency and outcome. A 503 means the
    /// server asked to retry in two seconds, which the extension honours.
    async fn timed<T>(
        &self,
        op: &'static str,
        request: impl Future<Output = Result<T, ClientError>>,
    ) -> Result<T, ClientError> {
        let start = Instant::now();
        let result = request.await;
        match &result {
            Ok(_) => self.shared.stats.record(op, start.elapsed(), "ok"),
            Err(e) => {
                let outcome = outcome(e);
                self.shared.stats.record(op, start.elapsed(), &outcome);
                if outcome == "transport" {
                    self.shared.stats.error(op, format!("{e:#}"));
                }
                if outcome == "503" {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                if let Some(cell) = e.moved_to() {
                    *self.moved_to.lock().expect("moved lock") = Some(cell.to_owned());
                }
            }
        }
        result
    }

    async fn connect(&self) -> anyhow::Result<Ws> {
        let stream = match self.shard.local {
            Some(IpAddr::V4(ip)) => {
                let socket = TcpSocket::new_v4()?;
                socket.bind(SocketAddr::new(ip.into(), 0))?;
                socket.connect(self.shard.server).await?
            }
            _ => TcpStream::connect(self.shard.server).await?,
        };
        stream.set_nodelay(true)?;
        // Small buffers: the default 128 KiB each would exhaust the generator first.
        let config = WebSocketConfig::default()
            .read_buffer_size(4096)
            .write_buffer_size(0);
        // Named for a router in front of several cells, as the extension does.
        let cell = ubs_proto::cell::split_token(&self.token).map_or("", |(cell, _)| cell);
        let (mut ws, _) = tokio_tungstenite::client_async_with_config(
            format!("{}?cell={cell}", self.shard.ws_url),
            stream,
            Some(config),
        )
        .await?;
        let auth = ClientMessage::Auth {
            token: self.token.clone(),
        };
        ws.send(Message::text(serde_json::to_string(&auth)?))
            .await?;
        let ready = tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(msg) = ws.next().await {
                if let Message::Text(t) = msg? {
                    return Ok(serde_json::from_str::<PushMessage>(&t)? == PushMessage::Ready);
                }
            }
            anyhow::Ok(false)
        })
        .await??;
        anyhow::ensure!(ready, "push channel refused");
        Ok(ws)
    }

    /// Connects, retrying once a second like the extension. `None` once stopped.
    async fn connect_until_up(&self, stop: &mut watch::Receiver<bool>) -> Option<Ws> {
        loop {
            let start = Instant::now();
            match self.connect().await {
                Ok(ws) => {
                    self.shared
                        .stats
                        .record("ws-connect", start.elapsed(), "ok");
                    self.shared.connected.fetch_add(1, Ordering::Relaxed);
                    return Some(ws);
                }
                Err(e) => {
                    self.shared
                        .stats
                        .record("ws-connect", start.elapsed(), "transport");
                    self.shared.stats.error("ws-connect", format!("{e:#}"));
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                _ = stop.changed() => return None,
            }
        }
    }

    /// Pulls a collection from its cursor, following pages.
    async fn pull(&mut self, collection: usize) {
        let mut query = RecordQuery {
            since: self.cursors[collection],
            after_id: None,
            limit: None,
            ..Default::default()
        };
        loop {
            let Ok(page) = self
                .timed(
                    "pull",
                    self.client.get_records(COLLECTIONS[collection], &query),
                )
                .await
            else {
                self.complete[collection] = false;
                return;
            };
            match page.next {
                Some(next) => {
                    query.since = next.since;
                    query.after_id = Some(next.after_id);
                }
                None => {
                    self.cursors[collection] = self.cursors[collection].max(page.last_modified);
                    self.complete[collection] = true;
                    return;
                }
            }
        }
    }

    /// The records a collection's pending local changes upload.
    fn outgoing(&mut self, collection: usize) -> Vec<RecordUpload> {
        match collection {
            TABS => vec![self.record(self.id.to_string(), 1024)],
            HISTORY => (0..self.dirty[HISTORY].clamp(1, 500))
                .map(|_| {
                    self.history_counter += 1;
                    let id = format!("v{}-{}", self.id.simple(), self.history_counter);
                    self.record(id, 256)
                })
                .collect(),
            _ => (0..self.dirty[BOOKMARKS].clamp(1, 50))
                .map(|_| {
                    let id = format!("b{}", (self.rng.next_f64() * 50.0) as u32);
                    self.record(id, 256)
                })
                .collect(),
        }
    }

    /// Syncs one collection the way the extension's engine does: pull (unless
    /// an upload may go first), then upload local changes with
    /// `If-Unmodified-Since`, pulling and retrying on each 412.
    async fn sync_collection(&mut self, collection: usize, start: Start) {
        let dirty = self.dirty[collection] > 0;
        if start == Start::Pull || !self.complete[collection] {
            self.pull(collection).await;
        }
        if !dirty {
            return;
        }
        let records = self.outgoing(collection);
        for _ in 0..=MAX_CONFLICTS {
            let start = Instant::now();
            self.shared.wrote(self.user, collection, start);
            let result = self
                .timed(
                    "upload",
                    self.client.upload_records(
                        COLLECTIONS[collection],
                        &records,
                        Some(self.cursors[collection]),
                    ),
                )
                .await;
            match result {
                Ok(r) => {
                    self.cursors[collection] = r.modified;
                    self.complete[collection] = true;
                    self.dirty[collection] = 0;
                    return;
                }
                Err(e) if is_conflict(&e) => self.pull(collection).await,
                Err(_) => return,
            }
        }
    }

    /// The extension's `syncAll`: every collection, then its after-sync work
    /// (account keys, device list, commands).
    async fn full_sync(&mut self) {
        let start = Instant::now();
        self.last_full_sync = start;
        // Which collections changed since our cursors, in one request.
        let mut unchanged = [false; 3];
        if self.shared.behaviour.client == ClientModel::Lean
            && let Ok(list) = self.timed("collections", self.client.collections()).await
        {
            for (c, name) in COLLECTIONS.iter().enumerate() {
                let at = list
                    .iter()
                    .find(|i| i.name == *name)
                    .map_or(0, |i| i.last_modified);
                unchanged[c] = at == self.cursors[c];
            }
        }
        for (c, unchanged) in unchanged.into_iter().enumerate() {
            let how = if unchanged {
                Start::Upload
            } else {
                Start::Pull
            };
            self.sync_collection(c, how).await;
        }
        let _ = self.timed("account-keys", self.client.me()).await;
        let _ = self.timed("devices", self.client.devices()).await;
        self.receive_commands().await;
        self.shared.stats.latency("sync", start.elapsed());
    }

    fn record(&mut self, id: String, len: usize) -> RecordUpload {
        let mut payload = vec![0u8; len];
        for chunk in payload.chunks_mut(8) {
            let bytes = (self.rng.next_f64().to_bits()).to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
        RecordUpload {
            id,
            schema: 1,
            deleted: false,
            payload,
            ttl_secs: None,
        }
    }

    async fn receive_commands(&self) {
        let Ok(commands) = self.timed("command-list", self.client.commands()).await else {
            return;
        };
        for c in commands {
            let _ = self
                .timed("command-ack", self.client.ack_command(&c.id))
                .await;
        }
    }

    /// What the extension does once its push channel is reconnected after
    /// losing it.
    async fn on_ready(&mut self) {
        if self.shared.behaviour.client == ClientModel::Lean {
            // Spread out, so a server restart doesn't bring everyone back at once.
            let wait = Duration::from_secs_f64(10.0 * self.rng.next_f64());
            tokio::time::sleep(wait).await;
        }
        self.full_sync().await;
        if self.shared.behaviour.client == ClientModel::Full {
            // `onReady` also processes commands itself, on top of the sync's.
            self.receive_commands().await;
        }
    }

    pub async fn run(mut self) {
        let mut stop = self.shared.stop.clone();
        let mut storm = self.shared.storm.clone();
        storm.mark_unchanged();
        let Some(mut ws) = self.connect_until_up(&mut stop).await else {
            return;
        };
        let b = self.shared.behaviour.clone();
        let targeted = b.client != ClientModel::Full;
        // While the push channel is up, the lean client's 5-minute alarm skips
        // until 14 minutes have passed since the last full sync.
        let skip_within = if b.client == ClientModel::Lean {
            b.scaled(14.0 * 60.0)
        } else {
            Duration::ZERO
        };
        // As if each browser had been running a while: its last full sync is
        // anywhere in the skip window, so a short measurement sees the average.
        let ago = skip_within.mul_f64(self.rng.next_f64());
        let started = Instant::now();
        self.last_full_sync = started.checked_sub(ago).unwrap_or(started);
        let now = Instant::now();
        // Spread the periodic syncs over the interval, as real browsers start at random times.
        let mut next_sync = now + b.scaled(b.full_sync).mul_f64(self.rng.next_f64());
        let mut next_tab = now + self.rng.exp(b.scaled(b.tab_change));
        let mut next_visit = now + self.rng.exp(b.scaled(b.history_visit));
        let mut next_bookmark = now + self.rng.exp(b.scaled(b.bookmark_change));
        let mut next_send = now + self.rng.exp(b.scaled(b.send_tab));
        // Debounced syncs. The full model has one timer (`Syncer.schedule`) that
        // runs `syncAll`; the targeted one has a timer per collection. A push
        // `Changed` restarts its own one-second timer (`CHANGE_DEBOUNCE_MS`).
        let mut local_due = [now + FAR; 3];
        let mut changed_due = now + FAR;
        let mut changed = [false; 3];

        loop {
            let next_local = *local_due.iter().min().expect("three collections");
            tokio::select! {
                _ = stop.changed() => break,
                _ = storm.changed() => {
                    let start = Instant::now();
                    let _ = ws.close(None).await;
                    self.shared.connected.fetch_sub(1, Ordering::Relaxed);
                    let Some(again) = self.connect_until_up(&mut stop).await else { return };
                    ws = again;
                    self.on_ready().await;
                    self.shared.stats.latency("storm-recovery", start.elapsed());
                    self.shared.storm_recovered.fetch_add(1, Ordering::Relaxed);
                }
                msg = ws.next() => match msg {
                    Some(Ok(Message::Text(t))) => match serde_json::from_str::<PushMessage>(&t) {
                        Ok(PushMessage::Changed { collections }) => {
                            for (c, name) in COLLECTIONS.iter().enumerate() {
                                if collections.is_empty() || collections.iter().any(|n| n == name) {
                                    if let Some(at) = self.shared.take_write(self.user, c) {
                                        self.shared.stats.latency("push-delivery", at.elapsed());
                                    }
                                    changed[c] = true;
                                }
                            }
                            changed_due = Instant::now() + b.scaled(1.0);
                        }
                        Ok(PushMessage::Command) => self.receive_commands().await,
                        Ok(PushMessage::DeviceRevoked) => break,
                        Ok(PushMessage::AccountMoved { cell }) => *self.moved_to.lock().expect("moved lock") = Some(cell),
                        _ => {}
                    },
                    Some(Ok(_)) => {}
                    _ => {
                        self.shared.stats.ws_drops.fetch_add(1, Ordering::Relaxed);
                        self.shared.connected.fetch_sub(1, Ordering::Relaxed);
                        let Some(again) = self.connect_until_up(&mut stop).await else { return };
                        ws = again;
                        // Whatever was pushed while disconnected is gone.
                        self.on_ready().await;
                    }
                },
                _ = sleep_until(next_sync) => {
                    if self.last_full_sync.elapsed() >= skip_within {
                        self.full_sync().await;
                    }
                    next_sync = Instant::now() + b.scaled(b.full_sync);
                }
                _ = sleep_until(changed_due) => {
                    changed_due = Instant::now() + FAR;
                    let names = std::mem::take(&mut changed);
                    if targeted {
                        for (c, name_changed) in names.into_iter().enumerate() {
                            if name_changed {
                                self.sync_collection(c, Start::Pull).await;
                            }
                        }
                    } else {
                        self.full_sync().await;
                        local_due = [Instant::now() + FAR; 3];
                    }
                }
                _ = sleep_until(next_local) => {
                    let now = Instant::now();
                    if targeted {
                        for (c, due) in local_due.iter_mut().enumerate() {
                            if *due <= now {
                                *due = now + FAR;
                                self.sync_collection(c, Start::Upload).await;
                            }
                        }
                    } else {
                        local_due = [now + FAR; 3];
                        self.full_sync().await;
                    }
                }
                _ = sleep_until(next_tab) => {
                    self.dirty[TABS] = 1;
                    self.debounce(&mut local_due, TABS, b.scaled(5.0));
                    next_tab = Instant::now() + self.rng.exp(b.scaled(b.tab_change));
                }
                _ = sleep_until(next_visit) => {
                    self.dirty[HISTORY] += 1;
                    self.debounce(&mut local_due, HISTORY, b.scaled(15.0));
                    next_visit = Instant::now() + self.rng.exp(b.scaled(b.history_visit));
                }
                _ = sleep_until(next_bookmark) => {
                    self.dirty[BOOKMARKS] += 1;
                    self.debounce(&mut local_due, BOOKMARKS, b.scaled(5.0));
                    next_bookmark = Instant::now() + self.rng.exp(b.scaled(b.bookmark_change));
                }
                _ = sleep_until(next_send) => {
                    if let Some(peer) = self.peer {
                        let payload = self.record(String::new(), 200).payload;
                        let _ = self.timed("command-send", self.client.send_command(&peer.to_string(), payload)).await;
                    }
                    next_send = Instant::now() + self.rng.exp(b.scaled(b.send_tab));
                }
            }
            let moved = self.moved_to.lock().expect("moved lock").take();
            if let Some(cell) = moved
                && self.follow(&cell)
            {
                let _ = ws.close(None).await;
                self.shared.connected.fetch_sub(1, Ordering::Relaxed);
                let Some(again) = self.connect_until_up(&mut stop).await else {
                    return;
                };
                ws = again;
                self.on_ready().await;
            }
        }
        let _ = ws.close(None).await;
        self.shared.connected.fetch_sub(1, Ordering::Relaxed);
    }

    /// Schedules a sync `after` from now unless one is due sooner. The full
    /// model keeps one timer for every collection, like `Syncer.schedule`.
    fn debounce(&self, due: &mut [Instant; 3], collection: usize, after: Duration) {
        let at = Instant::now() + after;
        if self.shared.behaviour.client != ClientModel::Full {
            due[collection] = due[collection].min(at);
        } else {
            let earliest = due.iter().min().copied().unwrap_or(at).min(at);
            *due = [earliest; 3];
        }
    }
}
