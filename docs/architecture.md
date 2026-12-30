# Architecture

Universal Browser Sync keeps open tabs, history and bookmarks in step between
Firefox and Chrome, and sends tabs between devices. It has three parts: a
browser extension, a server, and a small Rust crypto core shared by both.

The central design choice is a **blind store**. The server holds ciphertext
and opaque IDs and never learns what it stores. Everything that needs to
understand the data (encrypting, merging, conflict resolution) runs on the
clients. This keeps the server small and means a compromised server leaks
metadata (how much, when) but not content.

```text
┌───────────── Browser extension (WXT, TypeScript, MV3) ─────────────┐
│  popup / options UI                                                │
│        │ runtime messages                                          │
│  background: controller ─ account ─ sync engine ─ push (WebSocket) │
│        │            collections: tabs · history · bookmarks        │
│        │            commands (send tab)                            │
│  ubs-wasm  ◄── the same Rust crypto as the CLI and tests           │
└───────────────┬────────────────────────────────────────────────────┘
                │ HTTPS: JSON for control, CBOR for records · WSS: "something changed"
┌───────────────▼──────────────── ubs-server (axum) ─────────────────┐
│  accounts · devices · record store · commands · pairing relay      │
│  rate limits · quotas · push hub                                   │
└───────────────┬────────────────────────────────────────────────────┘
                ▼
            SQLite  (one database file, with backups beside it)
```

## Repository layout

| Path | Role |
|---|---|
| `crates/ubs-crypto` | Key derivation, record encryption, device pairing. Pure Rust, the single source of truth for cryptography. |
| `crates/ubs-wasm` | `ubs-crypto` compiled with wasm-bindgen for the extension. Parity tests check it matches native output. |
| `crates/ubs-proto` | Wire types shared by server and clients (serde, plus OpenAPI schemas behind a feature). |
| `crates/ubs-store-proto` | The storage protocol: the account export that moves accounts between cells, the rules every backend applies, and the wire protocol a server uses to reach a storage service in another process. |
| `crates/ubs-store-conformance` | Black-box checks that any storage service must pass before it carries accounts. |
| `crates/ubs-server` | The sync server: axum, sqlx, SQLite. |
| `crates/ubs-cli` | Rust client library and the `ubs` command-line client. Doubles as a second device in end-to-end tests. |
| `extension/` | The browser extension. One codebase builds `chrome-mv3` and `firefox-mv3`. |
| `deploy/` | Dockerfile and Unraid template for self-hosting (`docker-compose.yml` is at the repo root). |

The crypto is written once. The server never links it for decryption (it has
no keys); the CLI, the tests and the extension (through WebAssembly) share one
implementation, so there are not two to keep in sync.

## Trust model

| Party | Knows | Does not know |
|---|---|---|
| **Client** | Passphrase, account key, all plaintext | |
| **Server** | Login names, devices' last-seen times, collection size buckets and change times, command timing, sizes of files sent between devices | Passphrase, account key, any URL, title, bookmark or tab |
| **Network** | TLS-protected traffic between client and server | |

A malicious server can withhold or replay old versions of records, but cannot
read or forge them. See [crypto.md](crypto.md) for key hierarchy, record
format, pairing, and the limits of these guarantees.

## Server

A single binary. All state lives in one SQLite database file, which the
server opens in WAL mode: a pool of read-only connections serves reads, and
one writer connection takes writes one at a time. The server is one process;
it doesn't run as replicas.

**Layers**, in request order:

1. Rate limiting (per client IP, with a stricter budget for sign-up, login,
   recovery and joining a pairing) and metrics.
2. Body-size limit.
3. Authentication: an `Authorization: Bearer` device token, looked up by its
   SHA-256 hash. Failed passphrase checks are additionally throttled per
   login, whatever address they come from, and wrong invite codes overall.
   These counters live in the store (`throttle_take`, `throttle_give_back`),
   so servers sharing a store share them.
4. Handlers in `routes/`: `accounts`, `devices`, `records`, `commands`,
   `pairing`. Each carries `utoipa` annotations that produce the OpenAPI
   document.
