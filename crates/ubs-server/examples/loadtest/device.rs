//! One simulated browser, behaving like the extension
//! (`extension/src/background/sync.ts`, `extension/src/background/controller.ts`,
//! `extension/src/sync/engine.ts`): a push channel kept open, a full sync every
//! five minutes, debounced syncs after local changes, and syncs when the push
//! channel says something changed. [`ClientModel`] picks which version of the
//! extension's request pattern to follow.
//!
//! `--old-firefox` makes a share of the devices behave like Firefox before the
//! extension kept its background awake: it stops 30 s after the last event,
//! taking the push channel with it, until an event or the five-minute alarm.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt, stream};
use tokio::net::{TcpSocket, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep_until};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use ubs_client::{Client, ClientError};
use ubs_proto::{
    ClientMessage, CollectionUpload, Command, PushMessage, PushOptions, RecordChange, RecordQuery,
    RecordUpload, StateResponse, TunnelMessage,
};
use uuid::Uuid;

use crate::api::{Api, HTTP_REQ_HDR, HTTP_RESP_HDR};
use crate::link::{Event, Link, Ws, frame_len};
use crate::model::{self, News, Offer};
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
    /// The extension in early October 2026. A local change syncs only its collection and uploads first, pulling
    /// only on a 412; push `Changed` pulls only the named collections; the
    /// account keys, device list and commands are fetched on full syncs only.
    Targeted,
    /// The extension in November 2026: `Targeted`, plus a full sync asks which
    /// collections changed (`GET /collections`) and pulls only those; the
    /// periodic sync runs every 15 minutes while the push channel is up; and
    /// the catch-up after a lost connection waits a random 0-10 s.
    Lean,
    /// Trimmed `/v1` optimization: publish-only tabs (no tab pulls or 412s),
    /// combined `GET /v1/state` (collections + account keys + devices + epoch),
    /// and one-way 1-byte server keepalive every 25 s.
    V1Opt,
    /// The current extension: `V1Opt` over one connection. API requests go over
    /// the push channel, whose `ready` brings the state; small changes come
    /// and commands come with the news of them; a tab change uploads the change,
    /// not every tab, together with waiting history; the periodic sync runs
    /// hourly; and reconnecting is spread out as `push.ts` does.
    Tunnel,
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
    /// Mean seconds between files a device sends; 0 sends none.
    pub send_file: f64,
    /// File sizes are spread evenly on a log scale from `MIN_FILE` to this.
    pub max_file_bytes: u64,
    /// The size of a sealed snapshot of one device's open tabs.
    pub tabs_bytes: usize,
    /// The share of devices that are old Firefox, from 0 to 1.
    pub old_firefox: f64,
}

impl Behaviour {
    fn scaled(&self, secs: f64) -> Duration {
        Duration::from_secs_f64(secs / self.speed)
    }
}

/// The smallest file sent: a screenshot or a short document.
const MIN_FILE: u64 = 16 * 1024;

/// The first byte of a command's payload says what it stands for. The server
/// can't read payloads, so the simulation keeps what it needs in them.
const TAB: u8 = b'T';
const FILE: u8 = b'F';
const RECEIPT: u8 = b'R';
/// Payload lengths close to the extension's sealed commands.
const TAB_COMMAND_LEN: usize = 200;
const FILE_COMMAND_LEN: usize = 400;
const RECEIPT_COMMAND_LEN: usize = 250;

/// State every device shares.
pub struct Shared {
    pub stats: Arc<Stats>,
    pub behaviour: Behaviour,
    /// When each user's devices last started an upload, per collection, so
    /// the other device can time how long the push took to reach it.
    writes: Vec<Mutex<HashMap<(usize, usize), Instant>>>,
    pub connected: AtomicUsize,
    /// Old Firefox devices whose background is stopped.
    pub asleep: AtomicUsize,
    pub storm_recovered: AtomicUsize,
    pub stop: watch::Receiver<bool>,
    /// Bumped to make every device drop and reopen its push channel at once.
    pub storm: watch::Receiver<u64>,
    /// Commands carry when their file started uploading, as time since this.
    epoch: Instant,
    /// Random bytes as long as the largest sealed chunk; every chunk is a prefix.
    chunk: Vec<u8>,
}

impl Shared {
    pub fn new(
        behaviour: Behaviour,
        stop: watch::Receiver<bool>,
        storm: watch::Receiver<u64>,
    ) -> Self {
        let mut rng = Rng::new();
        let len = (ubs_proto::FILE_CHUNK_LEN + ubs_proto::FILE_CHUNK_OVERHEAD) as usize;
        let chunk = (0..len.div_ceil(8))
            .flat_map(|_| rng.next_f64().to_bits().to_le_bytes())
            .take(len)
            .collect();
        Shared {
            stats: Arc::default(),
            behaviour,
            writes: (0..WRITE_SHARDS).map(|_| Mutex::default()).collect(),
            connected: AtomicUsize::new(0),
            asleep: AtomicUsize::new(0),
            storm_recovered: AtomicUsize::new(0),
            stop,
            storm,
            epoch: Instant::now(),
            chunk,
        }
    }

