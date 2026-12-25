#!/usr/bin/env bash
# Run each watched test R times under CPU load and print how often it passed.
#
# usage: scripts/flake-watch.sh [<target> <test>]...
#
# With no arguments the watch list below runs. A <target> is `lib` (unit tests in src/) or an
# integration test binary (`local`, `remote`, `agent_scale`: see Cargo.toml); <test> is the exact
# test path within it (`unadmitted::<name>` for a test in tests/unadmitted.rs).
#
# Environment:
#   R            runs per test (default 20)
#   LOAD         CPU spinners kept busy while the tests run (default: half the CPUs; 0: none)
#   SUITE_LOCK   optional: a lock wrapper (`<lock> <cmd>...`; a `.py` file runs with python3).
#                The whole watch (build, load and every run) runs under it once, so neither the
#                runs nor the spinners ever overlap other heavy jobs on this machine. Default:
#                none.
#   CARGO_TARGET_DIR  as for cargo
#
# Each test binary is built once, and cargo is asked once per binary (as its test runner) for
# the environment it runs that binary with; every run then starts the binary directly, with
# that environment, from the package root, as `cargo test -- --exact <test>` would (without
# cargo's start-up and freshness check each time). If that can't be had, runs go through cargo.
#
# Each run's output is kept under $FLAKE_LOG_DIR (default a fresh dir in /tmp); the summary
# names the logs of failed runs. Exits 1 if any run failed.
set -euo pipefail

# As cargo's test runner (see `capture` below): record the test binary and the environment
# cargo gives it, NUL-separated, and run nothing.
if [ -n "${FLAKE_WATCH_ENV_OUT:-}" ]; then
  out=$FLAKE_WATCH_ENV_OUT
  unset FLAKE_WATCH_ENV_OUT
  {
    printf '%s\0' "$1"
    while IFS= read -r v; do
      printf '%s=%s\0' "$v" "${!v}"
    done < <(compgen -e)
  } >"$out"
  exit 0
fi

here=$(cd "$(dirname "$0")/.." && pwd)
self="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"
R=${R:-20}
ncpu=$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 2)
LOAD=${LOAD:-$((ncpu / 2))}

case "$R" in '' | *[!0-9]*) echo "flake-watch: R must be a number, got '$R'" >&2; exit 2 ;; esac
case "$LOAD" in '' | *[!0-9]*) echo "flake-watch: LOAD must be a number, got '$LOAD'" >&2; exit 2 ;; esac

# The watch list: tests that failed under load at least once.
watched=(
  lib wrapper::connect::tests::daemon_expected_while_lock_held
  local unadmitted::unwatched_runner_forwards_signals
  local wrapper::concurrent_wrappers_start_one_daemon
  remote remote_transport::pull_missing_blob_is_typed_and_session_survives
  agent_scale committed_follower_delivered_when_rmeta_equal
  lib store::tests::private_bytes_excludes_shared_blocks
  agent_scale no_cpu_leader_demoted_after_leader_stall
)

