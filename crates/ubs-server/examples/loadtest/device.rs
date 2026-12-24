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

use futures_util::{SinkExt, StreamExt, stream};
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
    /// The extension in early October 2026. A local change syncs only its collection and uploads first, pulling
    /// only on a 412; push `Changed` pulls only the named collections; the
    /// account keys, device list and commands are fetched on full syncs only.
    Targeted,
    /// The current extension: `Targeted`, plus a full sync asks which
    /// collections changed (`GET /collections`) and pulls only those; the
    /// periodic sync runs every 15 minutes while the push channel is up; and
    /// the catch-up after a lost connection waits a random 0-10 s.
    Lean,
    /// Trimmed `/v1` optimization: publish-only tabs (no tab pulls or 412s),
    /// combined `GET /v1/state` (collections + account keys + devices + epoch),
    /// and one-way 1-byte server keepalive every 25 s.
    V1Opt,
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
}

impl Behaviour {
    fn scaled(&self, secs: f64) -> Duration {
        Duration::from_secs_f64(secs / self.speed)
    }
}

/// Typical HTTP/1.1 request and response header sizes for authenticated API calls.
const HTTP_REQ_HDR: u64 = 260;
const HTTP_RESP_HDR: u64 = 180;
/// Realistic 20-tab encrypted snapshot size, identical across `lean` and `v1-opt`.
const TABS_SNAPSHOT_LEN: usize = 4096;

fn cbor_len<T: serde::Serialize>(value: &T) -> u64 {
    let mut buf = Vec::new();
    let _ = ciborium::into_writer(value, &mut buf);
    buf.len() as u64
}

