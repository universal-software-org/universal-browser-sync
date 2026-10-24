# Self-hosting

The server is a single binary plus Postgres. It stores only encrypted records,
so a compromised server leaks how much you sync and when, but not what.

## Docker Compose

```sh
cp .env.example .env      # then set the secrets in it
docker compose up -d --build
```

Run it from the repo root, or from an unzipped copy of the server source: the
compose file builds from the folder it sits in. Postgres keeps its data in
`./pgdata` there, and a nightly backup job writes dumps to `./backups` (see
[Backups](#backups)).

This runs Postgres and the server, with the API on `127.0.0.1:8080` and
metrics on `127.0.0.1:9100`. The extension requires HTTPS for any server except
`localhost` and local-network addresses (see below), so put a reverse proxy
or a Cloudflare Tunnel in front of port 8080.

Check it is up: `curl http://127.0.0.1:8080/healthz` prints `ok`. The image
runs the same check itself every 30 seconds (`ubs-server healthcheck`), so
`docker ps` and Unraid's Docker tab show the server as healthy or unhealthy;
it is unhealthy when the server stops answering or cannot reach Postgres.

### Plain http on a local network

The extension accepts `http://` for `localhost`, private IP ranges
(`10/8`, `172.16/12`, `192.168/16`), link-local addresses, bare names such as
`tower`, and `.local` names. Anything else must use
`https://`. Your records stay end-to-end encrypted, but over http the device
token and login are visible to the network and replies can be altered, so the
extension shows a warning whenever the server is not `localhost` or https. Use
http only on a network you trust, and a tunnel or TLS proxy everywhere else.

### Unraid (Compose Manager)

Unzip the server source into `/mnt/user/appdata/universal-browser-sync-server`,
copy `.env.example` to `.env` there, and set the secrets. For a Cloudflare
Tunnel on the same network also set `UBS_LISTEN=0.0.0.0` and `UBS_PORT=8787`,
then point the tunnel at `http://<unraid-ip>:8787`. Add the stack in Compose
Manager with that folder's `docker-compose.yml` and use Compose Up; the first
build takes several minutes. The compose file sets `pull_policy: build`
because the `ubs-server:local` image exists in no registry, and Compose
Manager otherwise tries to pull it first. Dumps land in that folder's
`backups`; include it in whatever copies appdata off the server.

## Configuration

| Variable | Default | Meaning |
|---|---|---|
| `UBS_DATABASE_URL` | (required) | Postgres URL. Migrations run on start. |
| `UBS_SERVER_SECRET` | (required) | At least 32 random characters. Keep it stable: it keys the fake salts that stop login enumeration. |
| `UBS_BIND` | `0.0.0.0:8080` | API listen address. |
| `UBS_REGISTRATION` | `open` (`invite` with compose) | `open`, `invite` (needs a code) or `closed` (existing accounts only). With `open`, a taken login is reported at sign-up, so account existence can't be hidden. The extension asks for an invite code only when the server is invite-only. |
| `UBS_INVITE_CODES` | none | Reusable invite codes, comma-separated, accepted besides single-use ones when `UBS_REGISTRATION=invite`. At least 12 characters each; see [Invite codes](#invite-codes). |
| `UBS_INVITE_FAILURES_PER_MIN` | `60` | Wrong invite codes per minute across the whole server (per replica), from any address. Past it, sign-ups wait for the rest of the minute. |
| `UBS_QUOTA_MIB` | `100` | Default storage per account. |
| `UBS_TRUST_PROXY` | off | Take client IPs from `X-Forwarded-For`. Turn on only behind a proxy that sets it (compose does), and never with the app port reachable directly: clients could then pick their own rate-limit key. |
| `UBS_AUTH_RATE_PER_MIN` | `30` | Per-IP limit on sign-up, login, recovery and joining a pairing. |
| `UBS_RATE_PER_MIN` | `1200` | Per-IP limit on everything else. IPv6 clients are limited per /64. |
| `UBS_LOGIN_FAILURES_PER_MIN` | `10` | Failed passphrase or recovery checks per login per minute; further attempts are refused until the minute is up, from any address. |
| `UBS_METRICS_BIND` | off | Address for Prometheus `/metrics`. Keep it private. |
| `UBS_DB_MAX_CONNECTIONS` | `20` | Postgres pool size per replica. The pool is the first throughput limit, so raise it on a busy server, keeping the total over all replicas (plus one push listener each) under Postgres's `max_connections`; see [performance.md](performance.md). |
| `UBS_LOG_JSON` | off | JSON log lines. Logs never contain payloads. |

## Administration

All `ubs-server admin` commands read `UBS_DATABASE_URL`, and `create-invite`
also needs `UBS_SERVER_SECRET`. With compose, prefix them with
`docker compose exec server`, which has both.

```sh
ubs-server admin generate-invite-code                # prints a code for UBS_INVITE_CODES (no database needed)
ubs-server admin create-invite --count 5 --days 30   # prints single-use codes
ubs-server admin list-accounts
ubs-server admin set-quota alice@example.com 500     # MiB, or `default`
ubs-server admin delete-account alice@example.com
ubs-server admin purge                               # run the hourly cleanup now
ubs-server admin restored                            # after some restores; see Backups
```

Users can also delete their own account from the extension's settings.

### Invite codes

Codes use the recovery key's alphabet and are accepted in any case, with or
without the dashes. There are two kinds:

- **Single-use** (`admin create-invite`), like `K7QM-V2TA`: each signs up one
  account, then stays used; unused ones expire after `--days`. Use these to
  invite individuals; the database records which account used each one.
- **Permanent** (`UBS_INVITE_CODES`), like `K7QM-V2TA-HX4P`: reusable and
  never expiring, for a household or team to share. Anyone who has the code
  can create accounts until you remove it, and the server can't say who used
  it, though it logs each sign-up made with one. To change a code, add the new
  one, restart, share it, then remove the old one; existing accounts are
  unaffected. The server refuses to start with a code under 12 characters, so
  use `admin generate-invite-code`.

Short codes are safe for two reasons:
- **Guessing is capped across the whole server.** Wrong codes are capped
  (`UBS_INVITE_FAILURES_PER_MIN`), not just per address, so spreading guesses
  over many machines doesn't help. At the default cap, 30 days of guessing
  finds a given 8-character code with odds of about 1 in 400,000.
- **A stolen database doesn't help.** Only keyed hashes are kept: HMAC with
  `UBS_SERVER_SECRET`, which the database never holds, so a copy of it can't
  be used to try codes offline. The flip side: changing `UBS_SERVER_SECRET`
  makes outstanding single-use codes stop working. Permanent codes are read
  from the environment, so they keep working.

## Backups

Back up two things: the database, and `.env`. Keep `.env` somewhere safe
apart from the dumps, such as a password manager. Without the same
`UBS_SERVER_SECRET`, outstanding single-use invite codes stop working and the
fake salts for unknown logins change.

A dump can't be read without the users' passphrases or recovery keys, and
neither can a lost one. It still shows logins, device names, how much each
account stores and when it synced, so encrypt copies you keep elsewhere.

### The compose backup job

The `backup` service dumps the database with `pg_dump` when it starts and
then every `UBS_BACKUP_EVERY_HOURS` (default 24), into `./backups`. It keeps
the newest `UBS_BACKUP_KEEP` (default 14) and logs a line for each attempt. To
take a backup now, run `docker compose restart backup`. The dumps sit on the
same disk as the database, so copy `./backups` to another machine too (restic,
rclone, a NAS share, Unraid's appdata backup).

If other tooling already backs up the server, delete the service. Copying
`./pgdata` works only while Postgres is stopped. Hosted deployments are better
served by their Postgres provider's backups or WAL archiving.

### Restoring

```sh
docker compose stop server backup
docker compose exec -T postgres pg_restore -U ubs -d ubs --clean --if-exists --single-transaction < backups/ubs-<time>.dump
docker compose start server backup
```

Migrations run when the server starts, so a dump from an older version comes
up to date.

A restore puts back the state at the time of the dump, and devices that synced
after it hold changes the server lost. To find them, devices watch the
database's *sync epoch*, which changes on every restore. The compose job's
dumps leave the epoch out, and the server starts a new one when it finds none.
For anything else (a `./pgdata` copy, a snapshot, your own `pg_dump`), start
a new epoch yourself before starting the server again:

```sh
docker compose run --rm --no-deps server admin restored
```

Each device that had synced past the restored state then uploads all of its
bookmarks, recent history and open tabs again. What the restore rolls back
anyway:

- Accounts created since the dump are gone and must sign up again; devices
  paired since must pair again.
- Passphrase changes since the dump are undone: sign in with the old one.
- Bookmarks and history deleted since the dump can come back.

## Exposure and abuse

The server limits what each client can cost it:
- per-address request rates, with IPv6 limited per /64;
- caps on concurrent passphrase hashing, on wrong passphrases per login and
  on wrong invite codes server-wide;
- size limits and storage quotas;
- at most 32 unauthenticated push connections per address, each with 10 s to
  send its token;
- a request body that goes silent for 30 s is cut off, and a connection gets
  5 minutes to send each request's headers.

It can't absorb floods. Traffic that fills the network link, or requests
spread over enough addresses to stay under every per-address limit (one
server handles about 5,000 a second), need a proxy or CDN in front with
DDoS protection, such as Cloudflare. A Cloudflare Tunnel also means the
server needs no open port; it carries the push WebSocket, and the
extension's 20-second pings keep it inside Cloudflare's idle timeout.

Whatever is in front, only it may reach the server's port. With
`UBS_TRUST_PROXY` on, as in compose, a client that reaches the port directly
can set its own `X-Forwarded-For` and pick its own rate-limit address.

## Running a hosted service

How many users one server holds, what runs out first and what to tune is in
[performance.md](performance.md); in short, 30,000 active two-browser users
fit comfortably, and the first limit is database write throughput (about
8,000 commits per second on the test machine).

- **Several replicas** can share one Postgres. Push notifications go through
  Postgres `LISTEN/NOTIFY`, so a client connected to any replica hears about
  writes made through any other. No sticky sessions are needed.
- **Quotas** count each record's payload plus 128 bytes, so empty tombstones
  are not free and an account cannot fill the database with them.
- **Rate limits and quotas** are per replica and per account respectively.
  Behind a load balancer, set `UBS_TRUST_PROXY` and make sure the balancer
  overwrites (not appends to an untrusted) `X-Forwarded-For`.
- **Cleanup** runs hourly on every replica. It removes expired history and
  tab records, expired commands and pairings, unused invites, and bookmark
  tombstones older than 90 days.
- **Backups**: use your Postgres provider's backups or WAL archiving, and
  after any restore run `ubs-server admin restored` before the replicas start
  (see [Backups](#backups)).
- **Metrics** (`UBS_METRICS_BIND`): response counts by status class,
  rate-limited requests, uploads, commands, sign-ups, open push connections,
  and totals of accounts, devices and stored bytes. No per-user labels.
- Users who forget both passphrase and recovery key cannot be helped. That
  is the point of end-to-end encryption; say so in your sign-up page.
