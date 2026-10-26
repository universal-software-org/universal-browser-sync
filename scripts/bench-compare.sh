#!/usr/bin/env bash
# Compares how fast two builds take uploads, on this machine, side by side.
#
#   scripts/bench-compare.sh master             # master against the working tree
#   scripts/bench-compare.sh d7f9e91^ d7f9e91   # two commits
#
# Each side is built in its own worktree under target/bench-compare with this
# tree's crates/ubs-server/examples/writebench.rs, so older commits can be
# measured too. The runs alternate between the sides, so whatever else the
# machine is doing falls on both. Fails if the second side's median is more
# than BENCH_TOLERANCE (default 0.15) slower than the first's.
#
# BENCH_ROUNDS (3), BENCH_SECS (15) and BENCH_PREFILL_MIB (200) set the runs.
# The databases go under target/, which must not be on tmpfs.
set -euo pipefail
cd "$(dirname "$0")/.."

base_ref=${1:?usage: scripts/bench-compare.sh BASE [HEAD]}
head_ref=${2:-}
rounds=${BENCH_ROUNDS:-3}
secs=${BENCH_SECS:-15}
prefill=${BENCH_PREFILL_MIB:-200}
tolerance=${BENCH_TOLERANCE:-0.15}
root=$PWD
work=$root/target/bench-compare
bench=crates/ubs-server/examples/writebench.rs

cleanup() {
  for side in base head; do
    [ -d "$work/$side" ] && git worktree remove --force "$work/$side" 2>/dev/null || true
  done
}
trap cleanup EXIT
mkdir -p "$work"

# Prints the tree to build for a ref: a fresh worktree, or this one.
tree() {
  local side=$1 ref=$2
  if [ -z "$ref" ]; then
    echo "$root"
    return
  fi
  git worktree remove --force "$work/$side" 2>/dev/null || true
  git worktree add --detach --force "$work/$side" "$ref" >/dev/null
  cp "$root/$bench" "$work/$side/$bench"
  echo "$work/$side"
}

base_tree=$(tree base "$base_ref")
head_tree=$(tree head "$head_ref")
for t in "$base_tree" "$head_tree"; do
  (cd "$t" && cargo build --release -q -p ubs-server --example writebench)
done

results=$work/results.tsv
: >"$results"
for round in $(seq 1 "$rounds"); do
  for side in base head; do
    t=${side}_tree
    line=$("${!t}/target/release/examples/writebench" --secs "$secs" --prefill-mib "$prefill" \
      --dir "$work/db-$side")
    echo "round $round $side $line"
    printf '%s\t%s\n' "$side" "$line" >>"$results"
  done
done

python3 - "$results" "$base_ref" "${head_ref:-working tree}" "$tolerance" <<'EOF'
import json, os, statistics, sys

path, base_ref, head_ref, tolerance = sys.argv[1], sys.argv[2], sys.argv[3], float(sys.argv[4])
runs = {"base": [], "head": []}
for line in open(path):
    side, data = line.rstrip("\n").split("\t", 1)
    runs[side].append(json.loads(data))

def median(side, key):
    return statistics.median(r[key] for r in runs[side])

base, head = median("base", "uploads_per_sec"), median("head", "uploads_per_sec")
ratio = head / base
table = "\n".join([
    "| | uploads/s (median) | p99 (median) | runs |",
    "|---|---|---|---|",
    f"| base `{base_ref}` | {base:.0f} | {median('base', 'p99_ms'):.1f} ms | "
    + ", ".join(f"{r['uploads_per_sec']:.0f}" for r in runs["base"]) + " |",
    f"| head `{head_ref}` | {head:.0f} | {median('head', 'p99_ms'):.1f} ms | "
    + ", ".join(f"{r['uploads_per_sec']:.0f}" for r in runs["head"]) + " |",
])
verdict = f"head/base = {ratio:.2f}" + (
    f": slower by more than {tolerance:.0%}" if ratio < 1 - tolerance else ""
)
report = f"### Write throughput\n\n{table}\n\n{verdict}\n"
print("\n" + report)
if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
    with open(summary, "a") as f:
        f.write(report)
sys.exit(1 if ratio < 1 - tolerance else 0)
EOF