    /// Devices that are where they should be: connected, or old Firefox
    /// stopped.
    pub fn up(&self) -> usize {
        self.connected.load(Ordering::Relaxed) + self.asleep.load(Ordering::Relaxed)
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

    /// A size spread evenly on a log scale over `min..=max`, so most files
    /// are small and a few are near the limit.
    fn log_uniform(&mut self, min: u64, max: u64) -> u64 {
        let (lo, hi) = ((min as f64).ln(), (max.max(min) as f64).ln());
        (lo + (hi - lo) * self.next_f64()).exp() as u64
    }
}

/// Runs one request, recording its latency and outcome. A 503 means the
/// server asked to retry in two seconds, which the extension honours.
async fn timed<T>(
    stats: &Stats,
    op: &'static str,
    request: impl Future<Output = Result<T, ClientError>>,
) -> Result<T, ClientError> {
    let start = Instant::now();
    let result = request.await;
    match &result {
        Ok(_) => stats.record(op, start.elapsed(), "ok"),
        Err(e) => {
            let outcome = outcome(e);
            stats.record(op, start.elapsed(), &outcome);
            if outcome == "transport" {
                stats.error(op, format!("{e:#}"));
            }
            if outcome == "503" {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
    result
}

/// A command payload: its kind, then `fields`, padded with random bytes to `len`.
fn command(kind: u8, fields: &[&[u8]], len: usize, rng: &mut Rng) -> Vec<u8> {
    let mut payload = vec![kind];
    for f in fields {
        payload.extend_from_slice(f);
    }
    while payload.len() < len {
        payload.extend_from_slice(&rng.next_f64().to_bits().to_le_bytes());
    }
    payload.truncate(len);
    payload
}

/// Microseconds since `epoch`, as carried in a command.
fn stamp(shared: &Shared, at: Instant) -> [u8; 8] {
    (at.duration_since(shared.epoch).as_micros() as u64).to_le_bytes()
}

fn since_stamp(shared: &Shared, bytes: &[u8]) -> Option<Duration> {
    let micros = u64::from_le_bytes(bytes.get(..8)?.try_into().ok()?);
    let at = shared.epoch + Duration::from_micros(micros);
    Some(Instant::now().saturating_duration_since(at))
}

/// Chunks the extension uploads or downloads at once (`CHUNKS_IN_FLIGHT`).
const CHUNKS_IN_FLIGHT: usize = 4;

/// What the extension's `sendFile` does: reserve a blob, upload its sealed
/// chunks a few at once, then send the target a command naming it. Runs
/// beside the device's syncs, as the extension's upload does.
async fn send_file(api: Arc<Api>, shared: Arc<Shared>, to: Uuid, size: u64) {
    let stats = &shared.stats;
    let start = Instant::now();
    let Ok(blob) = timed(stats, "file-create", api.create_blob(&to.to_string(), size)).await else {
        return;
    };
    let failed = stream::iter(0..blob.chunks)
        .map(|n| {
            let len = ubs_proto::sealed_chunk_len(size, n).expect("chunk within the file") as usize;
            let sealed = shared.chunk[..len].to_vec();
            timed(
                stats,
                "file-chunk-put",
                api.file(api.client.put_blob_chunk(&blob.id, n as u32, sealed)),
            )
        })
        .buffer_unordered(CHUNKS_IN_FLIGHT)
        .any(|put| std::future::ready(put.is_err()))
        .await;
    if failed {
        let delete = api.file(api.client.delete_blob(&blob.id));
        let _ = timed(stats, "file-delete", delete).await;
        return;
    }
    let id = Uuid::parse_str(&blob.id).expect("blob id is a UUID");
    let payload = command(
        FILE,
        &[id.as_bytes(), &size.to_le_bytes(), &stamp(&shared, start)],
        FILE_COMMAND_LEN,
        &mut Rng::new(),
    );
    if timed(
        stats,
        "command-send",
        api.send_command(&to.to_string(), payload),
    )
    .await
    .is_ok()
    {
        stats.latency("file-upload", start.elapsed());
    }
}

/// What the extension's `FileReceiver` does with one file: download its
/// chunks a few at once, delete the blob, and tell the sender it is saved.
async fn receive_file(api: Arc<Api>, shared: Arc<Shared>, payload: Vec<u8>, sender: String) {
    let stats = &shared.stats;
    let (Some(id), Some(size)) = (
        payload.get(1..17).and_then(|b| Uuid::from_slice(b).ok()),
        payload
            .get(17..25)
            .map(|b| u64::from_le_bytes(b.try_into().expect("eight bytes"))),
    ) else {
        return;
    };
    let blob = id.to_string();
    let failed = stream::iter(0..ubs_proto::file_chunk_count(size))
        .map(|n| {
            timed(
                stats,
                "file-chunk-get",
                api.file(api.client.get_blob_chunk(&blob, n as u32)),
            )
        })
        .buffer_unordered(CHUNKS_IN_FLIGHT)
        .any(|get| std::future::ready(get.is_err()))
        .await;
    if failed {
        return;
    }
    let delete = api.file(api.client.delete_blob(&blob));
    let _ = timed(stats, "file-delete", delete).await;
    if let Some(took) = payload.get(25..33).and_then(|b| since_stamp(&shared, b)) {
        stats.latency("file-delivery", took);
    }
    let receipt = command(
        RECEIPT,
        &[&[FILE], payload.get(25..33).unwrap_or(&[0; 8])],
        RECEIPT_COMMAND_LEN,
        &mut Rng::new(),
    );
    let _ = timed(stats, "receipt-send", api.send_command(&sender, receipt)).await;
}

/// A push channel that is up.
struct Channel {
    link: Link,
    events: mpsc::UnboundedReceiver<Event>,
}

/// The next event; `None` once the connection is lost. Never, without one.
async fn next_event(channel: &mut Option<Channel>) -> Option<Event> {
    match channel {
        Some(channel) => channel.events.recv().await,
        None => std::future::pending().await,
    }
}

pub struct Device {
    user: usize,
    id: Uuid,
    peer: Option<Uuid>,
    token: String,
    api: Arc<Api>,
    shard: Arc<Shard>,
    model: ClientModel,
    /// Old Firefox: stopped 30 s after the last event.
    suspends: bool,
    cursors: [i64; 3],
    /// Whether the last pull of each collection reached its end, so an upload
    /// may go first: a conditional upload that succeeds proves nothing was missed.
    complete: [bool; 3],
    /// Local changes waiting to upload, per collection.
    dirty: [usize; 3],
    /// What the push channel said other devices wrote.
    news: [News; 3],
    /// The server dropped events, so anything may have changed.
    missed: bool,
    /// The server's epoch, as last heard.
    epoch: Option<String>,
    /// The `identity_tag` of the last state.
    known: Option<String>,
    /// Tab changes uploaded since the last snapshot.
    tab_changes: usize,
    rng: Rng,
    history_counter: u64,
    last_full_sync: Instant,
    shared: Arc<Shared>,
    /// A request was told the account moved to this cell; followed at the top
    /// of the loop, like the extension rewriting its token.
    moved_to: Mutex<Option<String>>,
}

fn new_api(shard: &Shard, token: &str, shared: &Shared) -> Arc<Api> {
    let client = Client::with_http(&shard.base_url, shard.http.clone()).with_token(token);
    Arc::new(Api::new(client, shared.stats.clone()))
}

fn outcome(e: &ClientError) -> String {
    e.status()
        .map_or_else(|| "transport".to_owned(), |s| s.as_u16().to_string())
}

fn is_conflict(e: &ClientError) -> bool {
    e.status().is_some_and(|s| s.as_u16() == 412)
}

/// How long an old Firefox background outlives its last event.
const IDLE_STOP_SECS: f64 = 30.0;
/// A sync also takes the changes due this soon after (`TOGETHER_MS`).
const TOGETHER_SECS: f64 = 15.0;

/// The extension's limit on retries after conflicts (`maxConflictRetries`).
const MAX_CONFLICTS: usize = 5;
const FAR: Duration = Duration::from_secs(1_000_000);

impl Device {
    pub fn new(user: &SeededUser, device: usize, shard: &Arc<Shard>, shared: Arc<Shared>) -> Self {
        let me = &user.devices[device];
        let peer = user.devices.iter().find(|d| d.id != me.id).map(|d| d.id);
        let mut rng = Rng::new();
        let suspends = rng.next_f64() < shared.behaviour.old_firefox;
        Device {
            user: user.index,
            id: me.id,
            peer,
            token: me.token.clone(),
            api: new_api(shard, &me.token, &shared),
            shard: shard.clone(),
            // What Firefox ran before its background was kept awake.
            model: if suspends {
                ClientModel::V1Opt
            } else {
                shared.behaviour.client
            },
            suspends,
            cursors: [user.history, user.bookmarks, user.tabs],
            complete: [true; 3],
            dirty: [0; 3],
            news: Default::default(),
            missed: false,
            epoch: None,
            known: None,
            // As if it had been running a while.
            tab_changes: (rng.next_f64() * (model::MAX_CHANGES + 1) as f64) as usize,
            rng,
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
        self.api = new_api(&self.shard, &self.token, &self.shared);
        true
    }

    /// [`timed`], noting a move to another cell for the loop to follow.
    async fn timed<T>(
        &self,
        op: &'static str,
        request: impl Future<Output = Result<T, ClientError>>,
    ) -> Result<T, ClientError> {
        let result = timed(&self.shared.stats, op, request).await;
        if let Err(e) = &result
            && let Some(cell) = e.moved_to()
        {
            *self.moved_to.lock().expect("moved lock") = Some(cell.to_owned());
        }
        result
    }

    fn auth(&self) -> ClientMessage {
        let tunnel = self.model == ClientModel::Tunnel;
        let server_keepalive = tunnel || self.model == ClientModel::V1Opt;
        ClientMessage::Auth {
            token: self.token.clone(),
            options: PushOptions {
                keepalive: server_keepalive.then(|| "server".to_owned()),
                // What the extension settles on where the network allows it.
                keepalive_ms: tunnel.then_some(180_000),
                requests: tunnel,
                client: tunnel.then(|| concat!("cli/", env!("CARGO_PKG_VERSION")).to_owned()),
                // Tabs are only published.
                watch: tunnel.then(|| vec!["history".to_owned(), "bookmarks".to_owned()]),
                known: self.known.clone().filter(|_| tunnel),
            },
        }
    }

    /// Opens the socket and authenticates. With requests over the channel,
    /// `ready` also brings the state.
    async fn connect(&self) -> anyhow::Result<(Ws, Option<Box<StateResponse>>)> {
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
        let auth = serde_json::to_string(&self.auth())?;
        let stats = &self.shared.stats;
        stats.record_http_bytes(0, HTTP_REQ_HDR, 0, HTTP_RESP_HDR);
        stats.record_ws_data(frame_len(auth.len(), true), 0);
        ws.send(Message::text(auth)).await?;
        let ready = tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(msg) = ws.next().await {
                match msg? {
                    Message::Text(t) if t.len() > 1 => {
                        stats.record_ws_data(0, frame_len(t.len(), false));
                        let ready = serde_json::from_str::<PushMessage>(&t)? == PushMessage::Ready;
                        return Ok(ready.then_some(None));
                    }
                    Message::Binary(b) => {
                        stats.record_ws_data(0, frame_len(b.len(), false));
                        let message = ubs_proto::frame::unpack(&b, usize::MAX)
                            .ok_or_else(|| anyhow::anyhow!("not a frame"))?;
                        return Ok(match ciborium::from_reader(&*message)? {
                            TunnelMessage::Ready { state } => Some(state),
                            _ => None,
                        });
                    }
                    _ => {}
                }
            }
            anyhow::Ok(None)
        })
        .await??;
        let state = ready.ok_or_else(|| anyhow::anyhow!("push channel refused"))?;
        Ok((ws, state))
    }

    /// Tries to connect once, recording how it went.
    async fn open(&mut self) -> Option<(Channel, Option<Box<StateResponse>>)> {
        let start = Instant::now();
        let stats = self.shared.stats.clone();
        match self.connect().await {
            Ok((ws, state)) => {
                stats.record("ws-connect", start.elapsed(), "ok");
                self.shared.connected.fetch_add(1, Ordering::Relaxed);
                let (link, events) = Link::start(ws, stats);
                if self.model == ClientModel::Tunnel {
                    self.api.set_link(Some(link.clone()));
                }
                Some((Channel { link, events }, state))
            }
            Err(e) => {
                stats.record("ws-connect", start.elapsed(), "transport");
                stats.error("ws-connect", format!("{e:#}"));
                None
            }
        }
    }

    /// Forgets the channel, so requests go over HTTP, and closes it if it is
    /// still open.
    fn close(&mut self, channel: &mut Option<Channel>) {
        if let Some(channel) = channel.take() {
            self.api.set_link(None);
            channel.link.close();
            self.shared.connected.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// How long to wait before the `failures`th attempt in a row to reconnect.
    fn retry_delay(&mut self, failures: usize) -> Duration {
        match self.model {
            ClientModel::Tunnel => model::reconnect_delay(failures, self.rng.next_f64()),
            // Right away, then once a second.
            _ if failures == 1 => Duration::ZERO,
            _ => Duration::from_secs(1),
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
                    self.api.get_records(COLLECTIONS[collection], &query),
                )
                .await
            else {
                self.complete[collection] = false;
                return;
            };
            self.epoch = Some(page.epoch);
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

    /// Reads what the push channel said changed: with the records it brought,
    /// if they start where this device has read up to, else by pulling.
    async fn read_news(&mut self, collection: usize, offer: Option<Offer>) {
        let cursor = self.cursors[collection];
        let known =
            offer.filter(|o| self.complete[collection] && Some(&o.epoch) == self.epoch.as_ref());
        match known {
            Some(o) if cursor >= o.last_modified => {}
            Some(o) if cursor == o.since => self.cursors[collection] = o.last_modified,
            _ => self.pull(collection).await,
        }
    }

    /// The next tab record: a change, the changes merged, or a new snapshot.
    fn tabs_record(&mut self) -> (RecordUpload, Option<usize>) {
        let snapshot = self.shared.behaviour.tabs_bytes;
        let change = (self.model == ClientModel::Tunnel)
            .then(|| model::next_change(self.tab_changes, snapshot))
            .flatten();
        let record = match change {
            Some((n, len)) => self.record(format!("{}.{n}", self.id), len),
            None => self.record(self.id.to_string(), snapshot),
        };
        (record, change.map(|(n, _)| n))
    }

    /// The records a collection's pending local changes upload.
    fn outgoing(&mut self, collection: usize) -> Vec<RecordUpload> {
        match collection {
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
        let publish_only =
            collection == TABS && matches!(self.model, ClientModel::V1Opt | ClientModel::Tunnel);
        let dirty = self.dirty[collection] > 0;
        // Only the current extension keeps the news for whichever sync is next.
        let news = if self.model == ClientModel::Tunnel {
            self.news[collection].take()
        } else {
            None
        };
        if !publish_only {
            match news {
                Some(offer) => self.read_news(collection, offer).await,
                None if start == Start::Pull || !self.complete[collection] => {
                    self.pull(collection).await;
                }
                None => {}
            }
        }
        if !dirty {
            return;
        }
        let (records, tab_change) = if collection == TABS {
            let (record, change) = self.tabs_record();
            (vec![record], change)
        } else {
            (self.outgoing(collection), None)
        };
        for _ in 0..=MAX_CONFLICTS {
            let start = Instant::now();
            self.shared.wrote(self.user, collection, start);
            let if_unmodified_since = (!publish_only).then_some(self.cursors[collection]);
            let result = self
                .timed(
                    "upload",
                    self.api
                        .upload_records(COLLECTIONS[collection], &records, if_unmodified_since),
                )
                .await;
            match result {
                Ok(r) => {
                    self.uploaded(collection, r.modified, tab_change);
                    return;
                }
                Err(e) if is_conflict(&e) && !publish_only => {
                    self.pull(collection).await;
                }
                Err(_) => return,
            }
        }
    }

    fn uploaded(&mut self, collection: usize, modified: i64, tab_change: Option<usize>) {
        if collection == TABS {
            self.tab_changes = tab_change.unwrap_or(0);
        }
        self.cursors[collection] = modified;
        self.complete[collection] = true;
        self.dirty[collection] = 0;
    }

    /// The local changes of several collections in one request
    /// (`extension/src/sync/together.ts`). If it is refused they stay, for each
    /// collection to upload its own.
    async fn upload_together(&mut self, collections: &[usize]) {
        let ready = |d: &Self, c: usize| {
            d.dirty[c] > 0 && (c == TABS || d.complete[c] && d.news[c].is_none())
        };
        let parts: Vec<usize> = collections
            .iter()
            .copied()
            .filter(|&c| ready(self, c))
            .collect();
        if parts.len() < 2 {
            return;
        }
        let mut tab_change = None;
        let mut uploads = vec![];
        for &c in &parts {
            let records = if c == TABS {
                let (record, change) = self.tabs_record();
                tab_change = change;
                vec![record]
            } else {
                self.outgoing(c)
            };
            uploads.push(CollectionUpload {
                collection: COLLECTIONS[c].into(),
                since: (c != TABS).then_some(self.cursors[c]),
                records,
            });
            self.shared.wrote(self.user, c, Instant::now());
        }
        let request = self.api.upload_collections(&uploads);
        if let Ok(results) = self.timed("upload", request).await {
            for (&c, r) in parts.iter().zip(results) {
                self.uploaded(c, r.modified, tab_change);
            }
        }
    }

    /// The extension's `syncAll`: every collection, then its after-sync work
    /// (account keys, device list, commands). `brought` is the state the push
    /// channel's `ready` came with.
    async fn full_sync(&mut self, brought: Option<Box<StateResponse>>) {
        let start = Instant::now();
        self.last_full_sync = start;
        let mut unchanged = [false; 3];
        let mut state = brought;
        if state.is_none() && matches!(self.model, ClientModel::V1Opt | ClientModel::Tunnel) {
            state = self
                .timed("state", self.api.state(self.known.as_deref()))
                .await
                .ok()
                .map(Box::new);
            // Without it the current extension's sync fails.
            if state.is_none() && self.model == ClientModel::Tunnel {
                return;
            }
        }
        let listed = match &state {
            Some(st) => Some(st.collections.clone()),
            None if self.model == ClientModel::Lean => {
                self.timed("collections", self.api.collections()).await.ok()
            }
            None => None,
        };
        if let Some(list) = listed {
            for (c, name) in COLLECTIONS.iter().enumerate() {
                let at = list
                    .iter()
                    .find(|i| i.name == *name)
                    .map_or(0, |i| i.last_modified);
                unchanged[c] = at == self.cursors[c];
            }
        }
        let used_state = state.is_some();
        // The current extension takes the commands from the state; the one
        // before it asked for them all the same.
        let commands = state.and_then(|st| {
            self.epoch = Some(st.epoch);
            if self.model == ClientModel::Tunnel {
                self.known = Some(st.identity_tag);
            }
            (self.model == ClientModel::Tunnel).then_some(st.commands)
        });
        for (c, unchanged) in unchanged.into_iter().enumerate() {
            let how = if unchanged {
                Start::Upload
            } else {
                Start::Pull
            };
            self.sync_collection(c, how).await;
        }
        if !used_state {
            let _ = self.timed("account-keys", self.api.me()).await;
            let _ = self.timed("devices", self.api.devices()).await;
        }
        match commands {
            Some(commands) => self.handle_commands(commands).await,
            None => self.receive_commands().await,
        }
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

    async fn receive_commands(&mut self) {
        if let Ok(commands) = self.timed("command-list", self.api.commands()).await {
            self.handle_commands(commands).await;
        }
    }

    /// Handles each waiting command like the extension: a tab is opened and
    /// answered with a receipt; a file is fetched beside the device's syncs,
    /// which sends its receipt once saved; a receipt only updates the sender.
    async fn handle_commands(&mut self, commands: Vec<Command>) {
        for c in commands {
            let _ = self.timed("command-ack", self.api.ack_command(&c.id)).await;
            match c.payload.first() {
                Some(&TAB) => {
                    let receipt = command(RECEIPT, &[&[TAB]], RECEIPT_COMMAND_LEN, &mut self.rng);
                    let send = self.api.send_command(&c.sender_device, receipt);
                    let _ = self.timed("receipt-send", send).await;
                }
                Some(&FILE) => {
                    tokio::spawn(receive_file(
                        self.api.clone(),
                        self.shared.clone(),
                        c.payload,
                        c.sender_device,
                    ));
                }
                Some(&RECEIPT) if c.payload.get(1) == Some(&FILE) => {
                    if let Some(took) = c
                        .payload
                        .get(2..10)
                        .and_then(|b| since_stamp(&self.shared, b))
                    {
                        self.shared.stats.latency("file-receipt", took);
                    }
                }
                _ => {}
            }
        }
    }

    /// What the extension does once its push channel is reconnected after
    /// losing it, or `dropped` is false and it replaced it.
    async fn on_ready(&mut self, state: Option<Box<StateResponse>>, dropped: bool) {
        // Spread out, so a server restart doesn't bring everyone back at once.
        // The current extension has already waited, before connecting.
        let spread = match self.model {
            ClientModel::Lean | ClientModel::V1Opt => true,
            ClientModel::Tunnel => state.is_none() && dropped,
            ClientModel::Full | ClientModel::Targeted => false,
        };
        if spread {
            let wait = Duration::from_secs_f64(10.0 * self.rng.next_f64());
            tokio::time::sleep(wait).await;
        }
        self.full_sync(state).await;
        if self.model == ClientModel::Full {
            // `onReady` also processes commands itself, on top of the sync's.
            self.receive_commands().await;
        }
    }

    /// An old Firefox background that just started: it synced by itself and
    /// again once its push channel was up.
    async fn on_wake(&mut self) {
        self.full_sync(None).await;
        self.full_sync(None).await;
    }

    /// Notes what the push channel said changed; true if a sync is due for it.
    fn on_changed(&mut self, collections: &[String]) -> bool {
        let tunnel = self.model == ClientModel::Tunnel;
        let publish_only = tunnel || self.model == ClientModel::V1Opt;
        let mut any = false;
        for (c, name) in COLLECTIONS.iter().enumerate() {
            if c == TABS && publish_only {
                continue;
            }
            if collections.is_empty() || collections.iter().any(|n| n == name) {
                self.pushed(c);
                self.news[c] = Some(None);
                any = true;
            }
        }
        self.missed |= tunnel && collections.is_empty();
        any
    }

    /// Notes the records the push channel brought.
    fn on_records(&mut self, change: &RecordChange) {
        if let Some(c) = COLLECTIONS.iter().position(|n| *n == change.collection) {
            self.pushed(c);
            model::offer(&mut self.news[c], change.into());
        }
    }

    /// Times how long another device's upload took to be heard of.
    fn pushed(&self, collection: usize) {
        if let Some(at) = self.shared.take_write(self.user, collection) {
            self.shared.stats.latency("push-delivery", at.elapsed());
        }
    }

    pub async fn run(mut self) {
        let mut stop = self.shared.stop.clone();
        let mut storm = self.shared.storm.clone();
        storm.mark_unchanged();
        let b = self.shared.behaviour.clone();
        let targeted = self.model != ClientModel::Full;
        // While the push channel is up, the 5-minute alarm skips until this long
        // after the last full sync.
        let skip_within = match self.model {
            ClientModel::Tunnel => b.scaled(59.0 * 60.0),
            ClientModel::Lean | ClientModel::V1Opt => b.scaled(14.0 * 60.0),
            ClientModel::Full | ClientModel::Targeted => Duration::ZERO,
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
        let mut next_ping = if matches!(self.model, ClientModel::V1Opt | ClientModel::Tunnel) {
            now + FAR
        } else {
            now + b.scaled(20.0).mul_f64(self.rng.next_f64())
        };
        let mut next_file = if b.send_file > 0.0 {
            now + self.rng.exp(b.scaled(b.send_file))
        } else {
            now + FAR
        };
        // Debounced syncs. The full model has one timer (`Syncer.schedule`) that
        // runs `syncAll`; the targeted one has a timer per collection. A push
        // `Changed` restarts its own one-second timer (`CHANGE_DEBOUNCE_MS`).
        let mut local_due = [now + FAR; 3];
        let mut changed_due = now + FAR;

        // The push channel, and while it is down, when to try again. An old
        // Firefox starts stopped, so it has neither until something happens.
        let mut channel: Option<Channel> = None;
        let mut connect_at = if self.suspends { now + FAR } else { now };
        let mut failures = 0;
        let mut started_up = false;
        let mut dropped = false;
        let mut storm_began = None;
        let mut stop_at = now + FAR;
        let mut asleep = self.suspends;
        if asleep {
            self.shared.asleep.fetch_add(1, Ordering::Relaxed);
        }

        loop {
            let next_local = *local_due.iter().min().expect("three collections");
            // Whether something happened that keeps an old Firefox running.
            let mut active = false;
            tokio::select! {
                _ = stop.changed() => break,
                _ = storm.changed() => {
                    if channel.is_some() {
                        storm_began = Some(Instant::now());
                        self.close(&mut channel);
                        (failures, dropped) = (1, true);
                        connect_at = Instant::now() + self.retry_delay(failures);
                    } else {
                        // Stopped or already reconnecting: nothing to recover.
                        self.shared.storm_recovered.fetch_add(1, Ordering::Relaxed);
                    }
                }
                _ = sleep_until(connect_at) => {
                    connect_at = Instant::now() + FAR;
                    let Some((up, state)) = self.open().await else {
                        failures += 1;
                        connect_at = Instant::now() + self.retry_delay(failures);
                        continue;
                    };
                    channel = Some(up);
                    failures = 0;
                    if std::mem::take(&mut asleep) {
                        self.shared.asleep.fetch_sub(1, Ordering::Relaxed);
                        self.on_wake().await;
                    } else if started_up {
                        self.on_ready(state, std::mem::take(&mut dropped)).await;
                    } else {
                        // Already in sync; only the epoch is new to it.
                        self.epoch = state.map(|s| s.epoch);
                    }
                    started_up = true;
                    if let Some(began) = storm_began.take() {
                        self.shared.stats.latency("storm-recovery", began.elapsed());
                        self.shared.storm_recovered.fetch_add(1, Ordering::Relaxed);
                    }
                }
                event = next_event(&mut channel) => match event {
                    Some(Event::Push(PushMessage::Changed { collections })) => {
                        if self.on_changed(&collections) {
                            changed_due = Instant::now() + b.scaled(1.0);
                        }
                    }
                    Some(Event::Records(change)) => {
                        self.on_records(&change);
                        changed_due = Instant::now() + b.scaled(1.0);
                    }
                    Some(Event::Command(command)) => self.handle_commands(vec![*command]).await,
                    Some(Event::Push(PushMessage::Command)) => self.receive_commands().await,
                    Some(Event::Push(PushMessage::DeviceRevoked)) => break,
                    Some(Event::Push(PushMessage::AccountMoved { cell })) => {
                        *self.moved_to.lock().expect("moved lock") = Some(cell);
                    }
                    Some(Event::Push(_)) => {}
                    None => {
                        // Whatever was pushed while disconnected is gone.
                        self.shared.stats.ws_drops.fetch_add(1, Ordering::Relaxed);
                        self.close(&mut channel);
                        (failures, dropped) = (1, true);
                        connect_at = Instant::now() + self.retry_delay(failures);
                    }
                },
                _ = sleep_until(next_sync) => {
                    active = true;
                    // Stopped, the alarm starts it, which syncs.
                    if !asleep && self.last_full_sync.elapsed() >= skip_within {
                        self.full_sync(None).await;
                    }
                    next_sync = Instant::now() + b.scaled(b.full_sync);
                }
                _ = sleep_until(changed_due) => {
                    changed_due = Instant::now() + FAR;
                    if targeted && !std::mem::take(&mut self.missed) {
                        for c in 0..COLLECTIONS.len() {
                            // A sync that ran meanwhile took the news it needed.
                            let waiting = if self.model == ClientModel::Tunnel {
                                self.news[c].is_some()
                            } else {
                                self.news[c].take().is_some()
                            };
                            if waiting {
                                self.sync_collection(c, Start::Pull).await;
                            }
                        }
                    } else {
                        self.news = Default::default();
                        self.full_sync(None).await;
                        local_due = [Instant::now() + FAR; 3];
                    }
                }
                _ = sleep_until(next_local) => {
                    let now = Instant::now();
                    if targeted {
                        let until = match self.model {
                            ClientModel::Tunnel => now + b.scaled(TOGETHER_SECS),
                            _ => now,
                        };
                        let mut ready = vec![];
                        for (c, due) in local_due.iter_mut().enumerate() {
                            if *due <= until {
                                *due = now + FAR;
                                ready.push(c);
                            }
                        }
                        if self.model == ClientModel::Tunnel {
                            self.upload_together(&ready).await;
                        }
                        // What went up together has nothing left to upload.
                        for c in ready {
                            self.sync_collection(c, Start::Upload).await;
                        }
                    } else {
                        local_due = [now + FAR; 3];
                        self.full_sync(None).await;
                    }
                }
                _ = sleep_until(next_tab) => {
                    active = true;
                    self.dirty[TABS] = 1;
                    self.debounce(&mut local_due, TABS, b.scaled(5.0));
                    next_tab = Instant::now() + self.rng.exp(b.scaled(b.tab_change));
                }
                _ = sleep_until(next_visit) => {
                    active = true;
                    self.dirty[HISTORY] += 1;
                    self.debounce(&mut local_due, HISTORY, b.scaled(15.0));
                    next_visit = Instant::now() + self.rng.exp(b.scaled(b.history_visit));
                }
                _ = sleep_until(next_bookmark) => {
                    active = true;
                    self.dirty[BOOKMARKS] += 1;
                    self.debounce(&mut local_due, BOOKMARKS, b.scaled(5.0));
                    next_bookmark = Instant::now() + self.rng.exp(b.scaled(b.bookmark_change));
                }
                _ = sleep_until(next_ping) => {
                    if let Some(channel) = &channel {
                        channel.link.ping();
                    }
                    next_ping = Instant::now() + b.scaled(20.0);
                }
                _ = sleep_until(next_send) => {
                    active = true;
                    if let Some(peer) = self.peer {
                        let payload = command(TAB, &[], TAB_COMMAND_LEN, &mut self.rng);
                        let to = peer.to_string();
                        let _ = self.timed("command-send", self.api.send_command(&to, payload)).await;
                    }
                    next_send = Instant::now() + self.rng.exp(b.scaled(b.send_tab));
                }
                _ = sleep_until(next_file) => {
                    active = true;
                    if let Some(peer) = self.peer {
                        let size = self.rng.log_uniform(MIN_FILE, b.max_file_bytes);
                        tokio::spawn(send_file(self.api.clone(), self.shared.clone(), peer, size));
                    }
                    next_file = Instant::now() + self.rng.exp(b.scaled(b.send_file));
                }
                _ = sleep_until(stop_at) => {
                    stop_at = Instant::now() + FAR;
                    // The browser says it is about to stop, so what waits goes now.
                    for (c, due) in local_due.iter_mut().enumerate() {
                        if *due < Instant::now() + FAR / 2 {
                            self.sync_collection(c, Start::Upload).await;
                        }
                        *due = Instant::now() + FAR;
                    }
                    changed_due = Instant::now() + FAR;
                    connect_at = Instant::now() + FAR;
                    if !std::mem::replace(&mut asleep, true) {
                        self.shared.asleep.fetch_add(1, Ordering::Relaxed);
                    }
                    self.close(&mut channel);
                }
            }
            if self.suspends && active {
                stop_at = Instant::now() + b.scaled(IDLE_STOP_SECS);
                if asleep {
                    connect_at = connect_at.min(Instant::now());
                }
            }
            let moved = self.moved_to.lock().expect("moved lock").take();
            if let Some(cell) = moved
                && self.follow(&cell)
            {
                self.close(&mut channel);
                (failures, dropped) = (0, false);
                connect_at = Instant::now();
            }
        }
        self.close(&mut channel);
    }

    /// Schedules a sync `after` from now unless one is due sooner. The full
    /// model keeps one timer for every collection, like `Syncer.schedule`.
    fn debounce(&self, due: &mut [Instant; 3], collection: usize, after: Duration) {
        let at = Instant::now() + after;
        if self.model != ClientModel::Full {
            due[collection] = due[collection].min(at);
        } else {
            let earliest = due.iter().min().copied().unwrap_or(at).min(at);
            *due = [earliest; 3];
        }
    }
}
