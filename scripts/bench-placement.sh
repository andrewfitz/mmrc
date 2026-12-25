#!/usr/bin/env bash
# Placement A/B: one cargo command over a copy of a workspace, cold and warm, under each
# placement this machine's daemon can be given per build: its own (config) placement, local
# only, everything a peer can take sent (`local_compiles = 0`), local_compiles at a few
# counts, and each peer alone. Writes a markdown table to $BENCH_ROOT/results-<date>.md and
# stdout.
#
# Required environment (no defaults):
#   WORKSPACE   the workspace checkout to build (read only: it is copied)
#   BENCH_ROOT  scratch dir for the copy, target dirs, logs and results: a new or empty dir
#               (it is marked with .bench-placement-root, and only a marked dir is reused)
#   BENCH_CMD   the command to time, starting with `cargo ` (e.g. `cargo build --workspace`)
# Optional:
#   PEERS       peers to send to one at a time, as `send_to` names them (default: none)
#   LOCAL_NS    local_compiles counts to try (default: "2 4 8")
#   REPS        rounds; each round runs every variant, in a new order (default 2)
#   MAX_LOAD    run only while the 1-minute load average is below it (default 8); it is
#               checked before each round, waiting up to WAIT_MIN minutes (default 20)
#   MMRC_BIN    the mmrc whose daemon serves the builds (default: `mmrc` on PATH)
#
# Every variant is a per-build setting (MMRC_LOCAL_COMPILES, MMRC_SEND_TO) for the running
# daemon: nothing in its config or its farm changes. A cold run builds with a fresh
# `--cfg mmrc_bench_<nonce>` in RUSTFLAGS, so every unit's key is new to the farm (each
# machine's cache misses); the warm run after it builds the same keys again in a new target
# dir. Their results stay in the caches until the budget evicts them. RUSTFLAGS from the
# environment is kept; cargo then ignores `build.rustflags` in its config files.
set -euo pipefail

usage() {
  sed -n '2,/^set -euo/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//' >&2
  exit 2
}

missing=()
for v in WORKSPACE BENCH_ROOT BENCH_CMD; do
  if [ -z "${!v:-}" ]; then
    missing+=("$v")
  fi
done
if [ ${#missing[@]} -gt 0 ]; then
  echo "bench-placement: set ${missing[*]}" >&2
  usage
fi
case "$BENCH_CMD" in
  "cargo "*) ;;
  *) echo "bench-placement: BENCH_CMD must start with 'cargo ': $BENCH_CMD" >&2; usage ;;
esac
PEERS=${PEERS:-}
LOCAL_NS=${LOCAL_NS:-2 4 8}
REPS=${REPS:-2}
MAX_LOAD=${MAX_LOAD:-8}
WAIT_MIN=${WAIT_MIN:-20}
for n in $LOCAL_NS "$REPS" "$WAIT_MIN"; do
  case "$n" in '' | *[!0-9]*) echo "bench-placement: not a count: $n" >&2; usage ;; esac
done
MMRC_BIN=${MMRC_BIN:-$(command -v mmrc || true)}
if [ -z "$MMRC_BIN" ] || [ ! -x "$MMRC_BIN" ]; then
  echo "bench-placement: no mmrc binary (set MMRC_BIN)" >&2
  exit 2
fi
if ! "$MMRC_BIN" status >/dev/null 2>&1; then
  echo "bench-placement: no mmrc daemon answers ($MMRC_BIN status)" >&2
  exit 2
fi
WORKSPACE=$(cd "$WORKSPACE" && pwd)
marker=.bench-placement-root
if [ -e "$BENCH_ROOT" ] && [ ! -e "$BENCH_ROOT/$marker" ]; then
  if [ ! -d "$BENCH_ROOT" ] || [ -n "$(ls -A "$BENCH_ROOT")" ]; then
    echo "bench-placement: BENCH_ROOT must be a new or empty dir, or one an earlier run marked ($marker): $BENCH_ROOT" >&2
    exit 2
  fi
