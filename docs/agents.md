# mmrc: the guide for coding agents

mmrc is this machine's Rust compile cache, behind every `cargo` you run. It compiles each unit
(one rustc run: a crate's lib, tests or build script) once and shares it across checkouts,
worktrees and machines; of identical compiles running at once, the others wait for the first.
It limits how many compiles run at once, so the machine stays responsive, and hands
compiles to other machines of its farm when they finish sooner there.
It manages itself. You never need to configure, restart or work around it.

If `mmrc` is not on your shell's `PATH`, run it as `~/.mmrc/bin/mmrc` (`mmrc.exe` on Windows),
or by the absolute path that `build.rustc-wrapper` names in `$CARGO_HOME/config.toml`.

## Is it set up?

A repository needs nothing of its own: `mmrc setup` pointed cargo at mmrc for every
project on the machine (`build.rustc-wrapper` in `$CARGO_HOME/config.toml`).

    mmrc doctor                 checks the setup, this project and the peers; says what to fix
    mmrc status                 the daemon, its compile slots, the builds running, the peers

Run `mmrc doctor` from the project: its lines are tagged `ok`, `warn` or `FAIL` (then exit 1).

A build goes through mmrc unless one of these says otherwise; `mmrc doctor` names it:

- the project's own `.cargo/config.toml` sets another `build.rustc-wrapper` (sccache, say);
- `RUSTC_WRAPPER` names another tool, or is empty while `RUSTC` is set too (empty alone still
  goes through mmrc's `build.rustc`);
- `MMRC_DISABLE=1` is set: the one way to bypass mmrc on purpose;
- mmrc was never set up on this machine (setting it up is the user's call: `mmrc setup`).

Tell the user what `mmrc doctor` says; don't change these yourself.

Plain `cargo` works best as mmrc's cargo shim, `~/.mmrc/bin/cargo` (`cargo.exe` on Windows),
which setup puts first on `PATH`. With another `cargo` first (`command -v cargo` shows which),
compiles still go through mmrc; test binaries, rustdoc and other platforms' commands don't.

## Building

Build as always: `cargo build`, `cargo test`, `cargo check`, `cargo clippy`, `cargo doc`,
in any number of checkouts and worktrees.

- **Outputs** are where cargo always puts them: `target/` (or `CARGO_TARGET_DIR`).
  - After `mmrc setup --build-dir`, cargo's intermediate files (`deps/` with the test
    binaries, `build/` with build scripts' `OUT_DIR`) live in mmrc's storage folder instead;
    what `cargo build` makes is still in `target/<profile>/`. Cargo prints each test binary's
    path as it runs it, and `--message-format=json` gives every artifact's path.
  - While another cargo builds the checkout, `check`, `clippy`, `test`, `bench`, `run` and
    `nextest run` take a free pooled dir instead of waiting (`[cargo] when_busy`); `build`
    and `doc` wait. With `[cargo] pool = true`, plain `cargo` always builds in a pooled dir.
- **Parallelism:** cargo's `jobs` comes from `cargo-jobs.toml` in mmrc's state dir, included
  from `$CARGO_HOME/config.toml` (cargo 1.94 or newer reads it). The daemon keeps it at the
  compile slots of this machine and its peers and a few more (fewer while several builds run),
  so it may exceed this machine's cores; mmrc queues what doesn't fit. A lower `-j` only makes a build slower.
- **Development builds are fast** where `mmrc dev` says so (setup turns it on): threads on free
  cores, your own crates at `opt-level=0` (1 where their tests run long), debug info for backtraces. Release builds never change.
  Put nothing in a project for it: no profile setting, `RUSTFLAGS`, nightly or `-Z` option. A
  crate too slow in tests: a level in `[profile.dev.package.<crate>]` stays in force. One build:
  `MMRC_DEV="fast debug=full"` (variables in a debugger). Measure speed in release builds only.
- **Your own crates are cached too** (setup's `incremental = false`). With `cache-first`
  (`mmrc incremental`), a unit the cache misses compiles here incrementally, uncached.
- **Tests** run through `mmrc run`, the runner the shim and `mmrc cargo` add: a test binary
  waits for a slot and gets `RUST_TEST_THREADS` = the threads it was given, unless you set it
  or pass `--test-threads`. `cargo run` programs start at once; a project's own runner is
  kept. **Build scripts** wait for a slot too, with `NUM_JOBS` set the same way.
- **Full machine:** `cargo check`, `clippy` and, with `mmrc offload tests`, tests may run on an idle
  one (`mmrc: on MACHINE: no slot is free here`); `./target` isn't updated. What fails there runs
  here again: the last run counts. To keep one here: `MMRC_OFFLOAD=off`.
- **Other platforms:** name the target and nothing else: `cargo test --target
  x86_64-unknown-linux-gnu` (`build`, `test`, `run`, `bench`, `nextest run`, `check`, `clippy`). It runs on the
  farm's machine of that platform (`mmrc: on MACHINE`), on a copy of the checkout without what
  git ignores; output, exit code and built files come back here. With no such machine it is
  cross-compiled here; tests nothing can run are `NOT RUN`, exit 101. Tool missing? `mmrc install`.
- **`mmrc cargo <args>`** runs cargo in a warm target dir leased from a pool for this
  checkout. Use it when several agents build the same checkout at once: none then waits on
  cargo's `Blocking waiting for file lock on build directory`. Its outputs are in the leased
  dir, not `./target`: run them through `mmrc cargo run` / `mmrc cargo test`, or read their
  paths from `--message-format=json`. `mmrc cargo --pool-status` lists the dirs. `--target-dir`
  skips the pool; a target dir set elsewhere is used while free, by `build` and `doc` always.

## Planning builds

- **The first build is the slow one.** Every compile is cached by its sources, flags,
  dependencies and toolchain. After that, any checkout, worktree or target dir on the
  machine or its farm builds from the cache. A fresh worktree costs little; don't keep or
  copy target dirs to save time. Crates whose output names their own path
  (`env!("CARGO_MANIFEST_DIR")`) are the exception: they build once per checkout.
- **One target dir per worktree** (cargo's default `target/`). A `CARGO_TARGET_DIR` shared
  by worktrees makes their builds wait on cargo's lock and redo each other's work.
- **Keep flags the same across commands.** A different `RUSTFLAGS`, feature set, profile, target or
  toolchain is a different compile of every unit it touches. `check`, `build`, `clippy` and `test`
  are separate compiles of a crate.
- **One command over many.** `cargo test --workspace` schedules the whole graph at once. To check
  one crate, `-p` is right.
- **Builds in parallel share work.** Two builds of the same crates compile each unit once; the
  second waits for the first's result (`waiting ... for an identical compile`).
- **Look before starting more builds:** `mmrc status --json` gives `slots_total`, `slots_in_use`,
  `waiting` (compiles queued), `builds` and `peers`.
- **Choosing machines** is the user's call: placement rules (`mmrc send [--json]` shows them),
  or `MMRC_SEND_TO` and `MMRC_LOCAL_COMPILES` for one build. A build waiting for a machine a
  rule chose says so: report that, never override it.

## Notices

While a compile waits more than 5 s, cargo's stderr shows a line starting with `mmrc:`, then at
most one every 30 s per build and kind of wait. Each names a crate and how many more of the build
wait for the same (`serde and 6 more`), how long it has waited and what to do: usually nothing.

| The line says | Meaning | What to do |
|---|---|---|
| `waiting N s for an identical compile led by DIR` (or `on PEER`, or `that the daemon before the restart still runs`) | another build compiles the same unit | nothing; don't cancel it |
| `leader made no progress for N s` | that build seems stuck | nothing; a waiting build takes the compile over when the line says; if it says the leader stays and nothing moves, the compile itself hangs, as it would under plain cargo |
| `queued N s for a compile slot, K of M`, `waiting for memory` | the machine is busy, or memory is short | nothing; don't start more builds in parallel |
| `waiting N s on STEP` | dependencies are being fetched | nothing |
| `waiting N s for a free target dir` | other `mmrc cargo` runs of this checkout use every pooled target dir | nothing; don't start more in parallel |
| `compiling on PEER` | another machine compiles this unit | nothing |
| `waiting N s for PEER to take it (local_compiles ...)` | the build was told to compile elsewhere (`MMRC_LOCAL_COMPILES`) | nothing; it compiles here if no chosen peer can |
| `compiles wait for MACHINE, which ..., as a placement rule says`, `waiting N s for MACHINE (...), as a placement rule says` | the user's placement rule sends this build's compiles to MACHINE, which can't take them now | tell the user the line; don't override it. The user's way out: `mmrc send release` (compile the waiting builds here) or `mmrc send auto` (turn the rule off; a folder's rule: with `--dir <path>`) |
| `send_to names no peer ...`, `no chosen peer is connected`, `MMRC_LOCAL_COMPILES=... is not "all" or a count` | the build's placement settings can't be followed as given; it compiles here | nothing for this build; mention it to the user if they set those variables |
| `PEER unavailable ...`, `PEER could not compile it ...`, `PEER's result was not used ...`, `did not finish it`, `was not shared` | this build compiles it here | nothing |
| `the daemon is restarting` | mmrc is upgrading or restarting | nothing; the build reconnects |
| `unmanaged mode (...)`, `still queued ... past the queue limit`, `stopped waiting ...` | the compile runs without the daemon: uncached, at most one per core at once | nothing; if it repeats, `mmrc doctor` says why |
| `no TARGET machine in the farm ...`, `nothing here links for TARGET: ... would` | nothing of that platform is connected; the line says what happens instead, or what to install | tell the user; `mmrc doctor` lists each platform |
| `disk low`, `waiting N s for disk space` | the drive is nearly full: nothing new is cached, or few compiles run at once | nothing; mmrc frees space. Don't start more builds |
| `the storage folder DIR is missing`, `the drive of the storage folder DIR has not answered for N s` | mmrc's storage drive is unplugged or hangs (on macOS maybe an open dialog about files on a drive, another app's too); builds run uncached | nothing for this build; tell the user, only they can answer the dialog |
| `cargo's rustc-wrapper is ...`, `copied between drives` | the setup changed, or could be faster | nothing for this build; mention it to the user |
| any other `mmrc:` line (fetching, pool, overlay, config error) | a step mmrc takes, or a fallback; the build goes on | nothing; if the build fails, see Troubleshooting |

A closing line follows when the wait ends, e.g. `got a compile slot after 40 s`.

## Rules

- Don't cancel or kill a build that is waiting for an identical compile. It finishes as soon
  as the other build does, and starting over only waits longer.
- Don't run `cargo clean`, delete `target/`, or change `CARGO_TARGET_DIR` to work around
  mmrc. mmrc's cache is not in `target/`; the next build only has to restore every unit and
  run every build script again.
- Never clear `RUSTC_WRAPPER`, set `RUSTC` or `MMRC_DISABLE` (the one way to bypass mmrc, the
  user's call), or edit mmrc's config or the keys setup wrote to `$CARGO_HOME/config.toml`.
- Don't run `mmrc clean` (it empties the cache for every build), `stop`, `daemon`, `service`,
  `setup`, `uninstall` or `menubar`: they change the machine for everyone. Reading is fine:
  `status`, `doctor`, `config`, `stats`.
- On a mmrc error, run `mmrc doctor` and show its output to the user.
- Don't run farm actions (`mmrc farm <action>`, or their keys in `mmrc top`), change placement
  rules (`mmrc send ...`), whose builds go first (`mmrc priority ...`) or the machine's modes
  (`mmrc dev ...`, `mmrc incremental ...`, `mmrc offload ...`) unless the user asks for that one,
  and never add `--yes` on your own. Looking is fine: `mmrc farm status --json`, `mmrc send`.

## Checking a build

    mmrc status --here [--json]     this checkout's builds now, its fallbacks today

Run it from the checkout or worktree. It lists the units running, queued or waiting for
another build, how long the oldest has waited and what to do. The JSON has `builds` (each:
`dir`, `target_dir`, `running`, `queued`, `following` as [crate, leader's dir], `remote` as
[crate, peer], `waiting` as [crate, machines], `oldest_wait_secs`, `kept` as [crate, why it was
not sent]), `fallbacks_today` and `fallback_reasons` (compiles run without the daemon today),
`janitor` (target dirs reclaimed lately) and `daemon_error`.

## Troubleshooting

| You see | Do |
|---|---|
| `mmrc: command not found` | run `~/.mmrc/bin/mmrc`, or the path in cargo's `build.rustc-wrapper` |
| no `mmrc:` lines and `mmrc status` shows no builds while yours runs | `mmrc doctor`: the build bypasses mmrc (see "Is it set up?"); tell the user |
| a note "N rustc processes ran outside mmrc in <dir> (<cause>)" | the cause names what that cargo ran with: an empty `RUSTC_WRAPPER` with `RUSTC` set, or an empty one under `cargo clippy` (its own crates always run outside mmrc then): build without them; `MMRC_DISABLE=1` is the one way to bypass mmrc |
| `mmrc status`: daemon not reachable | nothing; a build starts it. If builds then say `unmanaged mode`, show `mmrc doctor` to the user |
| a build seems stuck | `mmrc status --here`: it says what each unit waits for |
| `Blocking waiting for file lock on build directory` | another cargo in this checkout holds its target dir: wait, or use `mmrc cargo` for parallel builds |
| `Blocking waiting for file lock on package cache` | another cargo is fetching; wait |
| a cargo sits for minutes with no CPU and no child processes, before any compile | a rare cargo lock hang, outside mmrc: interrupt it and run it again |
| every build recompiles everything | the commands differ in `RUSTFLAGS`, features, profile, target or toolchain; keep them the same |
| a target dir or an old build's files are gone | mmrc reclaims target dirs it built in once idle 30 days, an hour after their worktree is deleted, or idle a day (on a nearly full drive an hour) when the disk is low, and outputs a newer build replaced at once; over the storage folder's budget, idle build dirs go sooner; `mmrc status --here` lists reclaims. Build again: it comes from the cache |
| a compile error only through mmrc, or a result that looks stale | show `mmrc doctor` and the error to the user; they can compare with `MMRC_DISABLE=1` and list the crate in `local_only` |
| debugger or panic paths read `/mmrc-src/...` or `/mmrc-target/...` | they stand for the checkout and the target dir: lldb `settings set target.source-map /mmrc-src <checkout>`, gdb `set substitute-path /mmrc-src <checkout>` |
| Rust from Homebrew/nix/distro: a problem says "<machine> builds with ..., which other machines can't install" | nothing for the build (it compiles here); tell the user the fix it names (`mmrc setup` on that machine for Homebrew rust) |
| a peer is `unavailable`, `lost` or needs a PIN | nothing for the build (it compiles here); `mmrc farm status --json` shows why; fixing it is the user's |
| a Thunderbolt or USB4 cable is plugged in but the peer's link is not `direct` | nothing for the build; show `mmrc doctor` (both machines) to the user: it says what the direct interface lacks |
| anything else | `mmrc doctor`; `mmrc farm log local --lines 200` shows the daemon's log (files in `<dir>/logs/`, `mmrc config` shows `dir`) |

## Environment

Set by the user; don't set them yourself unless the user asks:

    MMRC_DISABLE=1                 plain rustc, nothing cached or limited: the one bypass
    MMRC_NOTICES=0                 no `mmrc:` lines for this command
    MMRC_SEND_TO=<names>           this build's compiles go only to these peers (comma-separated)
    MMRC_LOCAL_COMPILES=<N|all>    at most N compiles here when a chosen peer could take them
    MMRC_INCREMENTAL=<mode>        this build's mode for workspace crates: cache-first or off
    MMRC_DIR, MMRC_CONFIG, MMRC_SOCKET   another state dir, config file or socket
    MMRC_AUTOSTART=0               a build never starts a daemon on demand

## Commands for agents

    mmrc help <command>             one command's usage
    mmrc doctor                     what is wrong and how to fix it
    mmrc status [--json]            this machine: slots, queue, builds, store, peers
    mmrc config [--json]            paths and the effective configuration
    mmrc farm status [--json]       every machine of the farm, its jobs and problems
    mmrc cargo <args>               cargo in a pooled target dir for this checkout
