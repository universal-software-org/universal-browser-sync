#!/usr/bin/env bash
# Runs the complete Quint + TLC formal verification suite for docs/models/sync_model.qnt:
#   1. Quint typecheck
#   2. Exhaustive TLC safety verification (sync_model: inv_converged, inv_no_loss)
#   3. Exhaustive TLC safety + temporal liveness verification (sync_model_liveness: liveness_no_stuck_sync)
#   4. 5/5 safeguard mutation checks (every disabled safeguard MUST fail TLC)
#
# Usage:
#   bash scripts/verify-sync-model.sh [--skip-lock]

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SPEC="$ROOT/docs/models/sync_model.qnt"
SKIP_LOCK=0
if [[ "${1:-}" == "--skip-lock" ]]; then
  SKIP_LOCK=1
fi

# Prefer JDK 21 if installed locally alongside an older default JDK.
if [[ -x "$HOME/.local/jdk-21/bin/java" ]]; then
  export PATH="$HOME/.local/jdk-21/bin:$PATH"
fi

QUINT_BIN="${QUINT_BIN:-}"
if [[ -z "$QUINT_BIN" ]]; then
  if command -v quint >/dev/null 2>&1; then
    QUINT_BIN="quint"
  else
    QUINT_BIN="npx --no-install @informalsystems/quint"
  fi
fi

cleanup() {
  rm -rf "$ROOT/_apalache-out"
}
trap cleanup EXIT

cd "$ROOT"

if [[ "$SKIP_LOCK" -eq 0 ]]; then
  echo "=== 1. Spec lock check ==="
  python3 "$ROOT/scripts/check-spec-lock.py"
fi

echo "=== 2. Quint typecheck ==="
$QUINT_BIN typecheck "$SPEC"

run_tlc_pass() {
  local main_mod="$1"
  shift
  echo "=== TLC PASS check: $main_mod ==="
  local out
  out="$($QUINT_BIN verify --backend=tlc --main="$main_mod" "$@" "$SPEC" 2>&1)"
  echo "$out" | grep -E "distinct states found|Finished checking temporal|Finished in|\[ok\]|\[violation\]|Error:" || true
  if ! grep -q "0 states left on queue" <<<"$out"; then
    echo "FAIL: TLC did not finish exhaustive search for $main_mod (missing '0 states left on queue')." >&2
    exit 1
  fi
  if ! grep -q "\[ok\] No violation found" <<<"$out"; then
    echo "FAIL: TLC reported a violation for $main_mod." >&2
    echo "$out" >&2
    exit 1
  fi
}

run_tlc_must_fail() {
  local main_mod="$1"
  echo "=== TLC MUTATION check (must fail): $main_mod ==="
  local out rc=0
  out="$($QUINT_BIN verify --backend=tlc --main="$main_mod" --invariant=inv_converged,inv_no_loss "$SPEC" 2>&1)" || rc=$?
  echo "$out" | grep -E "Error: Invariant|distinct states found|Finished in|\[violation\]" | tail -n 4 || true
  if [[ "$rc" -eq 0 ]]; then
    echo "FAIL: Mutation $main_mod unexpectedly passed TLC!" >&2
    exit 1
  fi
  if ! grep -q "Error: Invariant" <<<"$out"; then
    echo "FAIL: Mutation $main_mod exited $rc without an invariant violation:" >&2
    echo "$out" >&2
    exit 1
  fi
}

run_tlc_pass sync_model --invariant=inv_converged,inv_no_loss
run_tlc_pass sync_model_liveness --invariant=inv_converged,inv_no_loss --temporal=liveness_no_stuck_sync

for mut in \
  sync_model_without_discard \
  sync_model_without_read_before \
  sync_model_without_restart_unfinished \
  sync_model_without_restore_detection \
  sync_model_without_purge_detection; do
  run_tlc_must_fail "$mut"
done

echo "OK: sync_model.qnt passed exhaustive safety, temporal liveness, and 5/5 safeguard mutation checks."
