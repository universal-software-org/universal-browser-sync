# Protocol

All endpoints live under `/v1`. The full machine-readable description is
`extension/src/api/openapi.json`, generated from the server code with
`ubs-server openapi`. Control endpoints use JSON (binary fields as base64).
Record and command bodies use CBOR (`application/cbor`), so ciphertext travels
as raw bytes. Errors are JSON `{ "error": code, "message": text }`.

Authenticated endpoints take `Authorization: Bearer <device token>`. A device
token is `<cell>.<secret>`: the cell the account lives on (`c1` to `c1023`;
a single server is `c1`, set with `UBS_CELL_ID`), a dot, and 32 random bytes
in base64url. The server stores the SHA-256 of the secret only, so the cell is
a routing hint for a router in front of several servers, and an account moved
to another cell keeps its tokens with the new cell in front.

## Versioning

- Every path starts with `/v1`. `GET /v1/info` (no authentication) returns
  `{ "api": 1, "server": "<release>", "min_client": "<version>" }`: the protocol
  generation, the server's release and the oldest client it accepts.
- Clients send `X-UBS-Client: extension/<version>` (or `cli/<version>`). A client
  older than `min_client` gets `426` with the error code `client_too_old`. A
  missing or unreadable header is always allowed, so curl and scripts keep
  working.
- The extension compares `api` with the generation it supports and says whether
  the extension or the server needs updating. It refuses a server that doesn't
  answer `/v1/info`.

Rules that keep mismatches harmless:

1. Changes within `/v1` are additive: new endpoints, new optional fields and
   new error codes.
2. A breaking change adds `/v2`. The server serves both until `min_client` is
   raised past the last client that needs `/v1`.
3. Database migrations are additive for one release, so a rollback of the
   server binary keeps working.
4. A new record schema or envelope version is written only once every supported
   client can read it. Clients skip records they cannot read rather than
   failing.

## Accounts and devices

| | |
|---|---|
| `POST /auth/prelogin` | Salt and KDF parameters for a login (fake but stable for unknown logins) |
| `POST /accounts` | Sign up; registers the calling device |
| `POST /auth/login` | Log in; registers the calling device |
| `POST /auth/recover/start`, `/finish` | Recovery-key sign-in, setting a new passphrase and signing out every other device |
| `GET /accounts/me` | Current salt, KDF parameters and wrapped key (to follow passphrase changes) |
| `POST /accounts/passphrase` | Change passphrase (needs the current one); `revoke_other_devices` signs the other devices out |
| `GET /accounts/usage` | Storage used, and the account's limits: `quota_bytes`, `denied_collections`, `retention_days` (see [Account limits](#account-limits)) |
| `DELETE /accounts` | Delete the account and everything in it (body: the current auth key, so a device token alone is not enough) |
| `GET /devices`, `PATCH`/`DELETE /devices/{id}` | List (`meta` is the sealed name and browser, absent until the device sets it), set a device's `meta` (renaming), revoke |

## Records

A collection is a set of encrypted records with server-assigned timestamps
(ms). Every write to an account gets a timestamp strictly greater than any
before it, even if the server clock goes backwards.

- `GET /collections`: each collection's `last_modified`.
- `GET /state` (CBOR): everything a full sync asks first, in one request:
  `collections`, `identity` (the `account`'s keys and KDF parameters, and the
  `devices`), the account's current `epoch`, the `commands` waiting for this
  device and the `usage`. `identity_tag` names the current `identity`; with
  `?known=<identity_tag>` an identity that is still the same is left out. The tag
  doesn't change with a device's `last_seen`, so that can be older than it was.