if [ $# -gt 0 ]; then
  if [ $(($# % 2)) -ne 0 ]; then
    echo "usage: $0 [<target> <test>]..." >&2
    exit 2
  fi
  watched=("$@")
fi

# The lock, taken once for everything below: the script runs again under it.
if [ -n "${SUITE_LOCK:-}" ] && [ -z "${FLAKE_WATCH_LOCKED:-}" ]; then
  if [ ! -f "$SUITE_LOCK" ]; then
    echo "flake-watch: SUITE_LOCK names no file: $SUITE_LOCK" >&2
    exit 2
  fi
  case "$SUITE_LOCK" in
    *.py) lock=(python3 "$SUITE_LOCK") ;;
    *) lock=("$SUITE_LOCK") ;;
  esac
  export FLAKE_WATCH_LOCKED=1
  exec "${lock[@]}" "$BASH" "$self" "$@"
fi

logs=${FLAKE_LOG_DIR:-$(mktemp -d /tmp/flake-watch.XXXXXX)}
mkdir -p "$logs"

spinners=()
stop_load() {
  if [ ${#spinners[@]} -gt 0 ]; then
    kill "${spinners[@]}" 2>/dev/null || true
    wait "${spinners[@]}" 2>/dev/null || true
    spinners=()
  fi
}
trap stop_load EXIT
trap 'exit 130' INT TERM

# cargo's argv for one target.
target_args() {
  if [ "$1" = lib ]; then
    echo "--lib"
  else
    echo "--test $1"
  fi
}

# Ask cargo for target $1's test binary and the environment it runs it with: cargo runs this
# script as the binary's runner, which records both in $logs/env-$1 and runs nothing.
capture() {
  local f="$logs/env-$1"
  rm -f "$f"
  # shellcheck disable=SC2046
  FLAKE_WATCH_ENV_OUT=$f cargo test --manifest-path "$here/Cargo.toml" --features test-hooks \
    $(target_args "$1") --quiet --config "target.'cfg(all())'.runner = [\"$BASH\", \"$self\"]" \
    -- --exact __flake_watch_capture__ >"$logs/capture-$1.log" 2>&1 || return 1
  [ -s "$f" ]
}

# One run of test $2 in target $1, output to $3: the binary directly when its environment was
# captured, else through cargo.
run_one() {
  local t=$1 name=$2 log=$3 f="$logs/env-$1" exe="" kv first=1
  local envs=()
  if [ -s "$f" ]; then
    while IFS= read -r -d '' kv; do
      if [ $first = 1 ]; then exe=$kv; first=0; else envs+=("$kv"); fi
    done <"$f"
    (cd "$here" && exec env -i ${envs[@]+"${envs[@]}"} "$exe" --exact "$name") >"$log" 2>&1
  else
    # shellcheck disable=SC2046
    cargo test --manifest-path "$here/Cargo.toml" --features test-hooks \
      $(target_args "$t") --quiet -- --exact "$name" >"$log" 2>&1
  fi
}

# Build every test binary first, so the runs time only the tests.
built=()
for ((i = 0; i < ${#watched[@]}; i += 2)); do
  t=${watched[i]}
  case " ${built[*]-} " in *" $t "*) continue ;; esac
  built+=("$t")
  # shellcheck disable=SC2046
  cargo test --manifest-path "$here/Cargo.toml" --features test-hooks \
    $(target_args "$t") --no-run --quiet >"$logs/build-$t.log" 2>&1 || {
    echo "flake-watch: building $t failed (see $logs/build-$t.log)" >&2
    exit 2
  }
  if ! capture "$t"; then
    echo "flake-watch: $t runs through cargo (no runner environment; see $logs/capture-$t.log)" >&2
  fi
done

for ((k = 0; k < LOAD; k++)); do
  (while :; do :; done) &
  spinners+=($!)
done

echo "flake-watch: R=$R, LOAD=$LOAD spinners, logs in $logs"
failed_any=0
summary=()
for ((i = 0; i < ${#watched[@]}; i += 2)); do
  t=${watched[i]}
  name=${watched[i + 1]}
  pass=0
  fail=0
  fails=()
  for ((n = 1; n <= R; n++)); do
    log="$logs/${t}--${name//::/-}--$n.log"
    if run_one "$t" "$name" "$log" && grep -q "test result: ok. 1 passed" "$log"; then
      pass=$((pass + 1))
    else
      fail=$((fail + 1))
      fails+=("$log")
    fi
  done
  line=$(printf '%-18s %-60s pass %3d  fail %3d' "$t" "$name" "$pass" "$fail")
  echo "$line"
  summary+=("$line")
  if [ "$fail" -gt 0 ]; then
    failed_any=1
    for f in "${fails[@]}"; do
      echo "    failed: $f"
    done
  fi
done
stop_load

echo
echo "flake-watch summary (R=$R, LOAD=$LOAD):"
printf '%s\n' "${summary[@]}"
exit "$failed_any"
