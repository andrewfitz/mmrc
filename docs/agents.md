# mmrc: the guide for coding agents

mmrc (Multi-Machine Rust Compiling) is a Rust compile cache behind every `cargo` command. It caches each unit and shares
results across checkouts, worktrees and machines in the farm. It limits parallel compiles.
The build continues when the daemon cannot answer.

If `mmrc` is not on `PATH`, run `~/.mmrc/bin/mmrc` or the absolute path in
`$CARGO_HOME/config.toml`. On Windows, use `mmrc.exe` when the path requires it.

## Let mmrc manage the builds

mmrc does all throttling and distribution. It limits compiles by slots and memory, queues the
rest, and spreads them over every machine in the farm. Run the cargo command you need, when you
need it, and let mmrc do the rest. This holds with many agents building at once.

- Do not write scripts, wrappers, queues, locks or watchers to manage builds or machines.
- Do not set `-j`, `CARGO_BUILD_JOBS`, `RUST_TEST_THREADS` or `--test-threads` to throttle, and
  do not use `nice`. Set test threads only when a test is wrong in parallel.
- Do not keep builds on this machine. `mmrc send here`, `MMRC_LOCAL_COMPILES` and
  `MMRC_OFFLOAD=off` are the user's to choose.
- Do not pick a machine, or copy sources to one over `ssh`, to spread the load.
- Do not check load, memory or slots first, take turns with other agents, or stop their builds.
- If mmrc seems to place work badly, tell the user what `mmrc status` shows. Do not work around it.

## Is it set up?

A repository needs no mmrc files. `mmrc setup` points cargo at mmrc in
`build.rustc-wrapper` in `$CARGO_HOME/config.toml`.

Run these commands from the project.

    mmrc doctor                 checks the setup, this project and the peers
    mmrc status                 shows slots, builds, storage and machines

`mmrc doctor` tags each line with `ok`, `warn` or `FAIL`. It exits with code 1 after a `FAIL`
line.

A project or environment can bypass mmrc.

- A project config can set another `build.rustc-wrapper`.
- `RUSTC_WRAPPER` can name another tool.
- An empty `RUSTC_WRAPPER` with `RUSTC` set can run outside mmrc.
- `MMRC_DISABLE=1` is the one way to bypass mmrc on purpose.
- The machine may need `mmrc setup`.

Run `mmrc doctor`. Tell the user what it reports. Do not change these settings. Plain `cargo` works best with `~/.mmrc/bin/cargo` first on `PATH`. Another cargo still uses
mmrc for compiles. Test binaries, rustdoc and commands for other platforms need the shim.

## Building

Use the normal commands.

    cargo build
    cargo test
    cargo check
    cargo clippy
    cargo doc

Use any number of checkouts and worktrees. Cargo writes final outputs to `target/` or
`CARGO_TARGET_DIR`. After `mmrc setup --build-dir`, intermediate `deps/` and `build/` files use the storage
folder. Final outputs stay in `target/<profile>/`. Use `--message-format=json` to read
artifact paths.

While another cargo build uses the checkout, `check`, `clippy`, `test`, `bench`, `run` and
`nextest run` can use a pooled directory. `build` and `doc` wait. `[cargo] when_busy` controls
this behavior.

Cargo reads `cargo-jobs.toml` through `$CARGO_HOME/config.toml` when cargo is 1.94 or newer.
The daemon sets jobs from the machine and farm slots. A lower `-j` only slows the build.

`mmrc dev` can speed development builds. It can change threads, `opt-level` and debug info.
Release builds stay unchanged. Do not add a profile setting, `RUSTFLAGS`, nightly compiler or
`-Z` option for this mode. Set one build with `MMRC_DEV="fast debug=full"`.

Workspace crates are cached when `incremental = false`. With `mmrc incremental cache-first`,
a cache miss uses incremental compilation here and is not stored.

Tests use `mmrc run`. A test binary gets `RUST_TEST_THREADS` from its slot grant unless you
set it or pass `--test-threads`. A project runner remains in force. Build scripts get
`NUM_JOBS` and a bounded jobserver.

`mmrc offload tests` can run tests on an idle machine. A failed remote run runs here again.

Name another target with `cargo test --target <triple>`. mmrc sends supported commands to a
machine for that platform. Without one, mmrc cross-compiles when the local tools support it.
Use `mmrc install` when a tool is missing.

Use `mmrc cargo <args>` when several agents build one checkout. It leases a pooled target
directory and avoids cargo's build-directory lock. Its outputs stay in the leased directory.
Use `mmrc cargo run`, `mmrc cargo test` or `--message-format=json` to use them.

## Planning builds

The first build takes the longest. Later checkouts, worktrees and target directories can use
the cache when their sources, flags, dependencies and toolchain match.

Keep one target directory per worktree. A shared `CARGO_TARGET_DIR` makes cargo wait and can
repeat work.

Keep `RUSTFLAGS`, features, profile, target and toolchain consistent. `check`, `build`,
`clippy` and `test` can create different compiles.

Use `cargo test --workspace` for the whole graph. Use `-p` for one crate. Parallel builds
share identical compiles. The second build waits for the first result.