- `GET /collections/{name}?since=&after_id=&limit=`: records changed after a
  cursor, oldest first. The response has `records`, the collection's
  `last_modified`, `tombstones_purged_until` (the newest tombstone the server
  has purged) and `next` (a cursor, or null when done). Paging is by
  `(modified, id)`, so a record updated mid-paging moves to the end and is
  still seen; offset paging would skip one.
  With `order=desc` the pages run newest first: start with no `since` or
  `after_id`, then pass each `next` back the same way. This is for browsing (the
  options page's History tab), not syncing: a record updated mid-paging moves
  above the cursor and is not seen again in that pass.
- `POST /collections/{name}` with `X-If-Unmodified-Since: <ms>`: upsert a
  batch (records or tombstones). 412 unless `<ms>` is the collection's
  current `last_modified`: another device wrote since then, or the server
  was restored from a backup and lost writes. 413 `quota_exceeded` or 403
  `collection_denied` if the account's limits refuse it. 507 `server_full`
  if the server's disk is too full for new data; a batch of tombstones only
  still goes through.
- `POST /collections`: uploads to several collections at once, as CBOR
  `[{collection, since?, records}]` with `since` for `X-If-Unmodified-Since`, and
  answers `[{modified}]`. If any is refused nothing is written; upload them one by one
  to find out which. The extension uses it for a page visit, which changes both the
  tabs and the history.
- `DELETE /collections/{name}`.

### Account limits

Each account has four limits, its own or the server's defaults, which
`GET /accounts/usage` reports:

- `quota_bytes`: storage, counting each record's payload plus 128 bytes.
- `denied_collections`: collections the account may not grow. An upload that
  would add bytes to one gets `403 collection_denied`; one that keeps it the
  same size or smaller (tombstones, deleting the collection) still works, so
  what it holds can be read, deleted or left to expire.
- `retention_days`: the longest a record is kept. A longer `ttl_secs` is cut
  to it; records without a TTL never expire.
- `max_file_bytes`: the largest file a device may send (see
  [Send files](#send-files)); `0` means the account can't send files. Never
  more than 2 GiB.

Clients leave denied collections alone. They fetch the limits again after a
`collection_denied` and at least hourly, so a change reaches them either way.

### Client sync loop

1. Pull from the saved cursor; decrypt; hand records to the collection.
2. Collect local changes.
3. Upload with `X-If-Unmodified-Since` = the `last_modified` from the pull.
4. On 412, start again at 1. On success, move the cursor to the returned
   timestamp: the precondition proved nothing else was written in between,
   so the device need not download its own upload.

Use the page's `last_modified`, not the newest record seen, as the
precondition: expired records are hidden, so the two can differ.

A client that starts a pull again from `since=0`, for any reason, first drops
whatever it received and has not merged yet: the new pull lists everything the
server has. It also remembers how far it had read until that pull completes, so
that a restore in the meantime is still noticed. If the server's epoch changes
while a pull is unfinished, the client starts it over even when the restore lost
nothing it had read: an older record can have come back behind its position.

If a page's `last_modified` is earlier than what the client has already read,
the server was restored from a backup and lost writes the client relies on: it
forgets what it believed the server held, pulls again from `since=0` and
uploads everything it has. That full pass deletes nothing locally.

Tombstones are purged after 90 days. If a page's `tombstones_purged_until` is
later than everything the client has read, the client missed deletions: it
pulls again from `since=0` and treats every record it knows of but did not see
in that pass as deleted.

## Collections

| Name | Record ID | Payload (JSON, then encrypted) |
|---|---|---|
| `tabs` | device ID | `{deviceId, deviceName, browser, updated, base, windows: [[{url, title, favIconUrl?, pinned}]]}`: all its tabs, `base` being a new random ID each time; expires after 21 days, and is uploaded again weekly |
| `tabs` | device ID, `.`, n | `{base, updated, windows}`: the nth change (1 to 64). `base` names what it builds on: that snapshot, or the last merged change. In `windows`, `[first, count]` stands for tabs of the windows before this change, numbered through all windows in order |
| `history` | HMAC of URL | `{url, title, visits: [ms, newest first, ≤20], deletedAt?}`, where `deletedAt` removes the visits from before it that aren't listed, and no visits means the page was deleted; expires a sync window after it was uploaded: `retention_days` (90 by default), at most 90 days from Chrome, which can't backdate visits |
| `bookmarks` | GUID or root name | `{type: "folder", parentId, title, children}`, `{type: "bookmark", parentId, title, url}` or `{type: "separator", parentId}`; roots have `parentId: "places"` |

A device's tabs are its snapshot with changes 1, 2, … applied, up to the first
that is missing or names another `base`. After 64 changes the next is number 1
again: it replaces them all with what differs from the snapshot, and has a
`head`, a new random ID that the changes after it name as their `base`. If that
would take more than half the size of the snapshot, a new snapshot is sent instead.
Neither deletes the changes from before: they are overwritten in turn, or expire.

Receivers validate every payload and ignore what they cannot use. Only
`http(s)` URLs are ever opened from tabs, history or commands.

## Send tab

- `POST /devices/{id}/commands` (CBOR `{payload}`), `GET /commands` (CBOR),
  `DELETE /commands/{id}` to acknowledge.
- Payload: `{kind: "openTab", id, url, title, senderDeviceId, senderName, sent}`.
- Commands expire after 14 days; at most 200 may wait per device. Sending
  one gets `507 server_full` while the server's disk is too full.

## Send files

A file travels as a **blob**, bound to the device it is for, and a `file`
command telling that device where it is and how to open it.

| Endpoint | |
|---|---|
| `POST /devices/{id}/blobs` (JSON `{size}`) | `201 {id, chunks}`. `size` is the plaintext size. `404` for an unknown device, `413 file_too_large` over `max_file_bytes`, `413 quota_exceeded` if it doesn't fit the quota, `507 server_full` if the server's disk can't hold it. |
| `PUT /blobs/{id}/chunks/{n}` (`application/octet-stream`) | The sender only, until the last chunk is in. Each chunk's sealed length is fixed by the size: 1 MiB of plaintext (the last one less) plus 41 bytes. `204`, or `201` once every chunk is there. Putting a chunk again replaces it; after `201`, `409 blob_complete`. An account's chunks may be paced (`UBS_FILE_MIB_PER_SEC`, after a first 32 at once): a chunk waits for its turn, and only one that would wait over 10 s gets `429 rate_limited` with `Retry-After`. `507 server_full` if the disk filled up meanwhile. |
| `GET /blobs/{id}/chunks/{n}` | The target only, once complete. |
| `DELETE /blobs/{id}` | The sender or the target. The target deletes it once the file is saved. |

Another device's blob is `404`, as is an unknown one. A blob costs its sealed
size plus 128 bytes against the quota from when it is created until it is
deleted. An unfinished upload is deleted an hour after its latest chunk (or
its creation), and a day after its creation however it is going; a finished
blob after 7 days; and both with the sending or receiving device.

The command, sent and sealed like any other, is `{kind: "file", id, blobId,
name, size, mime, key, senderDeviceId, senderName, sent}`, where `key` is the
file key in standard base64. A device that doesn't accept files deletes the
blob unread. Whether a device accepts files is the `files` flag in its sealed
details (see [crypto.md](crypto.md#device-names)), so the server doesn't know.

## Receipts

A device that handles a tab or a file tells the device that sent it, with a
command sealed to that device like any other: `{kind: "receipt", id, ref,
status, senderDeviceId, senderName, sent}`, where `ref` is the `id` of the
command it answers and `status` is one of:

- `opened`: the tab was opened.
- `saved`: the file is saved.
- `received`: the file is kept for the user to save, as the extension couldn't
  save it (Firefox for Android, or a failed download), followed by `saved`
  when they do.
- `refused`: the device doesn't accept files; the blob was deleted unread.
- `failed`: the file couldn't be saved.

Nothing answers a receipt, and a command that can't be opened gets none, as
its sender can't be trusted. The sender applies a receipt only from the device
it sent the command to, and never moves an item back to an earlier status. To
the server a receipt is one more command between two of the account's devices.

## Push

`GET /v1/ws` upgrades to a WebSocket. The first client message must be
`{"type":"auth","token":"…"}` (browsers cannot set headers on WebSockets, and
a token in the URL would end up in logs), as JSON or as a packed CBOR frame like the
messages below, which is half the size. The server answers `{"type":"ready"}`
and then sends:

- `{"type":"changed","collections":[…]}`: another device wrote; an empty list
  means "sync everything".
- `{"type":"command"}`: fetch `/commands`.
- `{"type":"device_revoked"}`, then closes with code 4403.
- `{"type":"account_moved","cell":"c3"}`, then closes with code 4421 and the
  cell as the reason (see [Moved accounts](#moved-accounts)).

Clients either send `{"type":"ping"}` (answered with `pong`) every 20 s, or opt
into one-way server keepalives by sending `{"type":"auth","token":"…","keepalive":"server"}`,
in which case the server sends a 1-byte `" "` text frame every 45 s (enough for
proxies that drop a connection after a minute of silence) instead of WebSocket ping
frames; the extension keeps its background awake by itself. The frame comes only after
that long without an answer to a request. `"keepalive_ms":180000` in the first message, or
`{"type":"keepalive","ms":180000}` later, asks for a longer wait, up to 5 minutes. The
extension starts at 45 s and goes to 90 s and then 3 min after three such waits that
went well; if the connection is lost in a longer one, it goes back for a day. Close
codes: 4401 unauthorized, 4403 revoked, 4421 moved, 4429 too many connections.

### Requests over the push channel

A client that adds `"requests":true` to its first message sends its API requests
over the same connection, so it needs no other. `"client":"extension/<version>"`
stands in for the `X-UBS-Client` header. The messages are CBOR maps, in binary frames.
A frame is the map itself (first byte 0xa0 or above) or, if that is shorter, the map
packed (`ubs-proto/src/frame.rs`): the length of its names (3 bytes, big-endian), the names
as raw DEFLATE with a preset dictionary, then the payloads. A payload is what follows each
`gpayloadY` (the CBOR of `"payload"` and a byte string of 256 bytes or more) and two bytes
of length, and the names are the map without them. The messages:

- The server's `ready` becomes `{type: "ready", state}`, where `state` is what
  `GET /state` would answer, or null if it is too large to send here. It is read
  after the channel started listening, so anything later is announced.
  `"known":"<identity_tag>"` in the first message does what `known` does for
  `GET /state`.
- Request: `{id, method, path, since?, json?, body?}`. `id` is the client's
  choice, above 0; `path` starts with `/v1/` and includes the query; `since` is
  `X-If-Unmodified-Since`; `body` is CBOR, or JSON with `json: true`. At most
  128 KiB; up to 8 are handled at once and the answers come in any order.
- Answer: `{type: "reply", id, status, body}`, the same as over HTTP. The token
  is checked, and the request counted against the rate limits, each time. Status
  0 means the channel can't carry this one, so ask over HTTP: an answer over
  256 KiB, `/v1/blobs/`, or a path outside `/v1/`.

On this channel a small write (up to 16 KiB of payload, never tabs) comes with
its records instead of `changed`: `{type: "records", collection, since, page}`.
`since` is the collection's last-modified time before the write, and `page` what
`GET /collections/{name}?since=<since>` would answer. A device that has read
exactly up to `since`, in the same epoch, uses it as that answer. Several join
into one if each starts where the one before ended. Any other device has to pull.

A new command comes the same way, as `{type: "command", id, sender_device, created, payload}`.

`"watch":["history","bookmarks"]` in the first message limits `changed` and
`records` to those collections; `{"type":"watch","collections":[…]}` changes the
list later.

A request without an answer when the connection ends may or may not have been
carried out, as over HTTP. The extension asks a read again over HTTP; a write
fails, and the next sync sorts it out.

Clients connect to `/v1/ws?cell=<cell>`, with their token's cell. The server
ignores it; a router in front of several cells reads it, since the token only
comes in the first message.

## Moved accounts

An account can move to another cell (see
[architecture.md](architecture.md#cells)). While it is copied, writes to it get `503`
with the error code `account_moving` and `Retry-After: 5`; clients wait and
retry, and reads work as usual. Afterwards, the old cell answers its tokens
with `421 {"error":"account_moved","cell":"c3",…}`. The client puts that cell
in front of its token's secret, stores the new token and retries: the same
device, keys and sync state, with nothing to sign in to or upload again.

Files waiting on the server don't move with the account: a device that then
fetches one gets `404` and forgets it.

## Pairing

See [crypto.md](crypto.md#device-pairing) for the cryptography.

1. Existing device (signed in): `POST /pairing {meta, join_hash}` → `{channel_id, expires}`. `meta` is its name, browser and the account's login, sealed under the pairing code's secret; `join_hash` is the SHA-256 of the code's join token.
2. New device: makes a device token in the channel's cell (the first two characters of the channel ID number it, see [crypto.md](crypto.md#device-pairing)), then `POST /pairing/{id}/join {public_key_hash, token_hash, meta}` with `X-Pairing-Join: <join token>` → `{existing_meta}`. `public_key_hash` commits to its public key. `token_hash` is the SHA-256 of the token's secret. A wrong or missing join token is a 404; a second joiner is a 409.
3. Existing device: `GET /pairing/{id}` until it returns `new_public_key_hash`, then `POST /pairing/{id}/respond {public_key}`. New device: `GET /pairing/{id}/result` until it returns `existing_public_key`, then `POST /pairing/{id}/reveal {public_key}` (`X-Pairing-Token`), refused unless it hashes to the commitment. The existing device keeps polling `GET /pairing/{id}` until `new_public_key` appears (with `new_meta`). Only the device that opened the channel can read it.
4. Existing device: once the user has typed the new device's short code, `POST /pairing/{id}/complete {sealed, replaces?}`; the server registers the new device under the token hash it was given. `replaces` names another device of the account (a browser being set up again): the server revokes it in the same write, so it frees its place under the device cap. Without it the new device is just added beside the old ones. Or `DELETE /pairing/{id}` to withdraw the offer.
5. New device: `GET /pairing/{id}/result` with `X-Pairing-Token: <its device token>` until it receives
   `sealed`, `session` (account and device IDs, no token) and `keys`; the channel is then deleted.
   It authenticates with the token it made in step 2, then sets its own details with `PATCH /devices/{id}`.

Channels last two minutes. The QR code holds `<server>/pair#<code>` (an `http(s)` server, a non-empty code; one parser, `ubs_proto::pairing::parse_pairing_link`, serves the CLI and, through ubs-wasm, the extension); `GET /pair` on the server is a short help page for phones that open the link with their camera app.
