# Self-hosting

The server is a single binary plus Postgres. It stores only encrypted records,
so a compromised server leaks how much you sync and when, but not what.

## Docker Compose

```sh
cp deploy/.env.example deploy/.env      # then set the secrets in it
docker compose -f deploy/docker-compose.yml up -d --build
```

This runs Postgres and the server, with the API on `127.0.0.1:8080` and
metrics on `127.0.0.1:9100`. Browsers require HTTPS for any server except
`localhost`. Either put your own reverse proxy in front of port 8080, or add
`--profile tls` to also run Caddy, which obtains a certificate for
`UBS_DOMAIN` automatically (ports 80 and 443 must reach it).

Check it is up: `curl http://127.0.0.1:8080/healthz` prints `ok`.

## Configuration

| Variable | Default | Meaning |
|---|---|---|
| `UBS_DATABASE_URL` | (required) | Postgres URL. Migrations run on start. |
| `UBS_SERVER_SECRET` | (required) | At least 32 random characters. Keep it stable: it keys the fake salts that stop login enumeration. |
| `UBS_BIND` | `0.0.0.0:8080` | API listen address. |
| `UBS_REGISTRATION` | `open` | `open`, `invite` (needs a code) or `closed` (existing accounts only). With `open`, a taken login is reported at sign-up, so account existence can't be hidden. |
| `UBS_QUOTA_MIB` | `100` | Default storage per account. |
| `UBS_TRUST_PROXY` | off | Take client IPs from `X-Forwarded-For`. Turn on only behind a proxy that sets it (compose does), and never with the app port reachable directly: clients could then pick their own rate-limit key. |
| `UBS_AUTH_RATE_PER_MIN` | `30` | Per-IP limit on sign-up, login, recovery and opening a pairing. |
| `UBS_RATE_PER_MIN` | `1200` | Per-IP limit on everything else. IPv6 clients are limited per /64. |
| `UBS_LOGIN_FAILURES_PER_MIN` | `10` | Failed passphrase or recovery checks per login per minute; further attempts are refused until the minute is up, from any address. |
| `UBS_METRICS_BIND` | off | Address for Prometheus `/metrics`. Keep it private. |
| `UBS_DB_MAX_CONNECTIONS` | `20` | Postgres pool size per replica. |
| `UBS_LOG_JSON` | off | JSON log lines. Logs never contain payloads. |

## Administration

All `ubs-server admin` commands read `UBS_DATABASE_URL`. With compose, prefix
them with `docker compose -f deploy/docker-compose.yml exec server`.

```sh
ubs-server admin create-invite --count 5 --days 30   # prints single-use codes
ubs-server admin list-accounts
ubs-server admin set-quota alice@example.com 500     # MiB, or `default`
ubs-server admin delete-account alice@example.com
ubs-server admin purge                               # run the hourly cleanup now
```

Users can also delete their own account from the extension's settings.

## Running a hosted service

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
  tombstones older than a year.
- **Backups**: back up Postgres. Without the users' passphrases or recovery
  keys a backup is unreadable, and so is a lost one.
- **Metrics** (`UBS_METRICS_BIND`): response counts by status class,
  rate-limited requests, uploads, commands, sign-ups, open push connections,
  and totals of accounts, devices and stored bytes. No per-user labels.
- Users who forget both passphrase and recovery key cannot be helped. That
  is the point of end-to-end encryption; say so in your sign-up page.