5. The store (`store/`), the only code that touches the database.

**Storage.** Handlers validate requests, hash secrets and shape responses;
everything that reads or writes the database goes through the traits in
`store/mod.rs` (`AccountStore`, `RecordStore`, ...). Each method is one use
case and runs its whole transaction inside the backend, so a backend can use
its own locking and bulk statements and a request costs no extra round trips.
`Store` is one of two backends: `store/sqlite`, in the server's process, or
`store/remote`, a storage service in another process that speaks the wire
protocol in `ubs-store-proto` (`UBS_STORE=remote`). Each storage method is
listed once, in `store/methods.rs`, which forwards it to either backend and
serves it for `ubs-server store-serve`, the reference storage service on
SQLite. Rules every backend must apply the same way (monotonic timestamps,
quota accounting) live in `ubs_store_proto::rules`. CI fails if `sqlx` appears
outside `store/`, `bus/` and `error.rs`.

**Data model** (`migrations/`):

| Table | Holds |
|---|---|
| `accounts` | Login, Argon2id hash of the auth key, KDF salt and parameters, the account key wrapped by the passphrase and by the recovery key, limits (quota, denied collections, retention, largest file) and usage, the account's latest timestamp |
| `devices` | One row per signed-in browser: the name and browser sealed under the account key, token hash, last seen. Deleting the row revokes the device |
| `collections` | Name and last-modified time per account and collection |
| `records` | `(account, collection, id)` → ciphertext, timestamp, tombstone flag, optional expiry |
| `commands` | Encrypted send-tab and send-file messages waiting for a target device |
| `blobs`, `blob_chunks` | Files waiting for the device they were sent to, and which of their 1 MiB chunks have arrived. The encrypted chunks themselves are files beside the database (`ubs.db-files/<blob>/<n>`), so they never pass through the writer connection; `blob_trash` lists deleted blobs whose files are still to be removed |
| `pairing_channels` | Short-lived relay for adding a device (two minutes): public keys, both sides' sealed details, the hash of the join token and of the new device's self-made token |
| `invites` | Hashed single-use sign-up codes |

**Concurrency.** Writes go one at a time through the writer connection, each
in a transaction that takes SQLite's write lock up front (`BEGIN IMMEDIATE`),
so a write never sees another's partial state. That makes timestamps strictly
increasing (even if the server clock
steps back) and makes the `X-If-Unmodified-Since` precondition race-free: a
device that uploads on stale data gets `412` and must pull and merge first.
Reads page by `(modified, id)`, so a record updated mid-paging is still seen.

**Quotas and limits.** Each record costs its payload plus a fixed overhead against a
per-account quota, tracked in a running `used_bytes`. Beside the quota, an
account may have collections it may not grow and a retention that caps
record TTLs. Each limit is the account's own or the server's default, and the
upload's transaction checks them all, so they hold the same for a remote store. An hourly job deletes expired records, commands, files, pairings and invites, and old
tombstones. Each collection remembers the newest tombstone purged, and pages
report it, so a device that hadn't read that far knows it missed deletions.

**Push.** Store writes return the events they produced, and once the write
has committed the bus (`bus/`) hands them to the hub, which fans them out to
WebSocket connections, filtered by account and device. A write that fails
sends nothing. Messages carry no data, only "collection X changed" or "you
have a command"; clients respond by syncing over HTTP.

