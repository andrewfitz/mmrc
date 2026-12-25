#!/bin/sh
# Installed binaries carry no test hooks: build `--release` without
# `test-hooks` into a target dir of its own, and fail if the binary names any hook.
#
#   scripts/check-release-hooks.sh
#
# The target dir is `$CARGO_TARGET_DIR/check-release-hooks` (or `target/check-release-hooks`),
# so the check never reuses a build made with the feature. The build is for the host triple,
# named explicitly, so a `CARGO_BUILD_TARGET` or `build.target` can't put the binary elsewhere.
# The scan needs only `grep` (no binutils), and must find a string every build holds before
# finding no hook counts as a pass.
set -eu
cd "$(dirname "$0")/.."
target="${CARGO_TARGET_DIR:-target}/check-release-hooks"
host=$(rustc -vV | sed -n 's/^host: //p')
if [ -z "$host" ]; then
    echo "check-release-hooks: FAIL: no host triple in rustc -vV" >&2
    exit 1
fi

# A release that says it is not on crates.io never upgrades a farm member of another OS or CPU.
if ! grep -q '^pub(crate) const PUBLISHED: bool = true;' src/setup/mod.rs; then
    echo "check-release-hooks: FAIL: PUBLISHED in src/setup/mod.rs is not true: set it in the release commit" >&2
    exit 1
fi

cargo build --locked --release --target "$host" --target-dir "$target"
bin="$target/$host/release/mmrc"
case "$host" in *windows*) bin="$bin.exe" ;; esac
if [ ! -f "$bin" ] || [ ! -x "$bin" ]; then
    echo "check-release-hooks: FAIL: no binary at $bin" >&2
    exit 1
fi

# `grep -a`: the whole binary as text, every section.
scan() { grep -a -o -E "$1" "$bin" | sort -u; }
if [ -z "$(scan 'MMRC_SOCKET')" ]; then
    echo "check-release-hooks: FAIL: could not read the strings of $bin" >&2
    exit 1
fi
# MMRC_TEST_PARENT is no hook: the daemon looks for it in other processes' environments, to leave
# the compiles of mmrc's own tests to their daemons (src/daemon/unmanaged.rs). It is taken out
# before the scan, as a binary's strings run into each other.
found=$(LC_ALL=C tr -c '[:print:]' '\n' <"$bin" | sed 's/MMRC_TEST_PARENT/ /g' |
    grep -o -E 'MMRC_TEST_[A-Z0-9_]*|MMRC_DAEMON_TIMEOUT_MS|__test-launchctl' | sort -u)
if [ -n "$found" ]; then
    echo "check-release-hooks: FAIL: $bin contains test hooks:" >&2
    echo "$found" >&2
    exit 1
fi
echo "check-release-hooks: no test hooks in $bin"

# A release build (default features: `discovery`) advertises and browses on the
# real mDNS service type, never on the one test builds use.
if [ -z "$(scan '_mmrc\._tcp\.local\.')" ]; then
    echo "check-release-hooks: FAIL: $bin does not name the mDNS service type _mmrc._tcp.local." >&2
    exit 1
fi
found=$(scan '_mmrc-test\._tcp')
if [ -n "$found" ]; then
    echo "check-release-hooks: FAIL: $bin names the test mDNS service type:" >&2
    echo "$found" >&2
    exit 1
fi
echo "check-release-hooks: $bin uses the mDNS service type _mmrc._tcp.local."

# daemon_timeout_env_requires_feature: without the feature, MMRC_DAEMON_TIMEOUT_MS is
# ignored. cargo test passes when the filter matches nothing, so the test must have run: a rename
# fails the check instead of skipping it.
name=wrapper::connect::tests::daemon_timeout_env_requires_feature
if ! out=$(cargo test --lib --target "$host" --target-dir "$target" -- --exact "$name" 2>&1); then
    printf '%s\n' "$out" >&2
    echo "check-release-hooks: FAIL: $name failed" >&2
    exit 1
fi
printf '%s\n' "$out"
if ! printf '%s\n' "$out" | grep -q '^test result: ok\. 1 passed'; then
    echo "check-release-hooks: FAIL: $name did not run (renamed or moved?)" >&2
    exit 1
fi
echo "check-release-hooks: ok"
