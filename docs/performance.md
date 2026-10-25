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
- syncs 1 s after the push channel says something changed.

Every upload carries `If-Unmodified-Since`; a `412` leads to a pull and a
retry. Users start with 100 history records and 50 bookmarks, written
straight into the database.

`--client` picks which version of the extension's request pattern to follow
(see [Client request pattern](#client-request-pattern)): `lean`, the current
one and the default, or the earlier `targeted` and `full`. The ramp, speed,
storm and login results below came from an earlier, simpler model, about
0.12 requests per second per user, which matched neither version. They still
show what the server can do, but use the client section for how many users
that means.

A stage passes if API p99 latency stays under 500 ms, fewer than 0.5% of
requests fail (`412` conflicts excepted), push delivery p99 stays under 2 s
(measured from the start of one browser's upload to the other browser
receiving `Changed`), and every push channel is connected.

`--speed N` runs every timer N times faster. One simulated browser then makes
the requests of N real ones, which separates request throughput from the
number of open connections.

**Machine:** 16 CPUs, 15 GB RAM, WSL2. The server, its database and the load
generator all ran on it.

## Results

### On SQLite (current)

The server moved from Postgres to SQLite in October 2026. Measured with the
current client (`lean`), on the machine above:

| users | browsers | req/s | upload p99 | pull p99 | push p99 | server CPU | server memory |
|---|---|---|---|---|---|---|---|
| 5,000 | 10,000 | 450 | 14 ms | 2 ms | 14 ms | 0.25 cores | 103 MiB |
| 20,000 | 40,000 | 1,887 | 238 ms | 2 ms | 238 ms | 1.2 cores | 435 MiB |
| 30,000 | 60,000 | 2,763 | 30 ms | 2 ms | 30 ms | 1.6 cores | 545 MiB |
| 35,000 | 70,000 | – | – | – | – | 1.9 cores | 1.7 GB |

The 5,000 and 20,000 rows are from before uploads were cut to four trips to
the database (see point 2 below); the 30,000 row is after. At 35,000 users
uploads queued for the writer until requests timed out, and the retries and
reconnects that followed failed a third of requests. **The ceiling is between
30,000 and 35,000 active users**, against just under 40,000 on Postgres.

With every timer ten times faster (`--speed 10`), uploads saturated at about
1,050 per second before that change and 1,350 per second after; pulls stayed
under 2.5 ms p99 throughout.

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

**`targeted`** (commit `aefe9d6`):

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
Uploads keep their `If-Unmodified-Since` check, and the engine still pulls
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

   Latency was unchanged. At this rate 100,000 open channels need under 1 GB,
   so memory no longer limits a server before the database does.
2. **Writes, one at a time: about 1,350 uploads per second.** SQLite takes
   one write at a time, so uploads, commands, device changes and the
   occasional `last_seen` refresh all queue for one writer connection, while
   reads run alongside on a pool of their own and stay fast. Each statement
   is a trip to that connection's thread, and everything else waits for it,
   so the trips, not CPU or disk, set the pace. Cutting an upload from 8–10
   statements to four trips (begin, one read, every write in one batch,
   commit) raised the ceiling by about 30%. Past it, uploads wait for the
   writer and fail with `503` after 10 s.

   On Postgres, the same point was about 8,000 commits per second, spread
   over a pool of connections.
3. **Logins, at about 415/s.** This is Argon2 by design, and the server sheds
   the excess cleanly.

An active user of the current extension makes about 0.09 requests per
second, and one server handles 30,000 of them. The binding limit is the
writer, mostly uploads. Idle browsers sync every 5 minutes, about a tenth of
that load. Since the buffer fix, database throughput, not memory, is the
binding limit.

## Scaling past one server

The server is one process that owns its database file, so it scales up, not
out: faster CPUs and storage help the writer. Past that, split accounts
across servers, which the storage layer (`store/`) is shaped for.

## Running it

```sh
scripts/loadtest.sh ramp                          # 100 → 40,000 users, 60 s each
scripts/loadtest.sh --speed 10 ramp --stages 1000,2500,5000 --hold 30
scripts/loadtest.sh storm --users 10000
scripts/loadtest.sh logins
UBS_DB_READERS=16 scripts/loadtest.sh ...            # try another reader pool size
```

Reports go to `target/loadtest/report-*.{md,json}`. The test stops adding
users once the server passes 70% of the machine's memory
(`--max-server-rss-mib`).

To hold many connections from one machine, the dev server listens on extra
ports (`UBS_LOADTEST_PORTS`, default 20). Each port gives the generator its
own range of client ports, which on WSL is only about 4,000. Avoid
`--source-ips` inside sandboxes that intercept `bind()`: Claude Code's does,
and binding there took about 360 ms per socket, enough to stall the generator
at around 5,000 users.