Placement choices belong to the user (`mmrc send --json` shows them). Report a build that waits
for a selected machine. Do not override it.

## Notices

After a compile waits more than 5 seconds, cargo prints an `mmrc:` line. It prints at most
one notice every 30 seconds for each build and wait type. The line names the unit, the wait
and the action. In most cases you do nothing.

| The line says | Meaning | Action |
|---|---|---|
| `waiting N s for an identical compile led by DIR` | Another build compiles the same unit. | None. Do not cancel the build. |
| `Leader made no progress for N s` | That build seems stuck. | None. A waiting build takes the compile over. |
| `queued N s for a compile slot, K of M` or `waiting for memory` | The machine is busy. | None. mmrc runs it when there is room. |
| `waiting N s on STEP` | Cargo downloads dependencies. | None. |
| `waiting N s for a free target dir` | Other `mmrc cargo` runs use every pooled directory. | None. It starts when one is free. |
| `compiling on PEER` | Another machine compiles this unit. | None. |
| `waiting N s for PEER to take it` | `MMRC_LOCAL_COMPILES` keeps the unit off this machine. | None. |
| `compiles wait for MACHINE, ..., as a placement rule says` | A rule of the user selects a machine that cannot take the unit. | Tell the user. Do not override the rule. The line names the commands that end it. |
| `send_to names no peer` or `no chosen peer is connected` | mmrc cannot follow the placement settings of this build. It compiles here. | None. Tell the user if they set those variables. |
| `PEER unavailable`, `did not finish it` or `was not shared` | This build compiles the unit here. | None. |
| `the daemon is restarting` | mmrc restarts or upgrades. | None. |
| `unmanaged mode (...)` | rustc runs without the cache. | None. If it repeats, run `mmrc doctor`. |
| `no TARGET machine in the farm` | No connected machine has that platform. | Tell the user what the line says to install. |
| `disk low` or `waiting N s for disk space` | The drive is almost full. mmrc frees space. | None. |
| `the storage folder DIR is missing` or `has not answered for N s` | The storage drive is unplugged or does not answer. | Tell the user. Only the user can answer a system dialog. |
| `cargo's rustc-wrapper is ...` or `copied between drives` | The setup changed, or can be faster. | Tell the user. |
| any other `mmrc:` line | mmrc reports a step or a fallback. | None. If the build fails, see [Troubleshooting](#troubleshooting). |

A last line follows when the wait ends, for example `got a compile slot after 40 s`.

## Rules

Do not cancel a build that waits for an identical compile. It finishes when the other build
finishes.

Do not run `cargo clean`, delete `target/`, or change `CARGO_TARGET_DIR` to work around mmrc.
The cache is outside `target/`.
Do not clear `RUSTC_WRAPPER`, set `RUSTC`, or set `MMRC_DISABLE` unless the user requests it.
Do not edit mmrc settings or the keys that setup writes to cargo's config.

Do not run `mmrc clean`, `stop`, `daemon`, `service`, `setup`, `uninstall` or `menubar`.
These commands change the machine for everyone. Reading commands are safe.

Do not run farm actions, change placement rules, change priority, or change machine modes
without a direct user request. Never add `--yes` on your own.

## Checking a build

    mmrc status --here [--json]

Run it from the checkout. It lists running, queued and waiting units, old waits, fallbacks
and reclaimed target directories. Use `--json` for the structured fields.

## Troubleshooting

Run `mmrc doctor` when a build bypasses mmrc, a daemon is unreachable or a result looks stale.
Show the output to the user. When a build waits, `mmrc status --here` names the unit and why.

Use `mmrc cargo` when cargo reports `Blocking waiting for file lock on build directory`.
Wait when cargo reports a package-cache lock. When every build recompiles, check that
`RUSTFLAGS`, features, profile, target and toolchain stay the same.

mmrc can reclaim target directories after idle time. Build again. The cache restores units
that still match.

A peer can be unavailable, lost or waiting for a PIN. Run `mmrc farm status --json` and report
what it says. The user fixes the peer or its direct cable.

## Environment

Set these variables only when the user requests them.

    MMRC_DISABLE=1                 plain rustc with no cache or limit
    MMRC_NOTICES=0                 hide `mmrc:` notices for one command
    MMRC_SEND_TO=<names>           send this build only to named machines
    MMRC_OFFLOAD=off               run tests only here
    MMRC_LOCAL_COMPILES=<N|all>    keep at most N compiles here
    MMRC_INCREMENTAL=<mode>        use cache-first or off for workspace crates
    MMRC_DIR, MMRC_CONFIG, MMRC_SOCKET   choose another state dir, config or socket
    MMRC_AUTOSTART=0               prevent daemon start on demand

## Commands for agents

    mmrc help <command>             print one command's usage
    mmrc doctor                     show setup problems and fixes
    mmrc status [--json]            show slots, queue, builds, store and machines
    mmrc status --here [--json]     show this checkout's builds
    mmrc config [--json]            show paths and effective settings
    mmrc farm status [--json]       show every machine and its jobs
    mmrc cargo <args>               run cargo in a pooled target directory
