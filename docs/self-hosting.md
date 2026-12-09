# Self-hosting

The server is a single binary that keeps everything in one SQLite database
file. It stores only encrypted records, so a compromised server leaks how much
you sync and when, but not what.

## Docker Compose

```sh
cp .env.example .env      # then set UBS_SERVER_SECRET in it
mkdir data                # owned by you, so the server can write it
docker compose up -d --build
```

Run it from the repo root, or from an unzipped copy of the server source: the
compose file builds from the folder it sits in. The database and its nightly
backups live in `./data` there (see [Backups](#backups)).

The server runs as `UBS_UID:UBS_GID` (default `1000:1000`), which must own
`./data`. If Docker creates the folder itself it belongs to root, and the
server stops with `cannot write to /data`; fix it with
`sudo chown -R 1000:1000 data`, or set `UBS_UID` and `UBS_GID` in `.env` to
the folder's owner (`id -u`, `id -g`).

This runs the server with the API on `127.0.0.1:8787`, and with
`UBS_METRICS=true` in `.env`, metrics on `127.0.0.1:9100` (see
[Monitoring](#monitoring)). The extension requires HTTPS for any server except
`localhost` and local-network addresses (see below), so put a reverse proxy
or a Cloudflare Tunnel in front of port 8787.

Check it is up: `curl http://127.0.0.1:8787/healthz` prints `ok`. The image
runs the same check itself every 30 seconds (`ubs-server healthcheck`), so
`docker ps` and Unraid's Docker tab show the server as healthy or unhealthy;
it is unhealthy when the server stops answering or cannot read its database.

The published image `ghcr.io/universal-software-org/universal-browser-sync:latest` is built from
`master`; to use it instead of building, replace the compose file's `build`,
`image` and `pull_policy` lines with that `image:`.

### Plain http on a local network

The extension accepts `http://` for `localhost`, private IP ranges
(`10/8`, `172.16/12`, `192.168/16`), link-local addresses, bare names such as
`tower`, and `.local` names. Anything else must use
`https://`. Your records stay end-to-end encrypted, but over http the device
token and login are visible to the network and replies can be altered, so the
extension shows a warning whenever the server is not `localhost` or https. Use
http only on a network you trust, and a tunnel or TLS proxy everywhere else.

### Post-quantum TLS

What the server stores is sealed with 256-bit symmetric keys, which quantum
computers don't break. What crosses the network inside TLS is another matter:
device tokens, and at sign-in the auth key. Someone who records that traffic
today could read it once quantum computers can break the key exchange, so the
TLS in front of the server should use the hybrid post-quantum key exchange
`X25519MLKEM768`. Current Chrome and Firefox offer it, and so does the `ubs`
CLI (first, by preference); the proxy decides whether it is used:

- **Cloudflare Tunnel**: on already.
- **Caddy**: on by default from 2.10.
- **nginx, HAProxy and others on OpenSSL**: on by default with OpenSSL 3.5 or
  later; older OpenSSL can't offer it.

Check it with OpenSSL 3.5 or later: `openssl s_client -groups X25519MLKEM768
-connect sync.example.com:443 </dev/null` connects only if the proxy offers it.

### Unraid

Use Docker's Add Container with the template in
[`deploy/unraid/ubs-server.xml`](../deploy/unraid/ubs-server.xml):

1. Copy it to the flash drive as
   `/boot/config/plugins/dockerMan/templates-user/my-ubs-server.xml` (the
   `flash` share, or `cp` in the Unraid terminal).
2. **Docker → Add Container**, pick **ubs-server** under Template.
3. Fill in **Server secret** (`openssl rand -base64 48`) and Apply.

The container pulls `ghcr.io/universal-software-org/universal-browser-sync:latest`, publishes the
API on port 8787 and keeps its database and backups in
`/mnt/user/appdata/ubs-server`. Unraid's update check offers new versions as
they are published. Point a Cloudflare Tunnel or reverse proxy at
`http://<unraid-ip>:8787`.

The template's **Extra Parameters** hold `--user 99:100`: the server then runs
as `nobody:users`, who own appdata. Without it the image's own user
(uid 65532) can't write the data path, and the container stops with
`cannot write to /data`. To set it up by hand instead of from the template:
repository `ghcr.io/universal-software-org/universal-browser-sync:latest`, extra parameters
`--user 99:100`, a port from 8787 to container port 8080, a path from
`/mnt/user/appdata/ubs-server` to `/data`, and the variable
`UBS_SERVER_SECRET`, plus `UBS_REGISTRATION` as needed (see
[Configuration](#configuration)). Leave `UBS_TRUST_PROXY` off unless the proxy
or tunnel is the only thing that can reach port 8787: Unraid publishes it to
the whole network, and with it on, anyone there could pick their own
rate-limit address.

Run admin commands from the container's **Console** (`ubs-server admin
create-invite`, for example). The appdata backup plugin stops the container
before copying, which is a safe way to copy the database; the server's own
backups are in the `backups` folder beside it.

## Configuration

| Variable                           | Default                             | Meaning                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| ---------------------------------- | ----------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `UBS_STORE`                        | `sqlite`                            | Where accounts are kept: `sqlite` (`UBS_DATABASE`) or `remote`, a storage service at `UBS_STORE_URL` that several servers can share (see [A remote store](architecture.md#a-remote-store)). Self-hosting needs `sqlite`.                                                                                                                                                                                                                                            |
| `UBS_STORE_URL`, `UBS_STORE_TOKEN` | none                                | With `UBS_STORE=remote`: the storage service (e.g. `http://store:8090`, from `ubs-server store-serve`) and its token. Backups are then the service's job. Plain http carries the store token: keep the service on a private network, or put TLS in front of it.                                                                                                                                                                                                     |
| `UBS_DATABASE`                     | `/data/ubs.db`                      | The SQLite database file, created if missing. Its directory must be writable: SQLite keeps a write-ahead log beside it, and files in transit between devices are kept beside it in `ubs.db-files`. Migrations run on start. Space freed by deleted records is reused by later ones; when a quarter of the file is free (after a large account leaves, say), the next start compacts it first, which takes a while on a large database and needs free disk its size. |
| `UBS_SERVER_SECRET`                | (required)                          | At least 32 random characters. Keep it stable: it keys the fake salts that stop login enumeration.                                                                                                                                                                                                                                                                                                                                                                  |
| `UBS_BIND`                         | `0.0.0.0:8080`                      | API listen address.                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `UBS_CELL_ID`                      | `c1`                                | Which cell this server is, `c1` to `c1023`. Leave it alone unless several servers sit behind a router; every device token starts with it.                                                                                                                                                                                                                                                                                                                           |
| `UBS_REGISTRATION`                 | `open` (`invite` with compose)      | `open`, `invite` (needs a code) or `closed` (existing accounts only). With `open`, a taken login is reported at sign-up, so account existence can't be hidden. The extension asks for an invite code only when the server is invite-only.                                                                                                                                                                                                                           |
| `UBS_INVITE_CODES`                 | none                                | Reusable invite codes, comma-separated, accepted besides single-use ones when `UBS_REGISTRATION=invite`. At least 12 characters each; see [Invite codes](#invite-codes).                                                                                                                                                                                                                                                                                            |
| `UBS_INVITE_FAILURES_PER_MIN`      | `60`                                | Wrong invite codes per minute across the whole server (every server sharing a remote store), from any address. Past it, sign-ups wait for the rest of the minute.                                                                                                                                                                                                                                                                                                   |
| `UBS_QUOTA_MIB`                    | `2048`                              | Default storage per account: synced data, plus files waiting to be fetched. Keep it above `UBS_MAX_FILE_MIB`, or the largest files can't be sent; the server warns at start if it isn't.                                                                                                                                                                                                                                                                            |
| `UBS_DENY_COLLECTIONS`             | none                                | Collections accounts may not grow unless set per account, comma-separated, from `tabs`, `history` and `bookmarks` (e.g. `history`); any other name is refused. What they already hold can still be read and deleted.                                                                                                                                                                                                                                                |
| `UBS_MAX_FILE_MIB`                 | `1024`                              | The largest file a device may send to another unless set per account, up to `2048`. `0` turns sending files off. Files waiting to be fetched count against the quota, for at most 7 days.                                                                                                                                                                                                                                                                           |
| `UBS_RETENTION_DAYS`               | `90`                                | The longest a record is kept unless set per account. It is also how far back Firefox syncs history (Chrome stays at 90 days).                                                                                                                                                                                                                                                                                                                                       |
| `UBS_TRUST_PROXY`                  | off                                 | Take client IPs from `X-Forwarded-For`. Turn on only behind a proxy that sets it (compose does), and never with the app port reachable directly: clients could then pick their own rate-limit key.                                                                                                                                                                                                                                                                  |
| `UBS_AUTH_RATE_PER_MIN`            | `30`                                | Per-IP limit on sign-up, login, recovery and joining a pairing.                                                                                                                                                                                                                                                                                                                                                                                                     |
| `UBS_RATE_PER_MIN`                 | `1200`                              | Per-IP limit on everything else but file chunks. IPv6 clients are limited per /64.                                                                                                                                                                                                                                                                                                                                                                                  |
| `UBS_FILE_CHUNKS_PER_MIN`          | `12000`                             | Per-IP limit on file chunks, 1 MiB each, apart from the one above so sending a file doesn't use up syncing's: 12,000 a minute is about 200 MiB/s.                                                                                                                                                                                                                                                                                                                   |
| `UBS_FILE_MIB_PER_SEC`             | `0`                                 | How fast one account may upload files, after a first 32 MiB at full speed; `0` doesn't limit it. Faster uploads are slowed down rather than refused, so one account can't take the disk from everyone: worth setting on a server many people share.                                                                                                                                                                                                                 |
| `UBS_LOGIN_FAILURES_PER_MIN`       | `10`                                | Failed passphrase or recovery checks per login per minute, counted across every server sharing a remote store; further attempts are refused until the minute is up, from any address.                                                                                                                                                                                                                                                                               |
| `UBS_METRICS`                      | off                                 | Count requests and serve Prometheus `/metrics` on `UBS_METRICS_BIND` (see [Monitoring](#monitoring)).                                                                                                                                                                                                                                                                                                                                                               |
| `UBS_METRICS_BIND`                 | `127.0.0.1:9100`                    | Address for `/metrics`, with `UBS_METRICS`. Keep it private.                                                                                                                                                                                                                                                                                                                                                                                                        |
| `UBS_ADMIN_BIND`                   | off                                 | Address for the admin API, which moves accounts between servers (see [Moving an account](#moving-an-account)). Keep it private.                                                                                                                                                                                                                                                                                                                                     |
| `UBS_ADMIN_TOKEN`                  | none                                | At least 32 characters; the admin API's bearer token. Required with `UBS_ADMIN_BIND`.                                                                                                                                                                                                                                                                                                                                                                               |
| `UBS_DB_READERS`                   | `8`                                 | Connections reading the database at once. Writes go one at a time through a connection of their own.                                                                                                                                                                                                                                                                                                                                                                |
| `UBS_MIN_FREE_MIB`                 | `1024`                              | Free space kept on the database's disk. Uploads of records, commands and new files get `507 server_full` rather than leave less; reading, deleting and the cleanup go on. `0` holds nothing back. See [Disk space](#disk-space).                                                                                                                                                                                                                                    |
| `UBS_BACKUP_DIR`                   | none (`/data/backups` in the image) | Back up the database here; unset, no backups. See [Backups](#backups).                                                                                                                                                                                                                                                                                                                                                                                              |
| `UBS_BACKUP_EVERY_HOURS`           | `24`                                | How often. One is taken at start unless the newest is younger than this.                                                                                                                                                                                                                                                                                                                                                                                            |
| `UBS_BACKUP_KEEP`                  | `14`                                | Backups kept; older ones are deleted.                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `UBS_LOG_JSON`                     | off                                 | JSON log lines. Logs never contain payloads.                                                                                                                                                                                                                                                                                                                                                                                                                        |

The four account defaults (`UBS_QUOTA_MIB`, `UBS_DENY_COLLECTIONS`, `UBS_RETENTION_DAYS`, `UBS_MAX_FILE_MIB`) are applied by the process that holds the database: set them on `store-serve` when `UBS_STORE=remote`, where the servers' own values are ignored.

## Administration

All `ubs-server admin` commands open `UBS_DATABASE`, and `create-invite`
also needs `UBS_SERVER_SECRET`. They can run while the server does. With
compose, prefix them with `docker compose exec server`, which has both; on
Unraid, use the container's console.

```sh
ubs-server admin generate-invite-code                # prints a code for UBS_INVITE_CODES (no database needed)
ubs-server admin create-invite --count 5 --days 30   # prints single-use codes
ubs-server admin list-accounts
ubs-server admin set-limits alice@example.com --quota-mib 500 --deny "" --retention-days 365 --max-file-mib 100
                                                     # each takes `default` too; left out, it stays
ubs-server admin delete-account alice@example.com
ubs-server admin purge                               # run the hourly cleanup now
ubs-server admin metrics [--once]                    # the running server's metrics, live (no database needed)
ubs-server admin backup create                       # back up now, into UBS_BACKUP_DIR
ubs-server admin backup list                         # the backups there, newest first
ubs-server admin backup restore latest               # with the server stopped; see Restoring
ubs-server admin restored [--account <login>]        # after other restores; see Restoring
ubs-server admin freeze-account alice@example.com    # see Moving an account
ubs-server admin export-account alice@example.com --out alice.cbor
ubs-server admin import-account alice.cbor
ubs-server admin mark-moved alice@example.com --cell c2
ubs-server admin unfreeze-account alice@example.com
```

Users can also delete their own account from the extension's settings.

### Moving an account

An account can move to another server without its devices signing in again
or uploading anything. Give each server its own `UBS_CELL_ID` (`c1`, `c2`, …),
then:

1. On the old server, `freeze-account`: writes wait (devices retry), reads
   carry on.
2. `export-account` there, and `import-account` the file on the new server.
   It arrives frozen. The file holds only hashes and ciphertext, like the
   database; delete it afterwards.
3. Point the account's devices at the new server. With a router in front of
   both, that's a change to its routing; with one address per server, the
   devices' server address has to change.
4. On the old server, `mark-moved --cell <new cell>`: the account is deleted
   there, and for 90 days its devices are told where it went.
5. On the new server, `unfreeze-account`.

The admin API (`UBS_ADMIN_BIND`) does the same over HTTP for a router, and
tells connected devices at once rather than at their next check.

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

## Disk space

Quotas are per account and nothing adds them up, so they may promise more
than the disk holds: ten accounts with the default 2 GiB share a 5 GiB disk
fine until they all fill their quotas. The disk holds:

- the database, `ubs.db` (and `ubs.db-wal` while the server runs): about what
  the accounts store (`ubs_stored_bytes`), plus space freed by deleted records
  that later ones reuse;
- files on their way between devices, in `ubs.db-files`, for a week at most;
- the backups: `UBS_BACKUP_KEEP` copies of the database without its free
  space, and room for one more while it is written;
- room to compact: a start rewrites the database once a quarter of it is free,
  which needs free space its size. A start with less skips that and says so.

When the disk runs low, the server keeps `UBS_MIN_FREE_MIB` (1 GiB by default)
free. Uploads of records, commands and new files then get `507 server_full`,
and the extension says the server is out of storage space instead of
retrying. Reading, deleting, the hourly cleanup and backups go on, so devices
keep their data and the disk never fills up so far that the database can't
write. A backup that wouldn't fit fails and logs why. The server warns at
start when the disk is already below `UBS_MIN_FREE_MIB`, or when one account's
quota is more than the free space.

To get space back, lower `UBS_BACKUP_KEEP`, lower quotas (`admin set-limits`:
accounts over theirs keep what they have but can't add to it), delete accounts
or move some to another server (see [Moving an account](#moving-an-account)).
Watch `ubs_disk_free_bytes` (see [Monitoring](#monitoring)). With
`UBS_STORE=remote` the storage service keeps the space instead: `store-serve`
reads `UBS_MIN_FREE_MIB` too.

## Backups

Back up two things: the database, and the server secret. Keep the secret
(`.env`, or the Unraid template's value) somewhere safe apart from the
database, such as a password manager. Without the same `UBS_SERVER_SECRET`,
outstanding single-use invite codes stop working and the fake salts for
unknown logins change.

A backup can't be read without the users' passphrases or recovery keys, and
neither can a lost one. It still shows logins, device names, how much each
account stores and when it synced, so encrypt copies you keep elsewhere.

### The server's own backups

With `UBS_BACKUP_DIR` set, as it is in the image, the server copies its
database into that directory when it starts and then every
`UBS_BACKUP_EVERY_HOURS` (default 24), as `ubs-<UTC time>.db`. It keeps the
newest `UBS_BACKUP_KEEP` (default 14) and logs a line for each. Each backup is
a complete SQLite database, made without stopping writes. To take one now, run
`ubs-server admin backup create`; `admin backup list` shows them all.

Backups leave out `ubs.db-files`, the files on their way between devices.
They are kept for days at most; after a restore, files sent before it can't
be fetched, and their senders' devices show them as not delivered.

The backups sit on the same disk as the database, so copy `data/backups` to
another machine too (restic, rclone, a NAS share, Unraid's appdata backup).
Copying `ubs.db` itself is safe only while the server is stopped: a running
server keeps recent writes in `ubs.db-wal` beside it.

### Restoring

Stop the server, restore a backup, and start it again:

```sh
docker compose stop server
docker compose run --rm server admin backup list      # pick one, or take the newest:
docker compose run --rm server admin backup restore latest
docker compose start server
```

On Unraid, stop the container, then in the Unraid terminal:

```sh
docker run --rm --user 99:100 -v /mnt/user/appdata/ubs-server:/data \
  ghcr.io/universal-software-org/universal-browser-sync:latest admin backup restore latest
```

`restore` takes `latest`, a name from `list`, or the path of any copy of the
database. It refuses while a server runs on the database (the server holds
`ubs.db.lock`), checks that the copy is a UBS database, and moves the database
it replaces aside as `ubs.db.before-restore-<time>`; delete that once the
server works. Migrations run when the server starts, so a backup from an older
version comes up to date.

A restore puts back the state at the time of the backup, and devices that
synced after it hold changes the server lost. To find them, devices watch
their account's _sync epoch_, which changes on every restore: a server started
on a restored database gives every account a new epoch. Only when you put a
database back another way (a disk snapshot, a file copied in by hand) start
new epochs yourself before starting the server again:

```sh
docker compose run --rm server admin restored
```

After putting back a single account (an export of it, say), run
`admin restored --account <login>` to start a new epoch for it alone.

Each device that had synced past the restored state then uploads all of its
bookmarks, recent history and open tabs again. What the restore rolls back
anyway:

- Accounts created since the backup are gone and must sign up again; devices
  paired since must pair again.
- Passphrase changes since the backup are undone: sign in with the old one.
- Bookmarks and history deleted since the backup can come back.
- Devices revoked since the backup (a stolen laptop, say) work again. Open the
  device list after a restore and revoke them again.

## Monitoring

With `UBS_METRICS=true` the server serves Prometheus metrics at
`http://UBS_METRICS_BIND/metrics` (default `127.0.0.1:9100`), on a listener of
its own so they never reach the public port. Keep that address private. Off,
the server neither listens there nor times requests.

To look without any other tools, run `ubs-server admin metrics` on the same
machine (`docker compose exec server ubs-server admin metrics`, or the Unraid
console). It reads `/metrics` every 2 seconds (`--every`) and shows
requests per second, the 5xx share, p50/p95/p99 latency of the busiest
routes, sync activity, throttled guesses, the free disk, and when the last
backup and cleanup ran, until Ctrl-C. `--once`, or output that isn't a terminal, prints one
snapshot. `--url` or `UBS_METRICS_URL` points it at another address.

For dashboards and alerts, scrape it with Prometheus, Grafana Agent, VictoriaMetrics or
anything else that reads the format; no dashboard ships with the server.
Nothing in it names a user: requests are labelled by route template
(`/v1/collections/{name}`), never by the path sent, and no label holds a
login, collection or device.

| Metric                                                                                            | Type                  | What                                                                                                                     |
| ------------------------------------------------------------------------------------------------- | --------------------- | ------------------------------------------------------------------------------------------------------------------------ |
| `ubs_build_info{version}`                                                                         | gauge                 | Always 1; the server's version.                                                                                          |
| `ubs_process_start_time_seconds`                                                                  | gauge                 | When the server started.                                                                                                 |
| `ubs_http_responses_total{class}`                                                                 | counter               | Responses by status class, `1xx` to `5xx`.                                                                               |
| `ubs_http_request_duration_seconds{method,route}`                                                 | histogram             | Time until the response starts, 5 ms to 10 s buckets. A push connection counts until it is upgraded.                     |
| `ubs_rate_limited_total`                                                                          | counter               | Requests refused with 429.                                                                                               |
| `ubs_guesses_throttled_total{kind}`                                                               | counter               | Attempts refused by the guessing caps: `login`, `passphrase`, `recovery`, `invite`.                                      |
| `ubs_records_uploaded_total`, `ubs_bytes_uploaded_total`                                          | counter               | Records uploaded, and their encrypted bytes.                                                                             |
| `ubs_files_created_total`                                                                         | counter               | Files reserved for sending to a device.                                                                                  |
| `ubs_file_bytes_uploaded_total`, `ubs_file_bytes_downloaded_total`                                | counter               | Encrypted file bytes in and out.                                                                                         |
| `ubs_commands_sent_total`                                                                         | counter               | Commands queued for devices, such as a sent tab or file.                                                                 |
| `ubs_signups_total`                                                                               | counter               | Accounts created.                                                                                                        |
| `ubs_push_connections`                                                                            | gauge                 | Open push connections.                                                                                                   |
| `ubs_accounts`, `ubs_devices`, `ubs_stored_bytes`                                                 | gauge                 | Totals, read from the database at each scrape.                                                                           |
| `ubs_purged_total{kind}`                                                                          | counter               | What the hourly cleanup removed: `records`, `commands`, `pairing_channels`, `files`.                                     |
| `ubs_purge_failures_total`, `ubs_purge_last_success_timestamp_seconds`                            | counter, gauge        | Failed cleanups, and when one last succeeded (absent until then).                                                        |
| `ubs_backup_failures_total`, `ubs_backup_last_success_timestamp_seconds`, `ubs_backup_last_bytes` | counter, gauge, gauge | Failed backups, and when the newest backup in `UBS_BACKUP_DIR` was taken and its size (absent until there is one).       |
| `ubs_disk_free_bytes`, `ubs_disk_reserve_bytes`                                                   | gauge, gauge          | Free space on the database's disk, and how much of it is kept back (`UBS_MIN_FREE_MIB`). Absent with `UBS_STORE=remote`. |

Counters start from zero when the server restarts; `rate()` and `increase()`
allow for that.

Queries to start a dashboard or alerts from:

```promql
# p95 latency per route, over 5 minutes
histogram_quantile(0.95, sum by (route, le) (rate(ubs_http_request_duration_seconds_bucket[5m])))

# Share of 5xx responses; alert above 0.05 for 10 minutes
sum(rate(ubs_http_responses_total{class="5xx"}[5m])) / sum(rate(ubs_http_responses_total[5m]))

# Hours since the last backup; alert above twice UBS_BACKUP_EVERY_HOURS
(time() - ubs_backup_last_success_timestamp_seconds) / 3600

# Writes stop below the reserve; alert at twice it
ubs_disk_free_bytes < 2 * ubs_disk_reserve_bytes

# Cleanup should succeed hourly; alert above 3 hours
(time() - ubs_purge_last_success_timestamp_seconds) / 3600

# Someone guessing a passphrase, or keeping an owner from signing in on a new browser (see TODO.md)
increase(ubs_guesses_throttled_total{kind="login"}[1h]) > 0
```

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
[performance.md](performance.md).

- **Limits.** The defaults suit a server for a household: 2 GiB per account,
  files up to 1 GiB, uploads at full speed. With sign-up open to strangers,
  lower `UBS_QUOTA_MIB` and `UBS_MAX_FILE_MIB` (100 and 25 MiB were the
  defaults before) and set `UBS_FILE_MIB_PER_SEC` (4 is a fair share). The
  server warns at start when sign-up is open and uploads aren't paced.

- **One process.** The database is a file that one server process owns, and
  push notifications go from that process's writes straight to its WebSocket
  connections, so with `UBS_STORE=sqlite` the server doesn't run as several
  replicas. Scale it up (faster disk and CPUs), or out: in cells behind a
  router, or as stateless servers in front of a storage service
  (`UBS_STORE=remote`), where each keeps its own per-address rate limits and
  the store counts failed logins and wrong invite codes for all of them.
- **Quotas** count each record's payload plus 128 bytes, so empty tombstones
  are not free and an account cannot fill the database with them.
- **Account limits** (quota, denied collections, retention, largest file)
  default to `UBS_QUOTA_MIB`, `UBS_DENY_COLLECTIONS`, `UBS_RETENTION_DAYS` and
  `UBS_MAX_FILE_MIB`, and can be set per account with `admin set-limits` or
  the admin API's `PUT /admin/v1/accounts/{login}/limits` (`{"quota_bytes": …,
"denied_collections": […], "retention_days": …, "max_file_bytes": …}`;
  `null` resets a field, a field left out stays).
- **Rate limits** are per client address and kept in memory. Behind a load
  balancer or CDN, set `UBS_TRUST_PROXY` and make sure it overwrites (not
  appends to an untrusted) `X-Forwarded-For`.
- **Cleanup** runs hourly. It removes expired history and tab records,
  expired commands and pairings, files not fetched within 7 days (or not
  finished uploading within the hour, giving their storage back), unused
  invites, moved accounts' old tokens after 90 days, and bookmark tombstones
  older than 90 days.
- **Backups**: the server's own (see [Backups](#backups)), copied off the
  machine, restored with `ubs-server admin backup restore`. After putting a
  database back any other way, run `ubs-server admin restored` before the
  server starts.
- **Disk**: quotas may add up to more than the disk; the server keeps
  `UBS_MIN_FREE_MIB` free and refuses new data below it (see
  [Disk space](#disk-space)).
- **Metrics**: turn on `UBS_METRICS` and alert on them (see
  [Monitoring](#monitoring)).
- Users who forget both passphrase and recovery key cannot be helped. That
  is the point of end-to-end encryption; say so in your sign-up page.