**Backups.** The server copies its database into `UBS_BACKUP_DIR` on a
schedule (`VACUUM INTO`, which doesn't stop writes), marked as a backup so a
server started on a restored copy gives every account a new sync epoch and
devices upload what it lacks. The epoch belongs to the account, so one moved
to another server keeps it. `admin backup restore` swaps a copy in only while
no server holds a shared lock on `<database>.lock`, which serving processes
keep for as long as they run.

## Extension

**Processes.** The background script (a service worker in Chrome) owns all
logic and state. The popup and options pages are thin views that talk to it
through typed messages (`lib/messages.ts`) and never hold keys.

| Module | Role |
|---|---|
| `background/controller.ts` | Wires everything: message handlers, context menus, notifications, power/screen-lock pausing, command dispatch |
| `background/account.ts` | Sign-up, login, recovery, lock/unlock, passphrase change, deletion. Keeps the unlocked account key in `storage.session` only (memory, never disk) |
| `background/sync.ts` | Runs a sync cycle per enabled collection; manages alarms, debouncing, and pausing while the OS screen is locked (Chromium) |
| `background/push.ts` | WebSocket client with ping, tunnelled API requests, and backoff; pauses while the OS screen is locked, with a five-minute alarm as fallback |
| `background/file-sharing.ts`, `background/downloads.ts` | File-sharing orchestration (outbox/inbox pruning, resumable uploads, cancellation, receipts) and saving into Downloads (on Chrome through `entrypoints/offscreen`) |
| `background/pairing.ts` | Both sides of device pairing (`OfferFlow`, `JoinFlow`, and session handlers) |
| `sync/engine.ts` | The generic pull → merge → push loop |
| `sync/commands.ts` | Commands to other devices: encrypt, send, receive, de-duplicate |
| `sync/files.ts`, `sync/chunk-transfer.ts` | Encrypted chunked file upload and `FileReceiver` download/decryption |
| `collections/` | `tabs` (+ `tabs-delta`), `history`, `bookmarks` (+ `bookmark-tree`): what each syncs and how it merges |
| `api/client.ts`, `api/tunnel.ts` | Typed REST client generated from the server's OpenAPI document, tunnelled over the push WebSocket when usable |
| `crypto/` | Loads the WebAssembly module |
| `lib/db.ts`, `lib/storage.ts`, `lib/file-store.ts` | IndexedDB for mirrors, change logs, and file outbox/inbox, sealed on disk (see [crypto.md](crypto.md#what-stays-on-the-device)); extension storage for account state |

**Sync cycle** (per collection, under a lock):

1. Pull records changed since the saved cursor and decrypt them. Undecryptable
   or invalid records are skipped, never fatal.
2. Hand them to the collection to apply locally. While applying, an echo guard
   suppresses the browser events this causes, so changes do not loop back.
3. Collect local changes since the last sync.
4. Encrypt and upload with `X-If-Unmodified-Since` set to the pull's
   `last_modified`. On `412`, go back to step 1.
5. On success, advance the cursor to the returned timestamp. The precondition
   proved nothing else was written in between, so the device need not download
   its own upload.

If the server has purged tombstones newer than the cursor, step 1 starts over
from the beginning, and the collection is then given every live record ID so
it can drop what is gone (only bookmarks need this: history and tabs expire).

**Collections** all implement one interface (apply incoming, collect outgoing):

- **tabs**: each device publishes one record with its windows and tabs, then a
  small one per change, and a new full one once those add up (at most 64).
  Syncing only uploads; the Open tabs view fetches the other devices' records
  when it opens. Remote tabs are never opened automatically.
- **history**: one record per URL, keyed by an HMAC of the URL, holding the
  most recent visits. Deleting a page propagates; "clear all" stays local.
- **bookmarks**: one record per item with a stable GUID; folders hold ordered
  child lists. A three-way merge between the local tree, the last-synced
  mirror and the remote tree handles conflicts, and Firefox and Chrome root
  folders are mapped onto each other. A first sync (a new device, or bookmark
  sync switched back on) has no mirror: it adopts identical local items in the
  same folder, then local bookmarks with the same URL anywhere, before
  uploading what is left as new.

**Send tab.** The sender encrypts an `openTab` command under the `commands`
key with the *target* device ID as the record ID, so the server cannot
redirect it. The target is woken by push (or the alarm), fetches its commands,
validates them (`http(s)` only, recent, not seen before), opens the tab, shows
a notification and acknowledges.

**Send files.** A page puts the chosen files in an IndexedDB outbox
(`lib/file-store.ts`) and asks the background to send them, so an upload
carries on when the popup closes. The background seals each file in 1 MiB
chunks under a new key, uploads them as a blob for the target device, then
sends a `file` command carrying the key. The target keeps the command, still
sealed, until the file is saved: it downloads and opens each chunk into
IndexedDB, saves the file assembled from them with `downloads.download` (so it
is never in memory whole), then deletes the blob. A device lists only devices
whose sealed details say they accept files.

## Adding a device

Two routes, both ending with the new device holding the account key:

- **Passphrase**: the new device fetches the salt, derives keys, logs in and
  unwraps the account key the server stored.
- **Pairing**: a signed-in device opens a channel on the server and shows a
  code (and a QR code of a link to it). The new device scans or types it; both
  derive a shared key from an X25519 exchange mixed with a secret in the code,
  which the server never sees. The new device shows a six-digit check code that
  the user types on the signed-in device, which then seals the account key
  through the relay. See [crypto.md](crypto.md#device-pairing).

A printable **recovery key** is a third route back in if the passphrase is
forgotten.

## API surface

REST under `/v1`, described by an OpenAPI document generated from the server
code. The TypeScript client types are generated from it, and CI fails if they
are stale. Control endpoints use JSON; record and command bodies use CBOR so
ciphertext travels as raw bytes. `GET /v1/ws` upgrades to the push channel.
Endpoint details are in [protocol.md](protocol.md).

## Testing

| Layer | What runs |
|---|---|
| Crypto | Round-trip, tamper and pinned known-answer tests; WebAssembly output compared with native |
| Server | One scenario suite against real SQLite databases: auth, concurrency, quotas, push, pairing, rate limits, purge, backups and restores |
| Extension | Unit and integration tests against the real server with real encryption; bookmark merge tables; fake browser APIs |
| End to end | Playwright drives real Chromium with the built extension against the server, with the CLI as a second device |

Firefox and the Docker deployment have not been exercised; see the known
limitations in the [README](../README.md#known-limitations).

## Cells

One server holds a few tens of thousands of active users (see
[performance.md](performance.md)). Past that, several servers, each a
**cell** with its own database, can sit behind a router on one address. Every
request says which cell it belongs to, so the router looks nothing up: a device
token is `<cell>.<secret>`, a pairing channel ID starts with its cell, and the
push channel connects with `?cell=`. Only sign-in requests, which carry a
login, need the router to know where the account is.

An account moves between cells without its devices noticing. It is frozen,
copied with `export_account`/`import_account` (`MoveStore`), and marked moved;
the old cell then answers its tokens with the new cell (`421`, or push close
code 4421), and devices put it in front of the same secret. Only the secret is
hashed, and the sync epoch belongs to the account, so nothing is signed in to or
uploaded again. Export and import are storage operations, so the same steps
move an account to a different kind of backend. The single-server default is
cell `c1`.

## A remote store

With `UBS_STORE=remote`, a server keeps nothing itself, so any number of them
can run in front of one storage service: a cell that grows by adding servers
instead of moving accounts out. Each storage method is one CBOR request
(`POST /store/v1/{name}`) and one transaction in the service. Its reply carries
the write's push events, which the server delivers to its own connections; the
service also sends them on its event stream (`GET /store/v1/events`), tagged
with the server that wrote them, so every other server delivers them too. The
service also keeps the throttles on guessing, so a guess counts the same
whichever server it reaches; `store-serve` keeps them in memory.

`ubs-server store-serve` serves a SQLite database this way. It is the
reference the conformance checks (`ubs-store-conformance`) run against, and it
lets the stateless servers be tested. A service built for scale, on a database
that replicates, implements the same protocol, passes the same checks, and
receives accounts from SQLite cells by the usual move.

## Deployment

One server binary and its database file, in one container, typically behind a reverse proxy that
terminates TLS. The extension requires HTTPS except for `localhost` and local-network addresses, which get a warning.
Registration can be open, invite-only or closed, which is what allows the same
code to serve a private instance or a hosted one. Configuration, operations
and scaling notes are in [self-hosting.md](self-hosting.md).
