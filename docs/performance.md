# Performance

How one server behaves as users are added, measured with the end-to-end load
test (`scripts/loadtest.sh`, code in `crates/ubs-server/examples/loadtest/`).

## Method

Every simulated user has two browsers. Each browser does what the extension
does:

- keeps a push WebSocket open;
- runs a full sync every 5 minutes: three collections, then the account keys,
  the device list and pending commands;
- syncs its open tabs 5 s after a tab change (about every 2 minutes);
- syncs history 15 s after visits (about one a minute);
- changes a bookmark about once an hour, and sends a tab to its other
  browser about every 2 hours;
- sends its other browser a file about every 4 hours, 16 KiB to 25 MiB
  spread evenly on a log scale (`--send-file-secs`, `--max-file-mib`): it
  uploads the chunks one after another, then sends the command, beside its
  other syncing;
- syncs 1 s after the push channel says something changed;
- answers what it is sent like the extension: a tab with a receipt; a file by
  downloading its chunks, deleting it and sending a receipt.

Every upload carries `X-If-Unmodified-Since`; a `412` leads to a pull and a
retry. Users start with 100 history records and 50 bookmarks, written
straight into the database.

`--client` picks which version of the extension's request pattern to follow:
`tunnel`, the current one and the default, or the earlier `v1-opt`, `lean`,
`targeted` and `full` (see [Client request pattern](#client-request-pattern)
for the earlier ones). The list above is how `full` behaves; the later ones
change when and how requests go out. `tunnel` does what `v1-opt` does, and:

- sends its API requests over the push channel while that is up, and over HTTP
  while it is down (file chunks always);
- takes the state from the channel's `ready`, and hears only about history and
  bookmarks;
- uses the records that come with a small write, and pulls only if they don't
  start where it has read up to;
- uploads a tab change as a record of about 300 bytes, and after 64 of them one
  of about 550 that merges them;
- when a timer fires, also syncs what is due within 15 s;
- after a lost connection, waits before reconnecting as `push.ts` does.

Every client's tab snapshot is `--tabs-bytes` long (24 KiB, about 100 tabs).
`--old-firefox 0.3` makes 30% of the browsers Firefox from before its
background was kept awake: the `v1-opt` client, which stops 30 s after the last
event, without a push channel, until its next event or the five-minute alarm,
and syncs twice when it starts. Title-only tab changes aren't simulated, and
neither is TLS.

The ramp, speed, storm and login results below came from an earlier, simpler
model, about 0.12 requests per second per user, which matched none of these.
They still show what the server can do, but use the client section for how many
users that means.

A stage passes if API p99 latency stays under 500 ms, fewer than 0.5% of
requests fail (`412` conflicts excepted), push delivery p99 stays under 2 s
(measured from the start of one browser's upload to the other browser
receiving `Changed` or the records), and every push channel is connected,
except those of stopped old Firefox browsers.

`--speed N` runs every timer N times faster. One simulated browser then makes
the requests of N real ones, which separates request throughput from the
number of open connections.

**Machine:** 16 CPUs, 15 GB RAM, WSL2. The server, its database and the load
generator all ran on it.

## Results

### On SQLite (current)

Measured on 26 October 2026 with the current client (`lean`) and files on,
on the machine above:

| users | browsers | req/s | upload p99 | pull p99 | push p99 | file delivered p99 | server CPU | server memory |
|---|---|---|---|---|---|---|---|---|
| 1,000 | 2,000 | 95 | 5 ms | 4 ms | 5 ms | 92 ms | 0.08 cores | 50 MiB |
| 5,000 | 10,000 | 472 | 14 ms | 2 ms | 14 ms | 137 ms | 0.28 cores | 161 MiB |
| 10,000 | 20,000 | 966 | 16 ms | 2 ms | 16 ms | 126 ms | 0.57 cores | 428 MiB |
| 12,500 | 25,000 | 1,202 | 17 ms | 2 ms | 17 ms | 146 ms | 0.77 cores | 314 MiB |
| 15,000 | 30,000 | 1,465 | 19 ms | 2 ms | 19 ms | 132 ms | 1.0 cores | 710 MiB |
| 17,500 | 35,000 | 1,890 | 2.1 s | 5 ms | 2.1 s | 47 s | 1.4 cores | 935 MiB |

"File delivered" is from the sender starting its upload to the target having
downloaded the whole file. **The ceiling is between 15,000 and 17,500 active
users.** At 17,500, uploads and every other write queued for seconds; reads
stayed fast.

Server memory doesn't grow evenly with users, and the same stage measured
twice differed by up to a third (10,000 users used 228–428 MiB). It rises
steeply once writes start to queue, so read it as a range, not a rate.

The limit isn't how many writes the database takes. With every timer ten
times faster (`--speed 10`), so that 3,000 simulated users make the requests
of 30,000 over 6,000 connections, uploads ran at about 1,320 per second with a
p99 of 45 ms, against about 800 per second where the normal-speed test
failed. What gives out first with real users grows with the number of open
connections as well; what it is hasn't been pinned down.

Close to the ceiling, the same stage can pass in one run and fail in the
next: a few percent more load turns a p99 of 20 ms into seconds. Each row
above is one run; to compare builds, use `scripts/bench-compare.sh` (see
[Running it](#running-it)) rather than this table.

Earlier versions of this page put the ceiling at 30,000–35,000 users. Those
runs had no files and no receipts; the same client without them passes
20,000 users (upload p99 15–21 ms over five runs) and wasn't measured
further.

### Files

File chunks are files beside the database (see
[architecture.md](architecture.md#server)), and only a note that each one
arrived goes through the writer. Files sent at 10,000 users, ten times and
fifty times as often as the default, each sent and fetched 4 chunks at a time
as the extension does:

| a file per browser every | chunks uploaded | file delivered p99 | upload p99 | push p99 |
|---|---|---|---|---|
| (no files) | – | – | 16 ms | 16 ms |
| 4 hours (default) | 6 per second | 71 ms | 16 ms | 16 ms |
| 24 minutes | 56 per second | 81 ms | 17 ms | 17 ms |
| 5 minutes | 272 per second | 204 ms | 33 ms | 32 ms |

Sending 4 chunks at once rather than one cost the last row 12 ms of upload
p99 (21 ms one at a time, in runs back to back) and 80 MiB of server memory,
for files delivered in 204 ms rather than 283; at the default rate it costs
nothing measurable.

When chunks were stored in the database, the last row took uploads to 10 s
and push delivery to 14 s, and the server's memory to 2.6 GiB: every
megabyte went through the one writer, ahead of everyone's syncing. These runs
also paced each account's chunks (`UBS_FILE_MIB_PER_SEC=4`, after 32 at
once), so one account can't take the disk from the rest; a shared server
should set it, as the default doesn't pace.

One file's speed depends on the link more than the server. Clients send and
fetch 4 chunks at once: one at a time, each 1 MiB chunk waits a round trip,
which leaves much of a distant link idle. A 64 MiB file between two CLI
devices, through a proxy adding the delay and capping the bandwidth (both
directions alike):

| round trip, link | one chunk at a time | 4 at once | link's most |
|---|---|---|---|
| 80 ms, 20 Mbit/s | 1.9 MiB/s | 2.4 MiB/s | 2.4 MiB/s |
| 80 ms, 100 Mbit/s | 5.6 MiB/s | 11.2 MiB/s | 11.9 MiB/s |
| 20 ms, 100 Mbit/s | 8.8 MiB/s | 11.7 MiB/s | 11.9 MiB/s |
| 4 ms, 1 Gbit/s | 53 MiB/s | 110 MiB/s | 119 MiB/s |

The extension sends and fetches the same way.

The sections below were measured on Postgres, with a pool of 20 database
connections. Request patterns, memory per push channel and login costs carry
over; the database limits don't.

### Users at normal activity (`ramp`)

Measured before the WebSocket buffer fix described below; latency and
throughput are unchanged by it, memory is not.

| users | browsers | req/s | upload p99 | pull p99 | push p99 | server CPU | server memory |
|---|---|---|---|---|---|---|---|
| 1,000 | 2,000 | 123 | 17 ms | 9 ms | 17 ms | 0.06 cores | 275 MiB |
| 5,000 | 10,000 | 593 | 6 ms | 4 ms | 6 ms | 0.23 cores | 1.3 GB |
| 10,000 | 20,000 | 1,192 | 7 ms | 4 ms | 7 ms | 0.51 cores | 2.6 GB |
| 20,000 | 40,000 | 2,422 | 15 ms | 11 ms | 16 ms | 1.2 cores | 5.2 GB |
| 40,000 | 80,000 | – | – | – | – | 2.0 cores | 10.7 GB |

20,000 users passed with no errors. At 40,000 users the load generator ran
out of client ports (`os error 99`), so that stage measured the test machine,
not the server. Its server memory figure is still valid: 80,000 open push
channels used 10.7 GB.

### Request throughput (`--speed 10 ramp`)

Before and after cutting database round trips (see point 2 below), with the
default pool of 20 connections and with 60:

| simulated browsers | equivalent users | before, pool 20 | after, pool 20 | after, pool 60 |
|---|---|---|---|---|
| 5,000 | 25,000 | 3,007 req/s, p99 11 ms | 3,034 req/s, p99 6 ms | – |
| 10,000 | 50,000 | 3,821 req/s, p99 2.5 s | 5,014 req/s, p99 1.6 s | 6,028 req/s, p99 25 ms |
| 15,000 | 75,000 | – | – | 6,637 req/s, p99 2.1 s |

A "p99" in seconds means requests were queueing for a database connection:
the offered load was past what the pool could serve.

### Everyone reconnects at once (`storm`)

All 20,000 browsers (10,000 users) dropped their push channels together and
then reconnected and ran a full sync, as after a server restart.

- 99% were back in sync after 21.7 s, with no errors.
- Reconnecting itself took a p99 of 4.3 s. Most of the 21.7 s was the
  resulting burst of 80,000 reads queueing for the 20 database connections.

### Passphrase logins (`logins`)

| concurrent logins | logins/s | p99 | refused (503) |
|---|---|---|---|
| 4 | 201 | 27 ms | 0 |
| 16 | 390 | 58 ms | 0 |
| 32 | 415 | 124 ms | 0 |
| 64 | 403 | 203 ms | 64% |

Server-side Argon2 caps logins at about 415 per second, with all CPUs busy.
Beyond 32 at once (2 per CPU), logins wait up to 2 s for a slot, first come
first served, and only then get `503` with `Retry-After`; clients retry. The
table was measured when the server refused at once, so it then kept a p99
under about 300 ms by turning 64% away; with the wait, a storm sees fewer
refusals and a p99 of up to about 2 s. Normal syncing never hashes, so only
sign-in storms are affected.

### Client request pattern

The extension used to run a full sync on every trigger. A tab change, a
history visit or a push `Changed` meant pulling all three collections, then
fetching the account keys, the device list and commands: 13 requests for one
tab change across two browsers, even when there was nothing new. It changed
in two steps.

**`targeted`** (early October 2026):

- a local change syncs only its own collection and uploads first, pulling
  only if the upload gets a `412`; with nothing to upload, it makes no
  request at all;
- a push `Changed` pulls only the collections it names;
- the account keys, device list and commands are fetched on full syncs
  (periodic, reconnect, on request) and when the push channel says a command
  arrived, not after every change.

**`lean`** (current):

- a full sync first asks which collections changed (`GET /collections`, one
  request) and pulls only those;
- while the push channel is up, the periodic full sync runs every 15 minutes
  instead of 5. The channel now counts as up only while the server answers
  its pings, and it reconnects otherwise, so a dead connection can't stretch
  that interval;
- after a lost connection, the catch-up sync waits a random 0–10 s, so a
  server restart doesn't bring every browser back in the same second.

None of this changes what syncs, only when and how often requests go out.
Uploads keep their `X-If-Unmodified-Since` check, and the engine still pulls
before uploading whenever its last pull didn't reach the end.

Same users, same activity, normal speed:

| users | `full` | `targeted` | `lean` |
|---|---|---|---|
| 5,000 | 2,955 req/s, p99 5 ms | 710 req/s, p99 4 ms | – |
| 10,000 | 5,991 req/s, p99 16 ms | 1,363 req/s, p99 5 ms | 909 req/s, p99 5 ms |
| 15,000 | queueing, p99 2.9 s | – | – |
| 20,000 | – | 2,737 req/s, p99 9 ms | 1,855 req/s, p99 7 ms |
| 30,000 | – | 4,086 req/s, p99 45 ms | 2,851 req/s, p99 55 ms |
| 40,000 | – | queueing, 23% errors | 3,813 req/s, p99 0.68 s |

Per active user that is 0.59, 0.14 and 0.09 requests per second. The ceiling
moved from 10,000–15,000 users to 30,000–40,000 with `targeted`, and to just
under 40,000 with `lean`. It moved less than the request count because what
is left is mostly uploads. Each one is a write transaction that notifies, and
both versions hit the limit at about 8,000 database commits per second (see
point 2 below). Uploading first causes `412`s on about 1% of uploads; each
costs one extra request.

In the reconnect storm (20,000 browsers), `lean` was back in sync 99% after
18.9 s, against 25.6 s for `targeted`, even with its deliberate 0–10 s wait.
It made 6,502 pulls instead of 68,458, and request p99 during the storm was
2.0 s instead of 3.7 s.

**`v1-opt`** (December 2026):

- `tabs` is publish-only: `TabsCollection.applyIncoming()` was a no-op (the
  Open Tabs view fetches peers on demand), so peers now ignore
  `Changed(["tabs"])`, skip pulling `tabs`, and upload their own snapshot
  unconditionally while tracking backup-restore epochs via `/v1/state`;
- a full sync calls `GET /v1/state` (CBOR), combining `collections`,
  `accounts/me`, `devices`, and the sync `epoch` into one request (with a
  `404` fallback and update notice on older `/v1` servers);
- push connections opt into `keepalive: "server"`, replacing bidirectional
  20 s JSON `ping`/`pong` + 30 s server WebSocket pings with a single 1-byte
  server text frame every 25 s (keeping Chrome MV3 service workers alive past
  the 30 s idle limit);
- title-only tab updates debounce at 60 s instead of 5 s, and waking from
  idle only reconnects if the push socket actually went quiet.

Measured across 3 alternating rounds per client (200 users, 400 browsers,
`--speed 10`, 30 s hold = 16.7 simulated user-hours per run, 50 user-hours
per side, files off, equal 4 KiB tab snapshots, server keepalives scaled
identically at 10x, 0.00% errors on every run):

| metric (median of 3 runs, range) | `lean` | `v1-opt` | change |
|---|---|---|---|
| HTTP ops / user-hour | 358.7 (358.1–360.4) | 286.3 (283.9–287.2) | −20.2% (1.25x) |
| Sync KiB / user-hour (body + headers + WS) | 748.7 (725.4–775.6) | 458.4 (454.8–473.6) | −38.8% (1.63x) |
| Response body KiB / user-hour | 312.1 (299.4–322.4) | 65.4 (65.2–66.0) | −79.0% (4.8x) |
| WS keepalive frames / user-hour | 1,200 (1,200–1,200) | 288 (288–288) | −76.0% (4.17x) |
| WS keepalive frame KiB / user-hour | 15.23 | 0.84 | −94.5% |
| Full sync p50 / p99 | 2.96 ms / 8.51 ms | 2.38 ms / 4.33 ms | faster |
| Server CPU (cores) | 0.14 (0.14–0.17) | 0.12 (0.11–0.12) | −14.3% |

What remains at 15 s freshness is mostly history uploads (~96/user-hour), the
history pulls they trigger (~96/user-hour), and tabs uploads (~57/user-hour).
Compressing tabs together before encryption was ruled out (a CRIME attack against
the 256 B / 1 KiB padding buckets still leaks cross-tab secrets; `tunnel` compresses
each tab on its own, which doesn't), and a full
`/v2` binary-WebSocket + event-log prototype only cut equal-freshness sync
bytes by ~2.3x over `lean` — reaching 7–10x fewer operations requires holding
uploads for ~4 minutes, which trades away freshness if a device sleeps
abruptly.

**`tunnel`** (24 December 2026, current):

- API requests go over the push channel while it is up, so a browser keeps one
  connection and makes no HTTP requests; the channel's `ready` brings the state;
- a small change, or a command, comes with the news of it, so other devices
  don't fetch it;
- a tab change uploads a small record instead of every tab; after 64 of them they
  are merged into one, or a new snapshot is sent if most tabs changed;
- records are compressed, each tab on its own, before they are padded and
  encrypted;
- the state leaves out the keys and device list while the browser has them already;
- a page visit uploads its tabs and history in one request and one transaction;
- while the channel is up, a full sync still runs every 15 minutes;
- Firefox's background page is kept awake on desktop, so its channel stays up.

Three alternating rounds against `v1-opt` (5,000 users, 10,000 browsers, normal
speed, held 120 s, 100 tabs open, whose snapshot takes 24 KiB for `v1-opt` and
13 KiB compressed, 0 errors in every run), medians:

| metric | `v1-opt` | `tunnel` | change |
|---|---|---|---|
| requests / user-hour | 278.5 | 155.6 | −44% |
| of them over HTTP (per second, all users) | 387 | 6 (files) | −98% |
| sync KiB / user-hour | 1,616 | 108 | −93% (15x) |
| server CPU (cores) | 0.43 | 0.25 | −42% |
| server memory (MiB) | 230 | 258 | +12% |
| database (MiB) | 514 | 361 | −30% |
| upload p99 | 23.6 ms | 21.3 ms | same, within noise |
| push delivery p99 | 22.9 ms | 21.0 ms | same, within noise |

A backup ran on the machine during the second `v1-opt` round, which made its own
latency and memory far worse; the medians leave that out.

This was measured with messages packed by a dictionary, keepalives up to 3 minutes apart
and hourly full syncs. All three were dropped afterwards: the first for its 250 lines and
for decompressing before a login, the others because a dead connection or a failed sync
went unnoticed for longer than before. One stage without them (1,000 users, held 120 s)
took 144 KiB per user-hour, 11x less than `v1-opt`, in 159 requests.

In the simulation tabs and history change independently, so few uploads are
joined; a real page visit changes both.

### In real browsers

`npm run traffic` in `extension/` runs Chromium and Firefox behind a proxy that
counts every request, connection and byte, headers and keepalives included, but
not TLS and TCP/IP. Before (`efa00064`) and after:

| | before | after |
|---|---|---|
| Firefox idle | 55 requests and 11 new channels an hour, up 9% of the time | 0 HTTP requests in 21 min on the same channel, up 100%, 0.5 KiB |
| Chromium idle | 0 requests in 11 min | 0 HTTP requests in 21 min on the same channel, up 100%, 0.5 KiB |
| 10 page visits, 1 tab open: Firefox | 55 requests, 70 KiB | 10 messages, 7.5 KiB * |
| 10 page visits, 1 tab open: Chromium | 20 requests, 27 KiB | 10 messages, 7.3 KiB * |
| 10 page visits, 100 tabs open: Firefox | 45 requests, 202 KiB | 10 messages, 9.4 KiB |
| 10 page visits, 100 tabs open: Chromium | 20 requests, 172 KiB | 10 messages, 9.2 KiB |
| 5 history changes elsewhere: Chromium | 5 requests, 6.3 KiB | 0 requests, 2.7 KiB |
| 5 history changes elsewhere: Firefox | none arrived within 100 s | 0 requests, 2.7 KiB |
| tab sent to an idle Firefox opens after | 235 s | 0.09 s |
| Firefox for Android, each wake (about every 5 min) | 5 requests, 2 connections, 5.8 KiB | 1 request (the channel's), 1.1 KiB * |
| 10 page visits: Firefox for Android (no history there) | 10 requests, 20 KiB | 10 messages, 3.9 KiB * |

"Messages" are API requests on the open channel; none went over HTTP. The rows marked *
were measured while messages were still packed, and take somewhat more now.

What is left of a page visit is about 870 bytes up and 70 down. 594 of them are its
two records, compressed, encrypted and padded to 256 bytes so that their size doesn't
give the page away; the rest is record IDs and field names.

A tab change takes one record, 335 bytes with its ID, however many tabs are open. After
64 changes they are merged into one that tells what differs from the last snapshot, so
browsing in 3 of 100 tabs took 339 bytes a change with everything counted (packed), and changing
all 100 in turn 519, because then new snapshots are due.

Most of Firefox's idle bytes are pings it sends by itself when the network changes, 16 bytes
each with the answer.

An idle browser gets a 1-byte keepalive every 45 s, which stops proxies from dropping the
connection after a minute, and asks for the state every 15 minutes. A connection that died
silently is replaced within 85 s. Waiting up to 3 minutes for a keepalive saved 60 one-byte
frames an hour, but took up to 225 s to notice, and on a network that closes connections
after a minute it reconnected every minute.

An Android wake is mostly the WebSocket's own opening: 795 of the 1,105 bytes measured are
the HTTP headers of the upgrade, the rest our login and the state.

## What limits one server

1. **Memory per push channel: was about 130 KiB, now about 8.6 KiB.** The
   WebSocket library allocated a 128 KiB read buffer per connection up front,
   while push messages are a few dozen bytes. `push::ws` now asks for a 4 KiB
   read buffer and unbuffered writes. Measured again:

   | browsers connected | server memory before | after |
   |---|---|---|
   | 2,000 | 275 MiB | 30 MiB |
   | 10,000 | 1.3 GB | 97 MiB |
   | 20,000 | 2.6 GB | 181 MiB |

   Latency was unchanged. That is the push channels alone, measured on
   Postgres; on SQLite the whole server, with the database's caches and any
   requests waiting for the writer, uses the memory in the table above.
2. **Writes, one at a time: about 1,320 uploads per second.** SQLite takes
   one write at a time, so uploads, commands, device changes, the note that
   each file chunk arrived and the occasional `last_seen` refresh all queue
   for one writer connection, while reads run alongside on a pool of their own
   and stay fast. Each statement is a trip to that connection's thread, and
   everything else waits for it, so the trips, not CPU or disk, set the pace.
   Cutting an upload from 8–10 statements to four trips (begin, one read,
   every write in one batch, commit) raised the ceiling by about 30%. Past
   it, uploads wait for the writer and fail with `503` after 10 s. With real
   users, a server runs out before this (see above).

   On Postgres, the same point was about 8,000 commits per second, spread
   over a pool of connections.
3. **Logins, at about 415/s.** This is Argon2 by design, and the server sheds
   the excess cleanly.

An active user of the current extension makes about 0.1 requests per
second, and one server handles 15,000 of them. Idle browsers sync once an
hour while their push channel is up, a small fraction of that load.

### The hourly purge

Finding what to purge used to read every record on the server, and deleting it read every record of
each account concerned while all other writes waited. Both now read only what they delete: on a
database of 1 million records in 200 accounts, 2,000 of them due, finding them went from 2.4 s to
6 ms. `the_purge_reads_only_what_it_deletes` in `store/sqlite/ops.rs` checks the query plans.

## What syncing costs a browser

An IndexedDB transaction costs about as much as hundreds of writes in it, so the extension's stores
take many items per call. Two Chromium profiles with the extension and a local server, 2,000
bookmarks (400 of them in one folder) and 1,900 history pages, measured in December 2026 (median of
3 runs, one transaction per item before):

| | before | after |
|---|---|---|
| first upload of bookmarks | 3.5 s | 0.5 s |
| first download of bookmarks | 3.8 s | 3.0 s |
| following one bookmark dragged to the end of the folder | 0.25 s, 399 moves | 0.15 s, 1 move |
| first upload of history | 4.1 s | 0.6 s |
| first download of history | 6.6 s | 5.6 s |

First downloads are mostly the browser's own calls, one for each bookmark or page added, and a note
beside each so that a sync stopped partway carries on without copies. `tests/sync-cost.test.ts` in
the extension counts transactions and moves, so none of this comes back unnoticed.

## Scaling past one server

A server is one process that owns its database file, so it scales up:
faster CPUs and storage help the writer. Past that, accounts are split over
several servers, each a cell with its own database, and moved between them
(see [Cells](architecture.md#cells)).

## Running it

```sh
scripts/loadtest.sh ramp                          # 100 → 40,000 users, 60 s each
scripts/loadtest.sh --speed 10 ramp --stages 1000,2500,5000 --hold 30
scripts/loadtest.sh storm --users 10000
scripts/loadtest.sh logins
scripts/loadtest.sh ramp --stages 10000 --send-file-secs 288   # files 50x as often
UBS_DB_READERS=16 scripts/loadtest.sh ...            # try another reader pool size
scripts/loadtest.sh --client v1-opt ramp --stages 1000    # an earlier client, to compare
scripts/loadtest.sh --old-firefox 0.3 ramp --stages 1000  # 30% old Firefox
```

Each stage counts requests over HTTP and over the push channel separately, and
the KiB/s sent and received. File chunks count as requests, not bytes. Channel
bytes are the frames as sent; HTTP bytes are the bodies and an estimate of the
headers. Neither includes TCP or TLS.

`cargo test -p ubs-server --example loadtest` tests the parts of the model that
need no server.

To compare two builds rather than measure one, `scripts/bench-compare.sh BASE
[HEAD]` builds both and runs `examples/writebench` (uploads as fast as the
server answers them, on a prefilled database) on each in turn, three times,
and fails if the second is more than 15% slower. Runs on one machine agree
within about 3%. Label a pull request `perf` and the `Bench` workflow does
this against its base. What each request costs the database (statements,
pages written) is counted rather than timed, by `tests/cost.rs`, on every
push.

Reports go to `target/loadtest/report-*.{md,json}`. The test stops adding
users once the server passes 70% of the machine's memory
(`--max-server-rss-mib`).

To hold many connections from one machine, the dev server listens on extra
ports (`UBS_LOADTEST_PORTS`, default 20). Each port gives the generator its
own range of client ports, which on WSL is only about 4,000. Avoid
`--source-ips` inside sandboxes that intercept `bind()`: Claude Code's does,
and binding there took about 360 ms per socket, enough to stall the generator
at around 5,000 users.