fn json_len<T: serde::Serialize>(value: &T) -> u64 {
    serde_json::to_vec(value).map_or(0, |v| v.len() as u64)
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
            stats: Stats::default(),
            behaviour,
            writes: (0..WRITE_SHARDS).map(|_| Mutex::default()).collect(),
            connected: AtomicUsize::new(0),
            storm_recovered: AtomicUsize::new(0),
            stop,
            storm,
            epoch: Instant::now(),
            chunk,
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
async fn send_file(client: Client, shared: Arc<Shared>, to: Uuid, size: u64) {
    let stats = &shared.stats;
    let start = Instant::now();
    let Ok(blob) = timed(
        stats,
        "file-create",
        client.create_blob(&to.to_string(), size),
    )
    .await
    else {
        return;
    };
    let failed = stream::iter(0..blob.chunks)
        .map(|n| {
            let len = ubs_proto::sealed_chunk_len(size, n).expect("chunk within the file") as usize;
            let sealed = shared.chunk[..len].to_vec();
            timed(
                stats,
                "file-chunk-put",
                client.put_blob_chunk(&blob.id, n as u32, sealed),
            )
        })
        .buffer_unordered(CHUNKS_IN_FLIGHT)
        .any(|put| std::future::ready(put.is_err()))
        .await;
    if failed {
        let _ = timed(stats, "file-delete", client.delete_blob(&blob.id)).await;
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
        client.send_command(&to.to_string(), payload),
    )
    .await
    .is_ok()
    {
        stats.latency("file-upload", start.elapsed());
    }
}

/// What the extension's `FileReceiver` does with one file: download its
/// chunks a few at once, delete the blob, and tell the sender it is saved.
async fn receive_file(client: Client, shared: Arc<Shared>, payload: Vec<u8>, sender: String) {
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
                client.get_blob_chunk(&blob, n as u32),
            )
        })
        .buffer_unordered(CHUNKS_IN_FLIGHT)
        .any(|get| std::future::ready(get.is_err()))
        .await;
    if failed {
        return;
    }
    let _ = timed(stats, "file-delete", client.delete_blob(&blob)).await;
    if let Some(took) = payload.get(25..33).and_then(|b| since_stamp(&shared, b)) {
        stats.latency("file-delivery", took);
    }
    let receipt = command(
        RECEIPT,
        &[&[FILE], payload.get(25..33).unwrap_or(&[0; 8])],
        RECEIPT_COMMAND_LEN,
        &mut Rng::new(),
    );
    let _ = timed(stats, "receipt-send", client.send_command(&sender, receipt)).await;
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
            options: ubs_proto::PushOptions {
                keepalive: (self.shared.behaviour.client == ClientModel::V1Opt)
                    .then(|| "server".to_owned()),
                ..Default::default()
            },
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
            self.shared
                .stats
                .record_http_bytes(0, HTTP_REQ_HDR, cbor_len(&page), HTTP_RESP_HDR);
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
            TABS => vec![self.record(self.id.to_string(), TABS_SNAPSHOT_LEN)],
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
        let publish_only = collection == TABS && self.shared.behaviour.client == ClientModel::V1Opt;
        let dirty = self.dirty[collection] > 0;
        if !publish_only && (start == Start::Pull || !self.complete[collection]) {
            self.pull(collection).await;
        }
        if !dirty {
            return;
        }
        let records = self.outgoing(collection);
        let req_bytes = cbor_len(&records);
        for _ in 0..=MAX_CONFLICTS {
            let start = Instant::now();
            self.shared.wrote(self.user, collection, start);
            let if_unmodified_since = (!publish_only).then_some(self.cursors[collection]);
            let result = self
                .timed(
                    "upload",
                    self.client.upload_records(
                        COLLECTIONS[collection],
                        &records,
                        if_unmodified_since,
                    ),
                )
                .await;
            match result {
                Ok(r) => {
                    self.shared.stats.record_http_bytes(
                        req_bytes,
                        HTTP_REQ_HDR,
                        cbor_len(&r),
                        HTTP_RESP_HDR,
                    );
                    self.cursors[collection] = r.modified;
                    self.complete[collection] = true;
                    self.dirty[collection] = 0;
                    return;
                }
                Err(e) if is_conflict(&e) && !publish_only => {
                    self.shared
                        .stats
                        .record_http_bytes(req_bytes, HTTP_REQ_HDR, 64, HTTP_RESP_HDR);
                    self.pull(collection).await;
                }
                Err(_) => return,
            }
        }
    }

    /// The extension's `syncAll`: every collection, then its after-sync work
    /// (account keys, device list, commands).
    async fn full_sync(&mut self) {
        let start = Instant::now();
        self.last_full_sync = start;
        let mut unchanged = [false; 3];
        let mut used_state = false;
        if self.shared.behaviour.client == ClientModel::V1Opt {
            if let Ok(st) = self.timed("state", self.client.state()).await {
                used_state = true;
                self.shared
                    .stats
                    .record_http_bytes(0, HTTP_REQ_HDR, cbor_len(&st), HTTP_RESP_HDR);
                for (c, name) in COLLECTIONS.iter().enumerate() {
                    let at = st
                        .collections
                        .iter()
                        .find(|i| i.name == *name)
                        .map_or(0, |i| i.last_modified);
                    unchanged[c] = at == self.cursors[c];
                }
            }
        } else if self.shared.behaviour.client == ClientModel::Lean
            && let Ok(list) = self.timed("collections", self.client.collections()).await
        {
            self.shared
                .stats
                .record_http_bytes(0, HTTP_REQ_HDR, json_len(&list), HTTP_RESP_HDR);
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
        if !used_state {
            if let Ok(keys) = self.timed("account-keys", self.client.me()).await {
                self.shared.stats.record_http_bytes(
                    0,
                    HTTP_REQ_HDR,
                    json_len(&keys),
                    HTTP_RESP_HDR,
                );
            }
            if let Ok(devs) = self.timed("devices", self.client.devices()).await {
                self.shared.stats.record_http_bytes(
                    0,
                    HTTP_REQ_HDR,
                    json_len(&devs),
                    HTTP_RESP_HDR,
                );
            }
        }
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

    /// Handles each waiting command like the extension: a tab is opened and
    /// answered with a receipt; a file is fetched beside the device's syncs,
    /// which sends its receipt once saved; a receipt only updates the sender.
    async fn receive_commands(&mut self) {
        let Ok(commands) = self.timed("command-list", self.client.commands()).await else {
            return;
        };
        self.shared
            .stats
            .record_http_bytes(0, HTTP_REQ_HDR, cbor_len(&commands), HTTP_RESP_HDR);
        for c in commands {
            let _ = self
                .timed("command-ack", self.client.ack_command(&c.id))
                .await;
            self.shared
                .stats
                .record_http_bytes(0, HTTP_REQ_HDR, 0, HTTP_RESP_HDR);
            match c.payload.first() {
                Some(&TAB) => {
                    let receipt = command(RECEIPT, &[&[TAB]], RECEIPT_COMMAND_LEN, &mut self.rng);
                    let rlen = receipt.len() as u64 + 16;
                    let _ = self
                        .timed(
                            "receipt-send",
                            self.client.send_command(&c.sender_device, receipt),
                        )
                        .await;
                    self.shared
                        .stats
                        .record_http_bytes(rlen, HTTP_REQ_HDR, 32, HTTP_RESP_HDR);
                }
                Some(&FILE) => {
                    tokio::spawn(receive_file(
                        self.client.clone(),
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
    /// losing it.
    async fn on_ready(&mut self) {
        if matches!(
            self.shared.behaviour.client,
            ClientModel::Lean | ClientModel::V1Opt
        ) {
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
        let skip_within = if matches!(b.client, ClientModel::Lean | ClientModel::V1Opt) {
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
        let mut next_ping = if b.client != ClientModel::V1Opt {
            now + b.scaled(20.0).mul_f64(self.rng.next_f64())
        } else {
            now + FAR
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
                    Some(Ok(Message::Text(t))) => {
                        if t.len() <= 1 {
                            // One-way 1-byte server keepalive frame (+2 B WS frame header).
                            self.shared.stats.record_ws_keepalive(t.len() as u64 + 2, 1);
                            continue;
                        }
                        match serde_json::from_str::<PushMessage>(&t) {
                            Ok(PushMessage::Pong) => {
                                self.shared.stats.record_ws_keepalive(t.len() as u64 + 2, 1);
                            }
                            Ok(PushMessage::Changed { collections }) => {
                                self.shared.stats.record_ws_data(t.len() as u64 + 2);
                                let mut any = false;
                                for (c, name) in COLLECTIONS.iter().enumerate() {
                                    if c == TABS && b.client == ClientModel::V1Opt {
                                        continue;
                                    }
                                    if collections.is_empty() || collections.iter().any(|n| n == name) {
                                        if let Some(at) = self.shared.take_write(self.user, c) {
                                            self.shared.stats.latency("push-delivery", at.elapsed());
                                        }
                                        changed[c] = true;
                                        any = true;
                                    }
                                }
                                if any {
                                    changed_due = Instant::now() + b.scaled(1.0);
                                }
                            }
                            Ok(PushMessage::Command) => {
                                self.shared.stats.record_ws_data(t.len() as u64 + 2);
                                self.receive_commands().await;
                            }
                            Ok(PushMessage::DeviceRevoked) => break,
                            Ok(PushMessage::AccountMoved { cell }) => *self.moved_to.lock().expect("moved lock") = Some(cell),
                            _ => {}
                        }
                    }
                    Some(Ok(Message::Ping(p))) => {
                        // Server WebSocket ping (+ client pong reply).
                        self.shared.stats.record_ws_keepalive(p.len() as u64 + 2 + 6, 2);
                    }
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
                _ = sleep_until(next_ping) => {
                    let ping = serde_json::to_string(&ClientMessage::Ping).unwrap();
                    self.shared.stats.record_ws_keepalive(ping.len() as u64 + 6, 1);
                    let _ = ws.send(Message::text(ping)).await;
                    next_ping = Instant::now() + b.scaled(20.0);
                }
                _ = sleep_until(next_send) => {
                    if let Some(peer) = self.peer {
                        let payload = command(TAB, &[], TAB_COMMAND_LEN, &mut self.rng);
                        let clen = payload.len() as u64 + 16;
                        let _ = self.timed("command-send", self.client.send_command(&peer.to_string(), payload)).await;
                        self.shared.stats.record_http_bytes(clen, HTTP_REQ_HDR, 32, HTTP_RESP_HDR);
                    }
                    next_send = Instant::now() + self.rng.exp(b.scaled(b.send_tab));
                }
                _ = sleep_until(next_file) => {
                    if let Some(peer) = self.peer {
                        let size = self.rng.log_uniform(MIN_FILE, b.max_file_bytes);
                        tokio::spawn(send_file(self.client.clone(), self.shared.clone(), peer, size));
                    }
                    next_file = Instant::now() + self.rng.exp(b.scaled(b.send_file));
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