fi
mkdir -p "$BENCH_ROOT"
touch "$BENCH_ROOT/$marker"
BENCH_ROOT=$(cd "$BENCH_ROOT" && pwd)
case "$BENCH_ROOT/" in
  "$WORKSPACE"/*) echo "bench-placement: BENCH_ROOT must not be inside WORKSPACE" >&2; exit 2 ;;
esac
read -r -a cargo_args <<<"${BENCH_CMD#cargo }"

now() { python3 -c 'import time; print(f"{time.time():.3f}")'; }
elapsed() { python3 -c "import sys; print(f'{float(sys.argv[2]) - float(sys.argv[1]):.1f}')" "$1" "$2"; }
load1() { python3 -c 'import os; print(f"{os.getloadavg()[0]:.1f}")'; }
below() { python3 -c "import sys; sys.exit(0 if float(sys.argv[1]) < float(sys.argv[2]) else 1)" "$1" "$2"; }
# A counter from `mmrc stats` JSON in file $1.
counter() {
  python3 - "$1" "$2" <<'PY'
import json, sys
try:
    d = json.load(open(sys.argv[1]))
except ValueError:
    d = {}
print(int(d.get(sys.argv[2], 0) or 0))
PY
}

# Wait until the load is below MAX_LOAD, checking each minute for WAIT_MIN minutes.
quiet() {
  local i l
  for ((i = 0; i <= WAIT_MIN; i++)); do
    l=$(load1)
    if below "$l" "$MAX_LOAD"; then
      return 0
    fi
    echo "bench-placement: load $l, not below $MAX_LOAD; checking again in a minute" >&2
    [ "$i" -lt "$WAIT_MIN" ] && sleep 60
  done
  return 1
}

echo "bench-placement: copying $WORKSPACE to $BENCH_ROOT/ws" >&2
rsync -a --delete --exclude 'target*' "$WORKSPACE/" "$BENCH_ROOT/ws/"
targets="$BENCH_ROOT/targets"
logs="$BENCH_ROOT/logs"
mkdir -p "$targets" "$logs"

# The variants: name and its per-build environment.
variants=("config|" "local-only|MMRC_SEND_TO=mmrc-bench-no-such-peer" "send-all|MMRC_LOCAL_COMPILES=0")
for n in $LOCAL_NS; do
  variants+=("local-$n|MMRC_LOCAL_COMPILES=$n")
done
for p in $PEERS; do
  variants+=("only-$p|MMRC_LOCAL_COMPILES=0 MMRC_SEND_TO=$p")
done

rows=()
# One build: variant name, its env, the case (cold or warm), the nonce, the round.
build() {
  local name=$1 env_words=$2 case=$3 nonce=$4 round=$5
  local t="$targets/$name-$round-$case" before="$logs/$name-$round-$case.before.json"
  local after="$logs/$name-$round-$case.after.json" status=ok
  rm -rf "$t"
  mkdir -p "$t"
  "$MMRC_BIN" stats >"$before" 2>/dev/null || echo '{}' >"$before"
  local load t0 t1
  load=$(load1)
  t0=$(now)
  # shellcheck disable=SC2086
  (cd "$BENCH_ROOT/ws" && env $env_words CARGO_TARGET_DIR="$t" CARGO_BUILD_BUILD_DIR="$t" \
    RUSTFLAGS="${RUSTFLAGS:-} --cfg mmrc_bench_$nonce" \
    cargo "${cargo_args[@]}" >/dev/null 2>"$logs/$name-$round-$case.stderr") || status=failed
  t1=$(now)
  "$MMRC_BIN" stats >"$after" 2>/dev/null || echo '{}' >"$after"
  local d=() k
  for k in local_cached remote_compiles remote_fallbacks hits remote_hits; do
    d+=($(($(counter "$after" "$k") - $(counter "$before" "$k"))))
  done
  local row
  row="| $name | $round | $case | $(elapsed "$t0" "$t1") | ${d[0]} | ${d[1]} | ${d[2]} | ${d[3]} | ${d[4]} | $load | $status |"
  echo "$row" >&2
  rows+=("$row")
  rm -rf "$t"
}

skipped=""
for ((round = 1; round <= REPS; round++)); do
  if ! quiet; then
    skipped="the load stayed at or above $MAX_LOAD for $WAIT_MIN minutes before round $round"
    echo "bench-placement: $skipped; stopping" >&2
    break
  fi
  # Each round in a new order, so a drifting load favours no variant.
  order=()
  while IFS= read -r v; do
    order+=("$v")
  done < <(printf '%s\n' "${variants[@]}" | python3 -c 'import random, sys; l = sys.stdin.read().splitlines(); random.shuffle(l); print("\n".join(l))')
  for v in "${order[@]}"; do
    name=${v%%|*}
    env_words=${v#*|}
    nonce=$(python3 -c 'import secrets; print(secrets.token_hex(6))')
    build "$name" "$env_words" cold "$nonce" "$round"
    build "$name" "$env_words" warm "$nonce" "$round"
  done
done

out="$BENCH_ROOT/results-$(date +%F-%H%M).md"
rev=$(git -C "$WORKSPACE" rev-parse --short HEAD 2>/dev/null || echo unknown)
bq='`'
{
  echo "# mmrc placement A/B, $(date '+%F %H:%M')"
  echo
  echo "- workspace: ${bq}${WORKSPACE}${bq} at $rev"
  echo "- command: ${bq}${BENCH_CMD}${bq}; rounds: $REPS; peers alone: ${PEERS:-none}"
  echo "- mmrc: ${bq}${MMRC_BIN}${bq} ($("$MMRC_BIN" --version 2>/dev/null || echo unknown))"
  echo "- placement in config: $("$MMRC_BIN" status 2>/dev/null | sed -n 's/^placement *//p' | head -1)"
  if [ -n "$skipped" ]; then
    echo "- not finished: $skipped"
  fi
  echo
  echo "| variant | round | case | wall s | local | remote | remote fallbacks | hits | remote hits | load | result |"
  echo "|---|---|---|---|---|---|---|---|---|---|---|"
  printf '%s\n' ${rows[@]+"${rows[@]}"}
  echo
  echo "local: this daemon's cached local compiles; remote: its compiles on peers; hits count" \
    "this machine's cache, remote hits a peer's. Counters are the daemon's, so another build" \
    "running meanwhile shows in them. load: the 1-minute load average as the build began."
} | tee "$out"
echo "bench-placement: results in $out" >&2
