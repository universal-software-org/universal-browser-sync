#!/usr/bin/env bash
# Runs the end-to-end load test against a fresh local server.
#
#   scripts/loadtest.sh ramp                         # find the ceiling
#   scripts/loadtest.sh ramp --stages 200,1000 --hold 20
#   scripts/loadtest.sh storm --users 5000
#   scripts/loadtest.sh logins
#
# Arguments go to the load test (`... loadtest -- --help` lists them). The
# server, its embedded Postgres and the load generator all run on this machine
# and share its CPUs; the report notes how much each used.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo build --release -p ubs-server --example dev_server --example loadtest
ulimit -n "$(ulimit -Hn)"

# A big run leaves tens of thousands of sockets in TIME_WAIT for a minute; on
# kernels with a small ephemeral range the next run couldn't even bind a port.
for _ in $(seq 1 90); do
  [ "$(ss -Htn state time-wait 2>/dev/null | wc -l)" -lt 2000 ] && break
  sleep 2
done

out=target/loadtest
mkdir -p "$out"
rm -rf "$out/pg"
log="$out/server.log"

# An ephemeral database deletes its files on exit, so keeping them needs a persistent one.
ephemeral=1
[ "${UBS_LOADTEST_KEEP_PG:-}" = 1 ] && ephemeral=0
# Each extra port gives the generator another range of client ports (only
# ~4,000 on some kernels, e.g. WSL), so 20 ports allow ~80,000 connections.
UBS_DEV_PORT=0 UBS_DEV_EPHEMERAL=$ephemeral UBS_DEV_METRICS_PORT=0 UBS_DEV_EXTRA_LISTENERS="${UBS_LOADTEST_PORTS:-20}" \
  UBS_DEV_DATA_DIR="$out/pg" \
  RUST_LOG="${RUST_LOG:-warn}" ./target/release/examples/dev_server >"$log" 2>&1 &
server=$!
# UBS_LOADTEST_KEEP_PG=1 keeps the database files (and Postgres's log) for inspection.
trap 'kill "$server" 2>/dev/null; wait "$server" 2>/dev/null; [ "${UBS_LOADTEST_KEEP_PG:-}" = 1 ] || rm -rf "$out/pg"' EXIT

for _ in $(seq 1 300); do
  grep -q '^UBS_DEV_SERVER_READY ' "$log" && break
  kill -0 "$server" 2>/dev/null || { cat "$log"; exit 1; }
  sleep 0.2
done
field() { grep "^$1 " "$log" | cut -d' ' -f2; }

UBS_LOADTEST_URL="$(field UBS_DEV_SERVER_READY)" \
UBS_LOADTEST_EXTRA_URLS="$(field UBS_DEV_SERVER_ALSO | paste -sd, -)" \
UBS_LOADTEST_DATABASE_URL="$(field UBS_DEV_DATABASE_URL)" \
UBS_LOADTEST_METRICS_URL="$(field UBS_DEV_METRICS_URL)" \
UBS_LOADTEST_SERVER_PID="$server" \
  ./target/release/examples/loadtest --out "$out" "$@"
