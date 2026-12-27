# mmrc user manual

This manual describes each command and what it prints, the menu bar item and tray icon, and
how mmrc decides where each compile runs. The [README](../README.md) covers installing,
setting up and the common tasks; [agents.md](agents.md) is the guide for coding agents.

The examples come from a farm of two machines, `laptop` and `desktop`, building a small
workspace in `~/src/app`.

## Contents

- [How mmrc works](#how-mmrc-works)
- [Commands](#commands):
  [status](#mmrc-status), [status --here](#mmrc-status---here), [doctor](#mmrc-doctor),
  [top](#mmrc-top), [farm](#mmrc-farm), [send](#mmrc-send),
  [priority](#mmrc-priority), [dev](#mmrc-dev), [incremental](#mmrc-incremental),
  [offload](#mmrc-offload),
  [cargo](#mmrc-cargo), [clean](#mmrc-clean),
  [config](#mmrc-config), [stats](#mmrc-stats), [metrics](#mmrc-metrics),
  [service](#mmrc-service), [setup](#mmrc-setup), [install](#mmrc-install),
  [uninstall](#mmrc-uninstall),
  [daemon and stop](#mmrc-daemon-and-mmrc-stop), [menubar](#mmrc-menubar),
  [run and build-script](#mmrc-run-and-mmrc-build-script)
- [Notices on cargo's stderr](#notices-on-cargos-stderr)
- [The menu bar item](#the-menu-bar-item): [the icon](#the-icon), [the menu](#the-menu),
  [Compile On](#compile-on), [problems and their fixes](#problems-and-their-fixes),
  [Windows and Linux](#the-tray-icon-on-windows-and-linux)
- [How placement decides](#how-placement-decides):
  [why a unit stays here](#why-a-unit-stays-here),
  [builds for other platforms](#builds-for-other-platforms), [mixed farms](#mixed-farms),
  [the linking rule](#the-linking-rule), [what a peer gets](#what-a-peer-gets)
- [Sharing across checkouts](#sharing-across-checkouts)
- [Plain cargo, the shim and the pool](#plain-cargo-the-shim-and-the-pool)
- [Storage in depth](#storage-in-depth), [encryption at rest](#encryption-at-rest)
- [The farm in depth](#the-farm-in-depth): [discovery](#discovery),
  [time saved](#time-saved)
- [The service and logs](#the-service-and-logs)

# How mmrc works

cargo runs mmrc instead of rustc (`build.rustc-wrapper`). For each compile, mmrc's wrapper
asks the daemon on this machine, which:

1. computes the unit's key from everything rustc will read: sources, dependencies, flags,
   environment and toolchain;
2. looks for the result in this machine's store, then with the peer that owns the unit
   (each unit has one owner among the connected machines), and restores it as a copy-on-write
   clone into the target dir;
3. on a miss, joins the same compile if one is running for another build, here or on a peer;
4. otherwise places the compile: on this machine when a slot is free, on a peer when it
   finishes sooner there ([how placement decides](#how-placement-decides)). The result is
   stored and shared.

If the daemon is missing, restarting or confused, the wrapper runs rustc itself (unmanaged:
uncached, at most one per core) and the build carries on. The wrappers count those compiles
through files in the state dir: while it can't be written, they run as plain cargo runs them,
without that limit.

# Commands

`mmrc help <command>` and `mmrc <command> --help` print a command's usage without running
it. Commands that only look are safe anywhere. `setup`, `uninstall`, `install`, the
[actions on a machine](#acting-on-a-machine) and `mmrc farm remove`, `restore`, `leave` and
`token revoke` ask first, and without a terminal do nothing unless given `--yes`. The others
act at once: `clean`, `stop`, `send`, `priority`, `dev`, `incremental`, `offload`, `service` and
the rest of `mmrc farm`.

## `mmrc status`

This machine's daemon: slots, queue, builds, storage, rules and peers.

```
$ mmrc status
daemon     running on ~/Library/Caches/mmrc/daemon.sock (pid 7261, 1.1.0)
slots      6 of 8 in use
in flight  7 compile(s)
build      ~/src/app (target ~/src/app/target): 6 running, 1 queued, 0 following, 1 remote; longest wait 4 s
           gen: not sent: here 2.0 s + wait 1.0 s + slack 0.0 s vs desktop 6.5 s
store      2.6 GiB
scripts    12 restored, 4 ran, 2 verified
storage    cache 38 of 102 GiB (auto), 412 GiB free; tidied 23.4 GiB this week (3 dirs, 1,204 units)
rule       this machine: desktop only until 17:31
peer       desktop: connected, lends 3 of 16 slots, 9 free, 18 cores, toolchain ready, linking same, running 1, 41 compiled, 1 fell back, sent 5.0 MiB (12.1 MiB plain), received 173.0 MiB (461.6 MiB plain)
           desktop: asks for its outputs at zstd 6
           desktop: local network, a job costs 0.11 s
saved      saved today 44m · lifetime 239 days
```

- **slots**: compile slots in use, of `cores`. Build scripts, test binaries and rustdoc take
  slots too, and so do compiles that run outside mmrc: `14 of 16 in use (12 outside mmrc)`.
- **build**: each cargo run now, with its units running here, queued, following an
  identical compile, and compiling on a peer. Under it, why queued units were not sent to a
  peer ([why a unit stays here](#why-a-unit-stays-here)).
- **storage**: the stores' size against what they may hold, free space, and what the tidy pass
  freed this week. A store may hold its budget (`auto`, `set`, or what the `storage budget`
  leaves it) and the blocks target dirs share with it, which take no more room. With a storage
  folder, its budget:
  `budget 412/466 GiB (50% of drive): store 94 GiB, pools 91 GiB, build 227 GiB in 44 workspaces`,
  with `, 15% kept free` in the brackets when the free-space reserve is what holds it down, and
  `, 60 GiB in 12 target dirs elsewhere` at the end for those outside the folder.
- **rule** and **waiting**: a [placement rule](#mmrc-send) in force, and units waiting for a
  machine it chose.
- **peer**: each member: whether it is connected, how many of its slots it lends to others now
  and how many more it could (`none free` where its own work fills them, though it lends none),
  whether its toolchain is ready for this machine's units, whether it links the same way, what it compiled for this machine,
  what fell back, the bytes moved (on the wire, and before compression), the link it is
  reached over, and what a job there costs.
- **saved**: compile time this machine did not spend ([time saved](#time-saved)).

Lines appear only when they have something to say: a config error, what is wrong on this
machine now (`problem    1.2G free on the storage drive; free space, …`), a service that is not
installed, VPNs, problems of the farm, a store being converted for encryption. `--json`
prints everything as JSON. In it, each of `problems` (this machine's, as in `mmrc top`) and
`farm_problems` is `{"code", "text", "fix"}` (a stable code, the line `status` prints, and the
fix in a few words), and each of `farm_notes` is
one object named by its kind: `{"new_network": {"id", "label", "machines"}}` (shown to admins
only), `{"other_farm": {"machines"}}` or `{"private_join": {"member", "label", "network"}}`.

## `mmrc status --here`

The builds of the checkout you are in, unit by unit, with what to do:

```
$ mmrc status --here
build      ~/src/app (target ~/src/app/target)
  running  app: nothing to do
  queued   core_lib, gen (longest wait 42 s): nothing to do; they will proceed — avoid starting more builds in parallel
  follows  macros: an identical compile led by ~/src/app-2; nothing to do; don't cancel it
  waiting  big_dep for office-mac only, as placement says: nothing to do; `mmrc send release` compiles waiting units here
  remote   baker compiling on desktop: nothing to do
fallbacks  3 compile(s) here ran without the daemon today (no_daemon 3): nothing to do; mmrc retries the daemon on every compile; `mmrc doctor` says why
janitor    reclaimed ~/src/old/target (3.0 GiB, idle 14 days), 2 h ago
```

`--json` gives `here` (the directory), `builds` (each with `dir`, `target_dir`, `running`, `queued`, `following`,
`remote`, `waiting`, `oldest_wait_secs`, `kept`), `fallbacks_today`, `fallback_reasons`,
`janitor` and `daemon_error` (why the daemon did not answer, else `null`).

## `mmrc doctor`

Checks the setup, the project you run it in and the peers, one line each, tagged `ok`, `warn`
or `FAIL`, with a fix for each problem. It exits 1 on a `FAIL` line.

```
$ mmrc doctor
ok    config: ok
ok    state dir: ~/Library/Caches/mmrc writable
ok    daemon: running on ~/Library/Caches/mmrc/daemon.sock (8 slots, 0 in use)
ok    storage: cache 38 of 102 GiB (auto), 412 GiB free; tidied 23.4 GiB this week (3 dirs, 1,204 units)
warn  first runs: macOS checks each new program the first time it runs: 60 ms here, about 2 s for a `cargo test` with 34 test binaries. To skip the check, open System Settings > Privacy & Security > Developer Tools and switch on your terminal app (and the app your agents run in); mmrc never changes this itself.
ok    rustc: 1.100.1 (aarch64-apple-darwin), fingerprint 405b0925b4b29e20, from rustup 1.100.1-aarch64-apple-darwin
      vpn: none
ok    peer desktop: link: up (192.0.2.20:47811)
ok    peer desktop: welcome: mmrc 1.1.0 (peer protocol 2), 18 cores, 16 serve slots
ok    peer desktop: toolchain: ready
ok    peer desktop: linking: same
ok    peer desktop: takes every compile (the same host)
ok    platform: x86_64-unknown-linux-gnu: on buildbox
ok    platform: aarch64-unknown-linux-gnu: cross-compiled here with cargo-zigbuild, not run
      platform: x86_64-pc-windows-msvc: nothing here links for it: `mmrc install cargo-xwin` adds what does
      tools: missing cargo-xwin: `mmrc install` adds them
      incremental: off here (the default): workspace crates build without incremental and every unit is cached and shared; `mmrc incremental cache-first` gives fast edits and keeps the cache
      dev: off here (the default): development builds are compiled as cargo asks; `mmrc dev fast` makes them compile faster
      target dir: ~/src/app/target
ok    store: ~/Library/Caches/mmrc/store (same device as the target dir)
ok    clone: copy-on-write clones work in ~/Library/Caches/mmrc/store
ok    RUSTC_WRAPPER: mmrc ("~/.cargo/bin/mmrc" from ~/.cargo/config.toml)
ok    build.rustc: mmrc's rustc link (~/.mmrc/libexec/rustc from ~/.cargo/config.toml): a cargo with an empty RUSTC_WRAPPER still compiles through mmrc
ok    runner: test binaries and rustdoc admitted (mmrc adds the runner and rustdoc per invocation)
ok    cargo: plain cargo runs through mmrc's shim (~/.mmrc/bin/cargo); apps started from the GUI don't read login profiles
ok    feature variants: none (each package was built with one feature set)
```

What it checks:

- **This machine:** the config, the state dir, the daemon and its service, storage, the
  rustc on `PATH`, VPNs, the kernel limits (macOS) and firewall rules (Windows).
- **Each peer:** its link and how it is reached, its version, whether its toolchain is ready,
  whether it links the same way, what it takes of this machine's work and why
  ([mixed farms](#mixed-farms)), and direct cables (an interface down or without an address,
  a missing Linux driver, an MTU of 1500).
- **Each common platform:** where a command for it goes
  ([builds for other platforms](#builds-for-other-platforms)), or what would build for it here.
- **This project:** its target dir, the store it uses and whether clones work there, the
  rustc wrapper and `build.rustc` in effect, the test runner, which `cargo` runs.
- **Hints:** the top reason compiles ran uncached, incremental compiles cargo made, restores
  that are copies between drives, a different mmrc talking to the daemon, and packages built
  with several feature sets at one version (worst first, with a pointer to
  [`cargo hakari`](https://docs.rs/cargo-hakari) to unify them).

## `mmrc top`

A live view of every machine of the farm, up to 50.

![mmrc top](images/top.png)

From the top:

- **The first line** answers "is it fine, and how busy": this machine's name, then `● ok`, or what
  is wrong (`✕ 1 offline`, `▲ 2 problems`, `◌ 1 lost`), then the farm's compile slots in use, the
  compiles queued, the builds, today's cache hits and the time saved. A placement rule in force
  stands there too. At the right it says when the figures are not fresh: `◌ data 30s old`, `PAUSED`,
  or `✕ daemon not answering` (the last figures stay).
- **Machines:** one row each. The symbol is its health: `●` ok, `◐` serving or sending
  switched off, `▲` a problem, `↑` an older mmrc, `◌` lost or still starting, `↻`
  upgrading, `✕` offline or an upgrade failed (`↑` in its detail as `newer mmrc`: this machine is
  the one to upgrade). Then its state in words, its OS and CPU, compile SLOTS busy of all (`3/12`;
  compiles outside mmrc count as busy), compiles QUEUED there, CPU use (`█` mmrc's compiles, `▒` other programs), GPU use (all programs; `—` where the machine has none or can't say), memory, today's cache HIT rate,
  its NET interface (`Wi-Fi`, `1 GbE`, `10 GbE`, `cable`, `USB 1 GbE`, `vpn` when
  all its peers are reached over one; for a peer the slower end), the LINK from this machine (`direct`, `local`, `vpn`, `routed`), PING (a round trip to it from here: the median of the last 10 seconds', yellow from 200 ms), DISK free on the store's
  drive, CACHE size (`2.4G+` while it is still being counted after a start; the cache works
  meanwhile) and VER. As the terminal narrows, the least important columns go first.
  A CPU full of compiles is as it should be; it turns yellow when other programs keep over half
  of it busy, since compiles there are slow for that.
- **Problems:** what is wrong now on any machine, each with its fix, the ones that stop a
  machine's work (`✕`) first. Each is checked again every few seconds and goes by itself once
  fixed. With no problem there is no such section.
- **The selected machine's builds and jobs.** The title counts the compiles running there, sent out
  (`remote`) and queued, and says what holds the queue: `all 10 slots busy`, or
  `6/10 slots, waiting for memory`. Then its builds, one checkout's together, each with its
  build dir and progress: `~64%  ~2m left` once earlier builds of the same command agree (both are
  guesses from the units they compiled; `nearly` from 95%), the units done before that, or
  `waits for another cargo` while that one builds in the same dir. Then each job, oldest first:
  `running`, `queued 3 of 25`, `waiting for memory`, `following` another build's compile of the same
  thing, `remote <peer>`, or `served` for another machine. A job that ended stays
  five seconds with its outcome: `✓ done`, `✓ cache hit`, `✓ done on desktop`, `✓ shared`,
  `↩ fell back`, `✕ failed`, `· cancelled`. A name without a machine (`webapp`) is a folder on the
  selected machine; another machine's has its name (`desktop:service`).
- **The line above the keys:** what each of the selected machine's links moved and how many compiles
  went over it, and the jobs it took for others today. An answer, a question or an error takes its
  place for a moment.

Colour marks only what needs a look, and always beside a symbol or a word: with `NO_COLOR` nothing
is lost.

Keys (the last line shows the ones that do something now; `?` shows them all, and on its second page
what the words mean):

| Key | |
|---|---|
| `↑` `↓` `j` `k` | select a machine (Home, End jump); a click does too, and a second click opens its detail |
| wheel, PgUp, PgDn | scroll its builds and jobs (or the detail, log or help shown); over a machine table that does not fit, the wheel scrolls that. Hold Shift, or Option in some Mac terminals, to select text with the mouse |
| Enter, `→` | its detail: problems, slots, why units are not sent, CPU, memory and the last 10 minutes; then cache, time saved, links and what they moved, what a job there costs, switches and who set them, version, platform, toolchains |
| `←`, Esc | back to its jobs |
| `/` | filter by name, state, label or arch |
| `o`, `g` | sort by name, CPU, queued or problems (the order by CPU or queued is taken anew every 10 seconds, so rows hold still); group by label |
| `p`, space | pause or resume the updates |
| `l`, `d` | its log, its doctor report (`w` wraps long lines) |
| `s`, `x` | serve other machines' jobs on or off, send its own work out on or off (off asks first) |
| Tab, `c` | pick one of the jobs it serves for another machine, cancel it (asks first) |
| `t`, `r` | run a tidy pass now, reload its config |
| `R`, `C` | restart its daemon, clear its cache (both ask first) |
| `u` | upgrade its mmrc to this machine's (asks first) |
| `i` | install what a machine [is missing](#missing-on-another-machine) for your commands (asks first) |
| `q`, Ctrl-C | quit (Ctrl-Z suspends it, `fg` brings it back) |

Rows relayed by another machine (dimmed) and machines that connect to you are view-only. An
admin may act on a member it has its own session to, unless that machine says
`remote_admin = false`. Only machine names and checkout folder names cross machines, never
full paths. `mmrc top --json` prints one JSON snapshot a second, one a line, for scripts:
`{"me", "totals", "machines"}` as `mmrc farm status --json` gives it, or `{"error": "…"}` while the
daemon does not answer.

## `mmrc farm`

`mmrc farm help` lists every farm command. `<machine>` is a name from `mmrc farm status`;
`local` is this machine.

### Looking

```
$ mmrc farm status
mmrc top   2 machines  3/14 slots  1 build  hit 60%  saved today 44m · lifetime 239 days
MACHINE  STATE  ARCH         NET    PING    CPU mmrc/other  GPU  SLOTS  QUEUE  MEM  DISK  CACHE  VER
desktop  up     arm64 macOS  Wi-Fi  4.0 ms   12%/68%        3%   3/6    0      68%  412G  2.4G   1.1.0
laptop   up     arm64 macOS  Wi-Fi  —         0%/63%        21%  0/8    0      72%  212G  41G    1.1.0
  desktop  1.1.0  aarch64-apple-darwin  toolchains: 1.100.1 rustup  targets: aarch64-apple-darwin, x86_64-unknown-linux-gnu
  laptop  1.1.0  aarch64-apple-darwin  toolchains: 1.100.1 rustup  targets: aarch64-apple-darwin, wasm32-unknown-unknown

$ mmrc farm members
desktop (9bbe90)  admin  code, added by laptop  key 9bbe9041d7a2c36e
laptop (bf8c04)  admin  founder  key bf8c0477e15b90ad  (this machine)

$ mmrc farm details desktop
jobs:
  none
usage today (by machine):
  laptop  received 2 jobs (0s busy)  sent 0 jobs  0B out / 0B in
peers:
  laptop  connected  load 340ms ago  drops 0  compiles 0  fallbacks 0  sent 0B  received 0B

$ mmrc farm networks
ba5a3609d056  en0 (gateway 2e:67:…) 192.168.1.0/24  undecided
```

`mmrc farm log <machine> [--lines N]` prints the end of a machine's daemon log (50 lines),
and `mmrc farm doctor <machine>` its doctor report: another machine gives them only to an admin.
`mmrc farm tokens` lists the join tokens.
Each machine is shown by its name and a short fingerprint of its key, `desktop (9bbe90)`;
`mmrc farm members` also shows 16 digits of it, to compare with the key of a farm that offers to
take a machine. `mmrc farm` commands take either.

### Acting on a machine

| Command | What it does |
|---|---|
| `mmrc farm serve <machine> on\|off` | take compiles from other machines, or not; its running ones finish (persists) |
| `mmrc farm send <machine> on\|off` | send its own compiles to other machines, or keep them there (persists) |
| `mmrc farm dev <machine>\|all fast [<setting>=<value>…]\|on\|off` | the [fast mode](#mmrc-dev) of its development builds, or of every machine's (persists) |
| `mmrc farm cancel <machine> <job-id>` | end a job it serves for another machine (ids in `details`); that machine compiles it itself |
| `mmrc farm slots <machine> [--cores N] [--serve-slots N]` | edit its config (backed up) and reload |
| `mmrc farm peer <machine> <peer> on\|off` | let it use one of its peers, or not |
| `mmrc farm reload <machine>` | reload its config |
| `mmrc farm tidy <machine>` | run its tidy pass now |
| `mmrc farm install <machine> [<name>…]` | install the [tools it is missing](#mmrc-install) that need no root, or [those named](#missing-on-another-machine); `--skip`: it goes without them |
| `mmrc farm clear-cache <machine>` | empty its store, also while builds run there (they go on), and say what was freed |
| `mmrc farm restart <machine>` | restart its daemon: a new one takes over at once |
| `mmrc farm upgrade <machine>` | bring it to this machine's mmrc ([upgrades](#the-farm-in-depth)) |

Each asks first, takes `--yes`, and is logged on the target machine with the machine that
asked. A machine that only watches (an operator's laptop) turns sending off
(`mmrc farm send local off`): sessions, summaries and actions work, and no compile leaves it.

### Membership

```
$ mmrc farm invite
join code 825857 (one use, open 10 minutes)
on the other machine: mmrc farm join 825857 --at 192.0.2.10:47811
(or --at [2001:db8::10]:47811, or --at 100.64.0.10:47811)

$ mmrc farm join 825857 --at 192.0.2.10:47811
joined the farm through laptop (bf8c04): 2 machine(s) in it

$ mmrc farm token create --expires 30d
mmrc-token-1187047b…@192.0.2.10:47811,[2001:db8::10]:47811
(shown once; this machine admits with it: on a new machine, mmrc setup --join-token <token>, or MMRC_JOIN_TOKEN=<token> mmrc setup --yes)
```

| Command | |
|---|---|
| `mmrc farm join <code> [--at <host:port>]` | join with a code; `--at` where the inviting machine is, when it is not on this network |
| `mmrc farm join --token <token> [--at <host:port>]` | join with a token |
| `mmrc farm join [--farm <id>]` | join the farm of this private network, as a worker |
| `mmrc farm token create [--ephemeral] [--expires 30d]`, `token revoke <id>` | tokens for CI and other machines |
| `mmrc farm network private\|not-private [--id <id>]` | mark the network this machine is on (or the one `--id` names, from `networks`) |
| `mmrc farm ack` | accept the machines that joined on a private network |
| `mmrc farm remove\|restore <machine>` | take a machine out of the farm, or back in |
| `mmrc farm leave` | take this machine out of the farm: it starts one of its own |
| `mmrc farm add <host:port>` | a member's address, given by hand |
| `mmrc farm pin set\|off`, `pin enter <machine>` | this machine's PIN; prove another machine's |

## `mmrc send`

Placement rules: where this machine's compiles go, for a while or until changed, machine-wide
or for one folder.

```
$ mmrc send desktop --for 2h
compiling on desktop only until 17:31; this machine takes no work from others meanwhile

$ mmrc send
this machine: desktop only, until 17:31 (1h 59m left)
serving: this machine takes no work from others until 17:31 (--keep-serving keeps it serving)
waiting: 1 unit for desktop, which is offline: wake it or check its network
  mmrc send release   compiles the waiting units and the rest of their builds here (the rule stays)
  mmrc send auto      turns the rule off

$ mmrc send release
the waiting unit compiles here now

$ mmrc send auto
compiles go anywhere again

$ mmrc send here --until 18:00 --dir ~/src/app
compiling on This Mac only for ~/src/app until 18:00
```

| Form | |
|---|---|
| `mmrc send <machine>[,<machine>…]` | only on those machines, each by its name or by a label for every machine that has it; this machine takes no work from others meanwhile |
| `… --here` | those machines and this one |
| `mmrc send here` | this machine only: nothing is sent |
| `--for 90m`, `2h`, `1h30m`, `1d` | for that long (a bare number is minutes) |
| `--until 18:00`, `--until 9`, `--until tomorrow` | until that local time (tomorrow: 06:00) |
| `--dir <path>` | only builds whose directory or target dir is under that folder |
| `--keep-serving` | keep taking other machines' work meanwhile |
| `mmrc send auto [--dir <path> \| --all]` | remove the machine's rule, a folder's, or every rule |
| `mmrc send release` | let the units waiting now and the rest of their builds compile here; the rule stays for other builds, and a rule change ends the release |
| `mmrc send [--json]` | what is in force here and for this folder, until when, and what waits; `--json` only shows, so it takes no machine and no command |

Machines are kept by their farm identity, shown by name. A name goes before another machine's
label of the same text. A label (`labels` in a machine's config) stands for the other machines
that have it when the rule is set, not for this one. One that leaves the farm stays in
the rule as "gone", and you are told once when every chosen machine is gone. When a rule
ends, serving resumes and you are told once. The menu's [Compile On](#compile-on) sets the
same rules.

While a unit waits for a chosen machine, the build's stderr says so at once:

```
mmrc: core_lib: compiles wait for desktop, which is offline, as a placement rule says: wake it or check its network; `mmrc send release` compiles the waiting units here, `mmrc send auto` turns the rule off (a folder's rule: with `--dir <path>`)
```

## `mmrc priority`

One folder whose builds go before the others on this machine: a landing check, say, among
many agents' builds.

```
$ mmrc priority ~/src/app-landing --for 2h
builds in /home/you/src/app-landing go first on this machine until 16:40: they take three of every four compile slots that free up

$ mmrc priority
/home/you/src/app-landing goes first, until 16:40

$ mmrc priority off
builds in /home/you/src/app-landing no longer go first
```

- Its compiles, and the tests and build scripts it runs, take **three of every four slots that
  free up**; the fourth goes by the usual turns, so the other builds
  keep moving. While nothing builds there it changes nothing.
- All builds in the folder and the folders in it count together, the compiles with the most
  work after them first. A compile of another build that one of them waits for moves up too.
- Its uploads to other machines go first. Their own queues are not changed: set it there too if
  that machine builds much itself.
- Running compiles are never stopped for it.
- One folder at a time, until changed, or for a while (`--for`, `--until`). `mmrc top` and `mmrc
  farm status` show it. It is yours to set: agents are told to leave it alone.
- `mmrc priority [--json]` shows the folder set; `--json` only shows.

## `mmrc dev`

How development builds (cargo's `debug` dir: the dev and test profiles) compile: `off` (the
default: as cargo asks) or `fast`.

```
$ mmrc dev fast
fast for this machine's builds: development builds have front-end threads on free cores, workspace crates at opt-level 0 or, where tests run long, 1, debug info for backtraces only; release builds are untouched.

$ mmrc dev fast opt-level=1 opt-level.codec=3 --dir ~/src/app
fast opt-level=1 opt-level.codec=3 for builds under ~/src/app: development builds have front-end threads on free cores, workspace crates at opt-level 1, debug info for backtraces only, codec at opt-level 3; release builds are untouched.

$ mmrc dev default --dir ~/src/app
removed the choice for ~/src/app
```

| Setting | Without it | |
|---|---|---|
| `opt-level=<0\|1\|2\|3\|s\|z\|keep>` | measured: `0`, or a level up | the workspace's own crates, but for its proc macros and build scripts, and for a crate the project gives a level of its own |
| `opt-level.<crate>=<the same>` | | one crate, whatever it belongs to |
| `debug=<0\|line-tables-only\|limited\|full\|keep>` | at most `line-tables-only` | the debug info of every crate |
| `threads=<on\|off>` | `on` | rustc's front end on several threads |

A crate named in the project's `[profile.dev.package.<crate>]` keeps the `opt-level` and `debug`
given there: only `opt-level.<crate>` changes it. `keep` leaves what the project's profile says. `CARGO_PROFILE_DEV_OPT_LEVEL` and
`CARGO_PROFILE_DEV_DEBUG` in a build's environment win over the mode's defaults, not over a
setting given here.

**The level is measured.** Without a setting, a package starts at `opt-level=0`. mmrc adds up the CPU
time of its compiles and of the test programs run on this machine. When the tests take over a
minute, and more than twice what the compiles take, the package is tried one level up: at 1, or at
the project's own level if that is higher. After three test runs the two are compared, and the
package stays there if compiles and tests take at least 15% less together. If its own code is not
what is slow, the workspace's crates it links are tried with it. A trial that doesn't pay off is
undone, and repeated after two weeks at the earliest. Only the next compile of a crate has the new
level: nothing is compiled again for it. `mmrc dev` lists the packages that are a level up and what
that saves. Each machine measures for its own builds.

The order: `MMRC_DEV` for one build (`MMRC_DEV="fast opt-level=1"`), then the deepest folder
choice, then this machine's choice. mmrc adds its options after cargo's, where rustc lets them
win; cargo's own record of a unit doesn't change, so switching recompiles a crate when cargo
next compiles it, not at once.

**Threads.** When a compile starts, it gets as many front-end threads as the machine has free
cores, up to eight; each takes its core from the same jobserver as rustc's code generation. The
unit's key names no number, so every machine shares the result. Two compiles with several
threads can differ in the crate's hash, so where a build goes on with a crate's metadata before
the crate is finished on another machine, that machine compiles it with one thread: if the
connection is lost then, this machine writes the same metadata again. Builds that wait for one
another's compile get a threaded one when it is finished. The same holds between a toolchain
with the `rust-src` component and one without: they share results, but their crate hashes differ,
so metadata goes ahead only between machines that both have it or both lack it.

rustc 1.88 or newer gets the threads. A stable rustc takes the option only with
`RUSTC_BOOTSTRAP=1`, which mmrc sets for the compile, with `-Zallow-features=`: a crate that
uses `#![feature(…)]` fails as before, with error E0725 for E0554. A build with `-Z` options of
its own gets no threads. A compiler that crashes with several threads runs again with one.

## `mmrc incremental`

How workspace crates build: `off` (the default: without incremental, every unit cached) or
`cache-first` (looked up in the cache; a miss compiles incrementally and is not stored).

```
$ mmrc incremental
here: off (the default)
  workspace crates build without incremental and every unit is cached and shared
this machine: off (default)

$ mmrc incremental cache-first --dir ~/src/app
cache-first for builds under ~/src/app: each workspace unit is looked up in the cache first; a miss compiles here with incremental on (fast edits) and is not stored.

$ mmrc incremental
here: cache-first (the choice for ~/src/app)
  each workspace unit is looked up in the cache first; a miss compiles here with incremental on (fast edits) and is not stored
this machine: off (default)
~/src/app: cache-first

$ mmrc incremental default --dir ~/src/app
removed the choice for ~/src/app
```

The order: `MMRC_INCREMENTAL` for one build, then the deepest folder choice, then this
machine's choice, then the config's `incremental`. In `cache-first`, mmrc adds
`-C incremental=<profile dir>/incremental` on a miss; cargo's profile keeps
`incremental = false`, so the keys are the same in both modes. A hit leaves the incremental
state as it is; rustc checks it against the sources on the next miss.

## `mmrc offload`

Which whole commands go to an idle machine while this one is full: `checks` (the default),
`tests` or `off`.

```
$ mmrc offload tests --dir ~/src/app
tests for builds under ~/src/app: while compiles wait for a slot here, cargo check, clippy, test and nextest run on an idle machine of the farm.

$ cargo test -p codec
mmrc: on desktop: no slot is free here
   Compiling codec v0.1.0 (~/src/app/codec)
…
test result: ok. 12 passed; 0 failed
```

mmrc sends single compiles to other machines all the time. Build scripts, linking for some
targets and the tests themselves run where the command runs. With `offload` the whole command
moves, so those leave this machine too.

| Choice | What goes |
|---|---|
| `checks` | `cargo check`, `cargo clippy` |
| `tests` | those, `cargo test` and `cargo nextest run` |
| `off` | nothing |

A command goes when compiles wait here and a new one would wait 10 seconds or more, and a
connected machine of the same platform has no queue, a third of its slots free and 2 GB of memory
to spare. One that has a copy of the project comes first, then those with the fastest link. Each machine takes one such command per four slots at a time. The command runs there as
in [builds for other platforms](#builds-for-other-platforms): on a copy of the checkout, with the
same toolchain. All worktrees of a repository share its copies, and so do copies of a project in
plain folders beside each other.

**The result is the one you would get here:**

- A command that fails there runs here too, and its result here counts. Compiler errors are the
  exception: once one was the same on both machines, later ones are taken from there.
- One that fails there and passes here stays off that machine for a day; other machines may still
  take it. After two in a row, all checks or tests of that repository stay off it, for ten minutes
  at first and up to a week. mmrc compares the build tools and libraries of both machines and names
  what is [missing there](#missing-on-another-machine); once that is installed, the commands may go
  there at once.
- A test that changes files of the checkout runs again here, and stays here for 30 days.
- If the other machine is lost, the command runs here. So it does while the drive with mmrc's
  storage hangs: the files to send could not be read.

**These always stay here:** `build`, `run`, `bench` and `doc`; `--fix`, `--no-run`, `--timings` and
`--message-format`; commands started by cargo; one whose arguments name a file of this machine
outside the checkout (`--config-file /tmp/x.toml`); a build with a compiler that is not
rustup's, a rustc wrapper of its own or a manifest that names a path of this machine; sources of
more than 1 GB or 50,000 files; builds with a [placement rule](#compile-on), `MMRC_SEND_TO` or
`MMRC_LOCAL_COMPILES`; test runs with `UPDATE_EXPECT`, `TRYBUILD`, `INSTA_*` or coverage
variables; and tests whose sources name a variable that is set here and is not sent.

Choose `tests` for a project whose tests need nothing of this machine: no database or server on
`localhost`, no device, no files outside the checkout. A test that skips itself when such a thing
is missing would pass there without having tested anything.

Packages the build takes by a path outside its checkout (`path = "../core"`) go along with the
checkout they are in.

Files git ignores go along if a source file names them or their folder in a string
(`"../test-media/a.mov"`), and so does what a link leads to outside the checkout. Hidden files that
git ignores don't, and a project whose sources name an ignored `.env` file keeps its tests here.

`mmrc offload` lists what stays here at the moment and why.

The order: `MMRC_OFFLOAD` for one command, then the deepest folder choice (a worktree also follows
its main checkout's), then this machine's choice.

## `mmrc cargo`

`mmrc cargo <args>` runs cargo in a pooled target dir of the current checkout. It leases a
free one of `pool_size` (8) and holds it until cargo exits, so parallel runs in one checkout
never wait on cargo's target-dir lock and usually find a warm dir. With all of them held for
3 s it takes one more, up to four times `pool_size`, and waits only when those are held too.
Outputs are in the leased dir, not `./target`: use `mmrc cargo run`, `mmrc cargo test`, or
the paths in `--message-format=json`. `mmrc cargo --pool-status` lists
the dirs, busy or free. More in [plain cargo, the shim and the pool](#plain-cargo-the-shim-and-the-pool).
A command for another platform goes to a machine that is one, as with the shim:
[builds for other platforms](#builds-for-other-platforms).

## `mmrc clean`

```
$ mmrc clean
mmrc: cleaned ~/Library/Caches/mmrc/store: freed 3.2 GiB
```

Empties every store of this machine (and the store dirs given as arguments) and removes the
pools of deleted checkouts, except slots a running cargo holds. Every build on
the machine then compiles again and refills the cache. Builds that run meanwhile go on, and what
they store may stay; a file that can't be deleted is told of and holds up nothing else. It asks nothing; it is the user's
command, not an agent's. The tidy pass and the budget keep the cache in bounds without it.

## `mmrc config`

```
$ mmrc config
dir          ~/Library/Caches/mmrc
socket       ~/Library/Caches/mmrc/daemon.sock
config_file  ~/.config/mmrc/config.toml

cores = 8
cache_size_gb = 93 # (auto)
local_only = []
…
```

The paths in use, then the effective configuration with every default filled in (`# (auto)`
marks a value sized from the machine), and the config file's error if it has one. `--json`
prints the same as JSON.

## `mmrc stats`

The daemon's counters as JSON (the last saved ones, `<state dir>/stats.json`, when no daemon
runs): requests, hits, local and remote compiles, `remote_hits` (units fetched from a peer's
store), `remote_waits` (units that waited for a compile on a peer), fallbacks and their
reasons, passthroughs and their reasons, build-script runs restored and verified, bytes sent
and received. `store_errors` counts results that could not be stored, `store_no_room` those not
stored because the drive is short of free space. The counters start at zero with each daemon (a
restart, an upgrade); the [time saved](#time-saved) is kept.

## `mmrc metrics`

The farm as Prometheus text, for node_exporter's textfile collector:

```
$ mmrc metrics
# HELP mmrc_machine_info A machine of the farm (1), with its arch, host triple, version and how it is known.
# TYPE mmrc_machine_info gauge
mmrc_machine_info{machine="laptop",arch="arm64 macOS",triple="aarch64-apple-darwin",version="1.1.0",link="me"} 1
mmrc_machine_info{machine="desktop",arch="arm64 macOS",triple="aarch64-apple-darwin",version="1.1.0",link="peer"} 1
# HELP mmrc_up The machine reports (1), or is lost, down or refused (0).
…
```

Write a temp file and rename it, so the collector never reads half a file:
`mmrc metrics > dir/mmrc.prom.tmp && mv dir/mmrc.prom.tmp dir/mmrc.prom`.

## `mmrc service`

| | |
|---|---|
| `mmrc service install` | run the daemon at login: a launchd agent (macOS), a systemd `--user` socket and service (Linux), a Task Scheduler task (Windows) |
| `mmrc service uninstall` | remove it |
| `mmrc service print` | show the definition without installing it |
| `mmrc service check` | exit 0 if the service is installed from this binary, unchanged and loaded, else 1 |
| `mmrc service refresh` | reinstall an installed service that is not up to date; installs none |

`mmrc setup` installs the service; these are for doing it by hand.

## `mmrc setup`

Sets up this machine. It checks the machine, prints the whole plan and asks once
(`Go ahead? [Y/n]`). It is safe to re-run and never downgrades anything. What it changes is in
the [README](../README.md#what-setup-changes).

| Option | |
|---|---|
| `-y`, `--yes` | apply the plan without showing it and asking first |
| `--ask-each` | ask before each change instead |
| `--dry-run` | print the plan and change nothing |
| `--storage <dir>` | keep mmrc's storage in that folder or drive, moving what is there |
| `--build-dir` | cargo's intermediate files of every workspace in the storage folder too |
| `--join-token <token>` | join the farm this token names (`MMRC_JOIN_TOKEN` does the same, out of the process list) |
| `--keep-homebrew` | keep Homebrew's rust instead of switching to rustup's |

**Toolchains.** The reference is the rustc your login shell runs. If it is Homebrew's rust,
setup installs the same release with rustup as the default, uninstalls Homebrew's `rust`
unless another installed formula needs it, and puts rustup's proxies where every `PATH` finds
them. A distribution's, nix's or your own rust stays as it is: setup says what to run to build
with rustup's instead.

**Setting it up by hand** instead: `mmrc service install`, then point cargo at mmrc by its
absolute path, for one shell (`export RUSTC_WRAPPER="$(command -v mmrc)"`; PowerShell:
`$env:RUSTC_WRAPPER = (Get-Command mmrc).Source`) or in `$CARGO_HOME/config.toml`:

```toml
[build]
rustc-wrapper = "/home/you/.cargo/bin/mmrc"   # the absolute path of the binary

[profile.dev]
incremental = false
```

## `mmrc install`

The tools builds need and mmrc does not bring. It shows what this machine lacks, asks once and
installs it:

```
$ mmrc install
Missing here:
  cargo-zigbuild  builds for every Linux (and MinGW Windows) from here
                  > download zig 0.17.1 from ziglang.org into mmrc's folder
                  > cargo install --locked cargo-zigbuild
  sqlite3         lets pooled cargo runs share cargo's record of used crates
                  > sudo apt-get install -y sqlite3
Install them? [Y/n]
```

| Name | What it does | How |
|---|---|---|
| `cargo-nextest` | runs `cargo nextest` commands, those of the farm's other machines too | `cargo install` |
| `cargo-zigbuild` | builds for every Linux, and MinGW Windows, from any machine | `cargo install`, and the official zig if there is none (its SHA-256 is checked) |
| `cargo-xwin` | builds for Windows (MSVC) from macOS and Linux | `cargo install` |
| `qemu` | runs the other CPU's Linux programs (Debian, Ubuntu; Arch on x86_64) | the package manager, with `sudo` |
| `sqlite3` | lets pooled cargo runs share cargo's record of used crates (Linux) | the package manager, with `sudo` |
| `c-compiler` | links every Rust program (Linux) | the package manager, with `sudo` |

`mmrc install <name>...` takes only those, `--dry-run` only shows them, and `--yes` doesn't ask
(without a terminal nothing is installed unless it is given).

**By itself.** `mmrc install --auto`, or a yes to `mmrc setup`, sets `auto_install = true`: mmrc
then installs a tool a command needs before it runs the command, and the rest in the background,
without another question. It never runs anything that needs `sudo` that way:
`mmrc doctor` lists what is left. One that failed is tried again a day later, or at once by
`mmrc install`. `--no-auto` turns it off.

**Going without.** qemu is not offered where another machine of the farm runs those programs:
tests go there. `mmrc install --skip qemu` keeps a tool off this machine for good
(`skip_tools` in the config); naming it to `mmrc install` still installs it.

`mmrc farm install <machine>` does the same on another machine of the farm.
`mmrc uninstall --purge` removes the zig and the build tools mmrc downloaded; `mmrc uninstall`
names the commands that remove the rest.

### Missing on another machine

Each machine tells the farm which common build tools and system libraries it has. When a machine
lacks one that this machine has, or a [command that went there](#mmrc-offload) failed for want of
one, `mmrc top`, the menu bar, `mmrc doctor` and `mmrc farm status` show one notice:

```
node-m is missing ffmpeg: 26 commands stay here. Install?
```

- **cmake, pkg-config, nasm, protoc and ninja** need no package manager and no password: mmrc
  downloads them into its own folder and checks their SHA-256. With `auto_install` on, that
  machine does so by itself once another machine of its platform has them. The commands mmrc runs
  there find them, after any the machine has itself. There are downloads for macOS on Apple
  silicon, glibc Linux on x86_64 and arm64, and Windows on x86_64; elsewhere they come from the
  package manager.
- **Libraries such as ffmpeg, OpenSSL or GTK** come from the machine's package manager: Homebrew,
  apt, dnf, zypper, pacman, apk or winget. They are installed only after a yes: the menu bar's
  **Install**, `i` in `mmrc top`, or `mmrc farm install node-m ffmpeg`. If the system wants a
  password, the notice says so, and `mmrc install ffmpeg` on that machine asks for it there. On a
  Mac without Homebrew the notice says to install Homebrew first.

The notice goes once the thing is there, however it got there. **Don't Offer Again** in the menu
bar, or `mmrc farm install node-m ffmpeg --skip`, has that machine go without it. Another machine
can only name things on this list, never an address or a command, and only if that machine's
`remote_admin` is on.

## `mmrc uninstall`

Undoes setup on this machine: prints the whole plan and asks once (`Go ahead? [Y/n]`). It takes
out setup's keys in `$CARGO_HOME/config.toml` (the file comes back byte for byte where nobody
edited it), the cargo shim and its `PATH` block, the service, the menu bar item or tray icon's start at login,
the kernel limits (macOS), the firewall rules (Windows), lingering if setup turned it on
(Linux) and the agent pointers. `--yes` undoes it all without asking, `--ask-each` asks before
each change, `--dry-run` prints what it would undo, and `--purge` also deletes the state dir
(the cache, pools, logs and the machine's key) and the other store roots. Run again, it asks
nothing. Peers are left alone.

At the end it names what it leaves: the rustup, Homebrew, `cargo install` and package manager steps it
ran, each with the command that undoes it, the config file, and the backups made before each change.

## `mmrc daemon` and `mmrc stop`

`mmrc daemon` runs the daemon in the foreground. `mmrc stop` stops it, saving its counters
first; an installed service starts it again on the next build.

## `mmrc menubar`

Starts the [menu bar item](#the-menu-bar-item) (macOS) or tray icon (Windows, Linux); one runs
per state dir. `mmrc menubar --login on|off` starts it at login or not. Setup turns that on;
the menu's **Open at Login** checkmark does the same as `--login`.

## `mmrc run` and `mmrc build-script`

Run by cargo, not by hand. `mmrc run <binary> [args]` is the target runner the cargo shim and
`mmrc cargo` add: a test binary waits for a slot and gets `RUST_TEST_THREADS` set to its grant
(unless you set it); other binaries (`cargo run`) start at once. A test binary that has run for
a minute gives its slots to compiles and build scripts that wait for one, and runs on beside
them (at most half as many as there are slots). `mmrc build-script` runs a
build script when a slot is free, with `NUM_JOBS` and a jobserver bounded by its grant, so its
`cc`, `make` and `cmake` children fit the machine. When many builds start the same script of a
registry package at once, two run it and the others wait for the stored result.

# Notices on cargo's stderr

While a compile waits more than 5 s, the wrapper prints a line on cargo's stderr (also under
`--message-format=json`; stdout is unchanged), then at most one every 30 s, then a closing
line when the wait ends:

```
mmrc: serde and 6 more: queued 12 s for a compile slot, 3 of 9, ~40 s; 8 of 8 slots busy, 4 builds; nothing to do; this build will proceed — avoid starting more builds in parallel
mmrc: serde: got a compile slot after 40 s (was 3 of 9, ~40 s)
```

One crate speaks for all of its build that wait for the same thing. Each line names it and how
many more wait, the wait so far and a fact about it, and ends with what to do. The
[agents guide](agents.md#notices) lists every line and its meaning. `notices = "off"` in the
config, or `MMRC_NOTICES=0` for one process, turns them off.

# The menu bar item

`mmrc menubar` (started at login by setup) puts mmrc in the macOS menu bar; on Windows and
Linux the same menu comes from a [tray icon](#the-tray-icon-on-windows-and-linux). It shows the
farm from this machine's side, and every command in it is also a command line.

## The icon

Two meshed gears: this machine is the large one in front, the rest of the farm the small one
behind. A gear is an outline while its machines are idle and solid while they compile; the large
one is filled halfway up while at most half of this machine's cores compile. A badge in the
bottom-right corner marks what needs attention, and the tooltip says it in words (`mmrc: all is
well, building on 2 machines`).

| Icon | State |
|:-:|---|
| ![](images/icon-idle.png) | the daemon runs; nothing compiles |
| ![](images/icon-some.png) | this machine compiles, on at most half of its cores |
| ![](images/icon-here.png) | this machine compiles on more of its cores, or compiles wait |
| ![](images/icon-here-farm.png) | other machines of the farm compile too |
| ![](images/icon-idle-problem.png) | a problem (a disc with `!`) |
| ![](images/icon-here-waiting.png) | compiles wait for a machine a rule chose (a ring) |
| ![](images/icon-idle-upgrade.png) | machines run different versions of mmrc (a dot) |
| ![](images/icon-here-farm-rule.png) | a placement rule is in force (an arrowhead) |
| ![](images/icon-down.png) | faint and crossed out: the daemon is not running, or needs a restart |

## The menu

![The menu while three builds run, with the submenu of one of them](images/menu.png)

*The macOS menu while three builds run, with the submenu of one of them (demo data).*

From the top:

1. **The header**: a symbol for how mmrc is (a green check; a hammer while builds run; an orange
   triangle for problems, an hourglass while compiles wait for a machine, an arrow for an update,
   a red cross when the daemon is down), where this machine's work compiles (`Idle`, `Building on
   This Mac`, `Building on 2 machines`), and how much there is: `3 builds · 18 compiling · 3
   queued`.
2. **What needs you**, when something does: a problem, an update, a question. Each says what is
   wrong and on which machine, with the command that fixes it right under it
   ([problems and their fixes](#problems-and-their-fixes)).
3. **Builds**: one row for each build here, with its folder, its cargo command, how far it is and
   about when it is done (`58% · 1 min left`). How far is measured against its last runs; a build
   mmrc hasn't seen before shows the units done instead (`34 done`). A build with nothing running
   says what it waits for: `for a free core`, `for memory`, `for the same compile in site`, `for
   node-s, which is offline`. The submenu has the units done, how long it has taken, what compiles
   here and on other machines, and:
   - **Build This First**: its compiles take three of every four slots that free up here
     ([`mmrc priority`](#mmrc-priority)), until **Stop Building This First**, which the main menu then has too.
   - **Compile On**: where this folder's builds compile ([below](#compile-on)).
4. **Machines**: one row for each, with a bar of its compile slots in use: the accent color for
   this machine's work, grey for other machines' work. The figure is what `mmrc top` counts (`12 of
   18`); otherwise a word: `idle`, `sending` (files on their way, nothing compiling yet), `paused`,
   `kept free` (by a rule), `waiting`, `upgrading…`, `upgrade failed`, `offline`. The submenu has
   whom it compiles for, its last 10 minutes, its CPU (the accent color for mmrc's part), memory,
   free disk and system, and:
   - **Pause Work from Other Machines** or **Resume**, on that machine (`mmrc farm serve <machine>
     off`).
   - **Compiles at Once**: every core, or fewer to leave room for other work (`mmrc farm slots`).
   - **Clean Up Cache**, **Restart mmrc**, and **Upgrade** when it runs an older mmrc.
5. **What mmrc gained** on this machine:
   - **Time saved today**, with a column for each of the last 7 days; the submenu has the days, the
     total, and the same for all machines of the farm.
   - **From the cache today**: the share of compiles that came from the cache, day by day in the
     submenu.
   - **Disk used**, as part of its drive (grey: everything else on it); the submenu has what uses
     it, its limit, and **Clean Up Now**. mmrc cleans up by itself every day.
6. **Compile On**, with where compiles go now beside it (`automatic`, `node-s only until 13:00`):
   [below](#compile-on).
7. **Pause Work from Other Machines** (⌘P): other machines' compiles stop coming here; this
   machine's still go out (`mmrc farm serve local off`). While paused, or while a rule keeps this
   machine free, it reads **Resume Work from Other Machines**.
8. **Open mmrc top…** (⌘T), in a new Terminal window.
9. **More**: **Run mmrc doctor…** (⌘D), **Add a Machine…** (`mmrc farm invite` in Terminal: it
   prints a code to join with), **Open the Config File**, **Restart mmrc** (⌘R; builds in progress
   reconnect and carry on), **Open at Login**, and the version.
10. **Quit mmrc Menu** (⌘Q): builds keep going through mmrc, only the menu closes.

With many builds or machines the menu lists the ones that matter most (the build that goes first,
then those longest under way; the machines with problems, then the busiest) and the rest under **N
More Builds** and **N More Machines**. With one machine there is nothing about a farm in it.

When the daemon is down, the menu says `mmrc is not running` (`Builds run as plain cargo until
it starts`) and offers **Start mmrc**, or **Set Up mmrc…** when no service is installed. When a
daemon of another version runs, it says `mmrc needs a restart` and offers **Restart mmrc**.

The menu shows the newest figures as it opens. While it is open nothing in it moves: its entries
keep their places and their figures stay live. A command's result shows as a line at the top of
the menu for a minute. The menu also shows the daemon's notifications (a rule ended, compiles
waiting); with no menu bar item running, the daemon shows them itself.

## Compile On

The Compile On submenu shows what is in force and sets [placement rules](#mmrc-send):

- **Automatic**: no rule; each unit goes wherever it finishes soonest, this machine first.
- **Keep This Mac Free** and **Only This Mac**, each with a submenu of durations: **For 1
  Hour**, **For 2 Hours**, **Until Tomorrow, 06:00**, **Until I Change It**. Keep This Mac Free
  names every other machine (`mmrc send <all others>`); Only This Mac is `mmrc send here`.
- **Machines**: a checklist of the farm's machines and This Mac that always shows where
  compiles may go, each peer with its state (`ready`, `busy`, `offline`, `gone`). Untick a
  machine to keep compiles off it; tick them all to go back to Automatic. At least one
  machine stays ticked.
- **How Long**, while a rule is in force: **One Hour More**, or a new end from now.
- **For One Folder**: the folders built lately, each with where its builds compile (`automatic`,
  `as every build`, `node-s only`), and the same choices for that folder alone. A build's own
  submenu has them too.
- While a rule leaves this machine out, a line says it takes no work from others until the
  rule ends. **Resume Work from Other Machines** in the main menu lets it take some anyway, and
  the rule stays (`--keep-serving`).

While compiles wait for a machine a rule chose, the menu says how many and why (`6 compiles wait
for node-s`), and right under that has **Compile Them Here** (⌘↩, as `mmrc send release`: just
this once) and **Turn Rule Off**.

## Problems and their fixes

Each problem of any machine is in the menu with its machine, its detail and one command, the one
that fixes it where a command can:

| Problem | Command |
|---|---|
| Disk low | **Clean Up Cache** (a tidy pass on that machine) |
| Memory is short | **Pause Work from Other Machines** on that machine |
| Config file error | **Open the Config File** |
| cargo runs another mmrc | **Run mmrc setup…** |
| Target dir on another drive | **Build on the Storage Drive…** (`mmrc setup --build-dir`) |
| Farm port can't be opened | **Open the Config File** |
| Storage folder missing, Can't be reached, Toolchain problem, Compiles ran without mmrc, … | **Details in mmrc doctor…**; for another machine, **Details from <machine>…** (`mmrc farm doctor <machine>`) |

With more than three, the rest are under **N More Problems**.

When machines run an older mmrc, **Upgrade <machine> to 1.1.0…** asks first and upgrades them as
`mmrc farm upgrade` does; when this machine is the older one, **Upgrade This Mac to 1.1.0…** runs
`cargo install --locked mmrc` in Terminal.

Notes are short titles; each submenu holds one line of detail and the answers:

| Note | Its submenu |
|---|---|
| New network | **Mark Network Private**, **Not Private** |
| Another farm nearby | **Join That Farm…** (runs `mmrc farm join` in Terminal, which asks first) |
| A machine joined on a private network | **Accept <machine>** (or **Accept All N Machines**), **Remove <machine>…** (runs `mmrc farm remove` in Terminal, which asks first) |

## The tray icon on Windows and Linux

`mmrc menubar` on Windows puts the icon in the notification area; on Linux it is a
StatusNotifierItem, which KDE, GNOME with the AppIndicator extension and most panels show. The
menu has the same entries, commands and submenus, with these differences:

- **Rows:** the drawings are characters: `▮` this machine's work, `▪` other machines' work, `▯`
  free, `▁▃▅█` the last days. On Windows a machine has a small grid of its compile slots before
  its name instead.
- **Symbols** show only for what is out of the ordinary: `⚠` a problem, `⧖` waiting, `⬆` an
  update, `ⓘ` a note.
- **Names:** this machine is `This PC` on Windows and `This computer` on Linux.
- **Terminal commands** (`mmrc top`, `mmrc doctor`, setup) open in a console window on Windows
  and in the desktop's terminal on Linux.
- **Keys:** the ⌘ shortcuts are macOS's only.
- **At login:** the `mmrc menubar` value of the user's `Run` key (Windows) or
  `~/.config/autostart/mmrc-menubar.desktop` (Linux) starts it; on macOS a launchd agent does.
  On Linux, started before the panel, the icon waits up to 2 minutes for a tray host.

# How placement decides

Each compile the cache can't serve goes through these steps, in order:

1. **A placement rule** ([`mmrc send`](#mmrc-send)) that leaves this machine out: the unit
   goes to a chosen machine, or waits for one rather than compile here. A unit that started
   here or runs on a build script's or test's grant is not held.
2. **A unit that may not go to a peer takes a local slot** (and waits for one): the reasons
   are [below](#why-a-unit-stays-here).
3. **The `local_compiles` cap**, when set: a local slot while fewer than that many local
   compiles run, else a chosen peer, else it waits for either.
4. **A peer where it finishes sooner**: a measured peer with room, where its expected time
   there (the cost of moving its bytes plus its compile at the peer's speed) beats its
   compile here. A unit on its build's critical path stays here if it can start here now.
5. **A free local slot**: here. Meanwhile the peers are asked about the unit's toolchain, so
   their answers are in once local slots run out.
6. **A peer with room**, when the unit would otherwise wait: it goes if its wait here plus its
   compile here plus its slack (how much later it could finish without its build ending later)
   is more than its time there.
7. **Otherwise it queues for a local slot**, and each time a slot frees, a peer reports room
   or a toolchain answer comes, it looks again.

With several peers, a unit goes to the one with room where it is done first. Room is memory too:
each peer says how much a compile could still have there, and what the jobs on their way are
predicted to need (from the last compiles of the same crate) is taken off it. Where machines with
different amounts of RAM would be done at about the same time, the smaller one takes the unit while
over a quarter of its slots are free, as long as the unit needs at most twice the RAM it has per
slot. So the big machines keep room for the compiles only they can take. A peer whose slots
are all busy has room for a few more, which wait there so that its slots don't run dry: as many
as its slots come free while a job is on its way there and back, at least a third of its busy
slots and at most one for each, those of all machines together. One whose next compile waits for
memory counts as full, whatever slots it has left. A unit goes to wait there only
if it is done sooner than here with that wait counted. It is taken back when a slot here comes
free first and it is done no later here, or it has waited longer than expected. The machine's
`QUEUED` in `mmrc top` counts these jobs.

A peer with enough waiting counts too, with the wait for one of its slots: where a unit would be
done clearly sooner there than on a slower machine with room, it waits here for that slot, or
for one here, whichever comes first. Each unit counts those that wait before it, so the later
ones take the slower machine, and none waits much longer than expected.

A peer's costs are learned per link (cable, local network, VPN) from the jobs it runs, the way
out and the way back each at its own speed; a peer not yet measured is tried. How fast it
compiles is learned against the same crates compiled here; one that was slow (busy, say) is
trusted a little more every few minutes no job went there, so it is tried again. A link whose jobs
were all too small to time it is assumed as fast as its kind of route usually is. A unit whose
link failed on a peer keeps off that peer for up to 7 days; another peer may still take it.

Inputs go out in turn. Over a link that one upload fills, units send one after another and one
more is prepared, so the first starts compiling as soon as it can; over a faster link as many
send at once as raise what goes over it in all. mmrc measures which it is; there is nothing to
set. Units on their build's critical path send first, then those that save the most time per
byte still to send; a better one passes a large one between two frames, a large one sends
something at least every 10 s, and after 30 s nothing passes it. Peers reached over the same
interface share one queue. A unit that can't send soon waits here, where a slot may come first
(`link busy`). Once the peer has said what it lacks, a unit that would be done sooner here is
given back (`remote_not_worth` in `mmrc stats`), and so is one still sending when a slot here
is free and the rest takes longer to send than the unit takes to compile
(`remote_taken_back`). What several units need goes once, with one of them; for the others the
time until it is there counts as their own sending does. Under a rule or a cap that sends units away, they go however long that
takes. Any problem with a remote compile (connection, refusal, missing toolchain, changed
inputs, a failed compile, an output naming the peer's paths, silence, a transfer error) ends
in a local compile, counted under `fallback_reasons` in `mmrc stats`. Under a rule or a cap
that keeps compiles off this machine, a unit whose peer turns out busy or is lost waits for a
chosen peer again instead (one lost three times compiles here). Your code's own errors from a
peer are shown as the result, as a compile here would give them; building the unchanged unit
again compiles it here. cargo's `-j` follows the farm's slots, so cargo hands out enough units
at once to fill every machine.

## Why a unit stays here

`mmrc status` shows, under each build, why its queued units were not sent
(`gen: not sent: …`), and `mmrc top` counts the short words in a machine's details
(`not sent  22 other platform, 3 no room`):

| Word | Detail | Meaning |
|---|---|---|
| `slower there` | `here 2.0 s + wait 1.0 s + slack 0.0 s vs desktop 6.5 s` | the best peer would finish it later than here; `, on the critical path` when it is |
| `no room` | `desktop: 14 of its 14 slots in use, 3 jobs on their way`; `3 compiles wait there for a slot`; `needs 2799 MB of memory, 424 MB free there`; `last said 5 s ago how busy it is` | what keeps each peer from taking it now |
| `sooner on a full one` | `laptop has room, but desktop would finish it sooner once a slot is free there` | it waits a little for the faster machine, or a slot here, rather than go to a slower one |
| `link busy` | `2 units send to desktop before it; about 41.0 MB to send` | a peer has room, but the link to it is taken, and no other peer would finish it sooner than here; the unit goes when it can send next, or starts here if a slot comes first |
| `runs here` | `its build script runs here: no compile`; `its tests run here: no compile` | not a compile: a build script, a test or rustdoc waits for a slot, and those run on the machine the command runs on ([`mmrc offload`](#mmrc-offload) moves whole commands); a build script that lately ran for under a second goes first, and doesn't wait for memory |
| `sending off` | this machine sends no work to peers now | `mmrc farm` has sending switched off here |
| `came back` | it came back from a peer: its compile failed there, or peers refused it or were lost with it several times | it compiles here; one a peer refuses, can't take in time or is lost with goes to any other machine first |
| `no peer` | no chosen peer is connected; one that connects while the unit waits takes it | no peer, or none that `send_to` or a rule allows |
| `stays here` | no peer may compile a target JSON, a link with a custom `-C linker`, an incremental compile, `-C target-cpu=native`, a dynamic library on a macOS peer, inputs over `remote_max_ship_mb` (for an hour), a `--remap-path-prefix` of the user's, a codegen backend (Cranelift, say) or LLVM plugin, a macro that asks git (`git_version!`), sources outside its checkout or package dir (a file its code names by `../..` still goes along), a unit for another target (`--target`) that loads a proc-macro and has no peer of this platform, … | this compile can't produce the same output elsewhere |
| `kept here` | this same compile failed its checks on a peer, or put its own paths in its output here; its output on a peer named the peer's paths; its last compile here put its own paths in its output; its link failed on every chosen peer; it failed on a peer and nothing new would ship | a peer tried this kind of unit before and it didn't work, or its output holds a path a peer can't write as it is here (`env!("OUT_DIR")` kept as a string, or `env!("CARGO_MANIFEST_DIR")` in a crate that also reads files by it or uses a macro that may); it stays here for a while, or until a compile here holds none |
| `no toolchain` | no connected peer can have its toolchain and target; `desktop: its toolchain there: syncing` | see [mixed farms](#mixed-farms) |
| `links here` | its linker can't be matched on a peer; it names a library that only the linker's own folders hold | see [the linking rule](#the-linking-rule) |
| `store full`, `no store` | its store has no room for the result, or can't be opened | the result could not be kept |
| `started here` | it printed output here already | a compile that took over from a stopped one stays |
| `on a grant` | it runs on the tokens of the build script or test that started it | a compile run by a build script or test (trybuild, say) |

## Builds for other platforms

Name the target and mmrc finds the machine:

```
$ cargo test --target x86_64-unknown-linux-gnu
mmrc: on buildbox (x86_64-unknown-linux-gnu)
   Compiling app v0.1.0 (~/src/app)
…
test result: ok. 12 passed; 0 failed
```

`build`, `test`, `run`, `bench` and `nextest run` for a target this machine doesn't run itself
(`--target`, `CARGO_BUILD_TARGET` or `build.target`) go to the first of these there is:

1. a machine of the farm that is that platform, the one with the shortest queue if there are
   several. A glibc Linux machine takes the musl target of its CPU too;
2. a machine that runs the target's programs emulated (Rosetta 2, qemu-user, Windows on Arm),
   this one before others;
3. this machine, cross-compiled with what it has: a C compiler for the target
   (`aarch64-linux-gnu-gcc`, mingw-w64), else `cargo-zigbuild`, or `cargo-xwin` for Windows.
   One that is missing is [installed first](#mmrc-install) with `auto_install` on, else named
   with the command that adds it.
   A Mac builds for both kinds of Mac and for iOS with Xcode alone. A target the rustup
   toolchain lacks is added to it first (not with `accept_toolchain_installs = false`).

A line says when it is not the first. Tests and programs that nothing can run are built, then
reported `NOT RUN` with exit code 101: a pass always means they ran. While the one machine that
runs them is being upgraded or connects again, they wait for it, and a line says so (builds and
checks, which this machine can do too, for ten minutes at most). Where `cargo-zigbuild` or
`cargo-xwin` builds for `nextest run`, `cargo test` runs every test: nextest's filters and
profile do not apply, and a line says so.

Cargo is left to it when its config has a `runner` for the target, or for a build a `linker`
that is here; for WebAssembly, bare metal and Android, which build alike everywhere; and for
`doc`. `check` and `clippy` go to a machine that is the platform, whose C compiler and libraries
their build scripts need; with none in the farm, and with `--fix` or `--message-format`, cargo
runs them here. Commands for this machine's own platform move only while it is full:
[`mmrc offload`](#mmrc-offload).

**On the other machine** the command runs on a copy of the checkout, with that machine's own
linker and mmrc, and the toolchain you build with here (which rustup installs there if
`accept_toolchain_installs` lets it). An undated `nightly` or `beta` of another day there is
refused, and the command goes on as if that machine were not there. `cargo-nextest` is installed there too when a command needs
it (not with `auto_install = false`).

- **What goes:** the files git tracks or would add, of the checkout and of path dependencies
  outside it, and the cargo configs and toolchain files above them. After the first time only
  what changed is sent, and cargo there rebuilds only that. What cargo built (ignored or not)
  and `.git` stay here, and so does what git ignores, but for what cargo reads: the checkout's
  `Cargo.lock` and `.cargo/config.toml`, and a package of the build that git ignores as a whole.
- **Tokens:** cargo's `credentials.toml` stays here, and a token for crates.io written in a
  `.cargo/config.toml` is taken out of the copy. One for another registry in that file goes
  along: cargo there may need it to get your packages.
- **Of the environment:** `RUSTFLAGS` and `RUSTDOCFLAGS`, `CARGO_PROFILE_*`, `CARGO_TERM_*`,
  `RUST_LOG`, `RUST_BACKTRACE`, `RUST_TEST_THREADS`, `NEXTEST_*`, `CI`, `SOURCE_DATE_EPOCH` and
  the like, and what `env_extra` and `remote_env_allow` list.
- **What comes back:** the output as it is printed, with this machine's paths, and the exit
  code; for a build its programs and libraries, in `target/<target>/<profile>/`. Files a test or
  program writes stay there.
- Piped input goes along, a terminal's keys don't. Ctrl-C ends the command there too.
- A copy nobody used for 14 days goes, or for 12 hours while the disk is short of space.

`accept_commands = false` in a machine's config keeps the other members' commands off it; it
still takes their compiles.

## Mixed farms

A unit goes to a peer of the same host triple only if the peer has a toolchain with exactly
the unit's toolchain fingerprint, and a unit that links also needs the same link identity
([below](#the-linking-rule)). The fingerprint covers only what rustc runs (the driver, the
host std and the libraries they load), so installs of one release that differ in components,
other targets' std or path serve each other.

A peer of another host triple (another CPU or OS) takes units that load no proc macro when it
has a rustup toolchain of the same release and commit with the unit target's std, byte for
byte this machine's; it compiles them with an explicit `--target`, so the output is the same,
and such units share one cache entry across hosts. What stays local, and why, is on the peer's
line in `mmrc status` and `mmrc doctor` (`takes …`), with the fix:

- **Proc-macro users.** rustc records each proc macro's build, which names its host, in every
  crate that loads it, so those crates compile only on a machine that runs this host's
  programs. A peer that runs them emulated says so and takes them with this host's toolchain,
  installed side by side (`rustup toolchain install <release>-<host> --force-non-host`): an
  Apple silicon Mac with Rosetta 2 (`softwareupdate --install-rosetta`) for an Intel Mac, a
  Linux machine with qemu-user registered in `binfmt_misc` for the other architecture,
  Windows on Arm for x64 and x86, Windows on x64 for x86.
- **Paths.** A Windows machine's units never compile on macOS or Linux: rustc hashes a
  Windows path by components a Unix machine doesn't split it into. A macOS or Linux machine's
  units compile on a Windows peer when they write the same there: dependencies outside the
  workspace that link nothing and have no debuginfo (`cargo check` and clippy, or
  `[profile.dev.package."*"] debug = false`). The workspace's own units stay local.
- **Toolchains.** A peer that accepts installs (`accept_toolchain_installs`, on by default)
  and lacks a toolchain or a target's std adds it with rustup when asked, and takes no unit
  until it has it; one that does not, takes none, and status says so with the fix. `mmrc
  setup` offers to add the std of the other members' hosts to this machine's toolchain.
- **Linker pieces.** A peer whose copy of a toolchain lacks llvm-tools or
  llvm-bitcode-linker, which this machine's has, is asked once to add it, under the same
  `accept_toolchain_installs`. Until it has, only the links that run those pieces stay here.
  A link for an Apple target that strips nothing and names no linker runs none of them.

## The linking rule

Units that run the system linker (binaries, tests, proc macros, build scripts, dylibs) go to a
peer only if its C compiler, linker and SDK versions equal this machine's: its link identity.
Libraries, the large majority, need only the matching toolchain. Two machines with different
Xcode or clang versions keep linking local; `status` and `doctor` show `linking local: <local
cc> vs <peer cc>` (or `linking same`). A Windows machine's link identity is its MSVC tools'
version, its `link.exe` and its Windows SDK's version. A compile whose environment sets
`COMPILER_PATH`, `GCC_EXEC_PREFIX` or Nix's `NIX_LDFLAGS` or `NIX_CFLAGS_LINK` always links
locally, as does a link in an MSVC developer prompt.

A linker chosen by link arguments (`-C link-arg=-fuse-ld=…`, `-B<dir>`, `--ld-path=…`) is
keyed by the contents of the linker it runs, and such a unit links locally. So does one that
names a native library (its own build script's `rustc-link-lib`, a `-l` link argument) found in
no `-L` folder but in the linker's own (`/usr/lib`, `/usr/local/lib`, the compiler's; not the
SDK): it is keyed by that library's contents. A library that a dependency names is not on the
command line of the final link: one in an `-L` folder is keyed by its contents (`.a`) or by what
its link leads to (`.so`, `.dylib`), one in the linker's own folders is not keyed. After such a
system library changed its version name (`libfoo.so.2` to `libfoo.so.3`), a program that still
asks for the old one needs one build from scratch with `MMRC_DISABLE=1`. Options only a link
reads (`-C linker`, `-C link-arg`, `-C linker-flavor`, …) are keyed only for units that link,
so a library built with another linker is the same unit. `rustflags` differ: cargo puts them
into every unit's `-C extra-filename`, so a linker chosen through `rustflags` shares nothing
with a build without it. To use another linker on some machines only, name a wrapper script
as the `linker` (one that runs `cc -fuse-ld=mold "$@"`).

Across hosts, a unit links on a peer when it links with the toolchain's own `rust-lld` (wasm,
UEFI and bare-metal targets) or when both machines are Macs with the same link identity and
the unit targets an Apple platform. Linux machines of different architectures never link for
each other.

## What a peer gets

A remote compile gets its inputs (the files its last `.d` named, its package's source tree; for
a crate that loads a macro its whole package, and the dirs beside it that it read from)
and the environment variables its key covers: those rustc recorded the compile reading
(`env!`), cargo's own (`CARGO_PKG_*`, `CARGO_MANIFEST_DIR`, `OUT_DIR`, …) and `env_extra`;
also those you list in `remote_env_allow`, which the key does not cover. Never the jobserver,
wrapper or `MMRC_*` variables. A crate that keeps its own dir as a string
(`env!("CARGO_MANIFEST_DIR")`, as many tests do to find their data) is compiled there with the
dir's name here, so its output is the same. In a program or test this holds for every variable
with a path of the checkout or target dir, `OUT_DIR` and `CARGO_BIN_EXE_*` included. A proc macro that reads a variable without
declaring it, such as sqlx's `DATABASE_URL`, needs it listed:

```toml
remote_env_allow = ["DATABASE_URL"]
```

Without it that compile fails on the peer and reruns locally, so the build still succeeds.
List such a variable in `env_extra` too to key it.

# Sharing across checkouts

For non-incremental compiles the wrapper remaps the checkout to `/mmrc-src` and the target dir
to `/mmrc-target` (`--remap-path-prefix`), and the key uses the same placeholders. Two
worktrees at the same commit share every unit, workspace members included; worktrees at
different commits share every unit whose sources, dependencies and environment are
identical. A unit whose outputs still name its own checkout or target dir
(`env!("CARGO_MANIFEST_DIR")`, `env!("OUT_DIR")`) is found by scanning the outputs and kept to
that target dir and checkout. This holds for link-time-optimised builds too
(`-C linker-plugin-lto`, whose outputs are LLVM bitcode): the scan reads paths as bitcode packs
them, so these units are shared and sent like any other.

A unit built with a codegen backend (`-Z codegen-backend`, such as Cranelift) or an LLVM plugin
is cached, keyed by the backend's or plugin's contents, and compiles only on the machine that
asked for it.

The cost: debuginfo, coverage data, panic locations and absolute-path diagnostics name
`/mmrc-src/…` and `/mmrc-target/…`. Point a debugger back with
`settings set target.source-map /mmrc-src <checkout>` (lldb) or
`set substitute-path /mmrc-src <checkout>` (gdb). `.d` files keep the real paths, so cargo's
freshness checks are unaffected. When the toolchain has `rust-src`, std's paths read
`/rustc/<commit hash>/library/…` as in the official std build; `settings set
target.source-map /rustc/<hash> <sysroot>/lib/rustlib/src/rust` steps into them (`<hash>` is
the `commit-hash` line of `rustc -vV`).

If a compile's own arguments remap the target dir, the checkout or a parent of either (a
`--remap-path-prefix` in `RUSTFLAGS`), yours win, and the unit is shared only within the same
target dir and checkout (counted as `bound_by_user_remap`).

Registry and git dependencies are shared across machines only if `CARGO_HOME` has the same path
on every machine: rustc writes those paths into the outputs. The key uses `$CARGO_HOME` as
written, so machines whose home dirs differ can share these units by setting `CARGO_HOME` to
one absolute path that exists on all of them (which moves cargo's `bin` dir too, where
rustup's proxies live).

# Plain cargo, the shim and the pool

`mmrc setup` links `~/.mmrc/bin/cargo` to mmrc and puts that dir first on `PATH`. The shim
runs the next `cargo` on `PATH` (normally rustup's), so `+toolchain` and
`rust-toolchain.toml` work as before, and adds to that one cargo run:

- `--config target.<host>.runner = ["…/mmrc", "run"]` and `--config build.rustdoc`, so test
  binaries and rustdoc share the machine's slots. Only on cargo 1.63 or newer, and only when
  nothing else sets a runner or rustdoc; setup writes neither into any config file. A project
  that sets its own runner for this machine's target (by its triple, or a `cfg(..)` that may
  hold for it) keeps it, and `doctor` says its tests run unadmitted; one for another target
  (`wasm32-unknown-unknown`, say) changes nothing for the tests that run here.
- **While another cargo holds the checkout's build or target dir**, plain `cargo check`,
  `clippy`, `test`, `bench`, `run` and `nextest run`, and aliases of them (`cargo xtask`),
  build in a free pool slot instead of waiting, and say so, also when a config file or
  `CARGO_TARGET_DIR` puts the target dir elsewhere (not with `--target-dir` or `--no-run`).
  Runs started together count each other: one gets the dir. With every slot held, a run takes
  whichever is free first, a slot or the dir. `build` and `doc`, whose outputs you pick up by
  path, wait as cargo does. A test or program that opens `target/debug/<name>` by a fixed path
  finds an older file there, or none, on such a run: have it ask cargo
  (`env!("CARGO_BIN_EXE_<name>")`), or set `[cargo] when_busy = false`, which turns this off.
  `[cargo] pool = true` makes plain `cargo` always use the pool.

Other subcommands run the real cargo directly, as does every command under `MMRC_DISABLE=1`
and in a project whose own rustc wrapper is not mmrc. On macOS and Linux, apps started from
the GUI don't read login profiles, so they run cargo without the shim (on Windows the user
`PATH` is theirs too); their compiles still go through mmrc.

**The pool** (`mmrc cargo`, and plain cargo as above): `pool_size` target dirs per checkout,
more while all are busy ([`mmrc cargo`](#mmrc-cargo)), all together within `pool_max_gb` (by
default 20% of their volume, at most 200 GiB, least recently used slots first), each reclaimed
after `pool_idle_days` (7) unused. While less than 10% of their drive is free, slots not used
for ten minutes go too, least recently used first. With a target dir set in a config or variable, `mmrc cargo`
builds there while it is free, and always for `build` and `doc`. A program that a pooled
`cargo run` starts gets `CARGO_BUILD_BUILD_DIR` set to the slot (unless you set it), so a cargo
it starts builds there too.

- **Open files.** Cargo runs a job for every compile slot of the farm, and each takes a few open
  files: the shim and `mmrc cargo` raise the shell's limit (256 on macOS) to 10,240 for it.
  `mmrc doctor` says so when another cargo runs with too low a limit.
- **Offline first.** A pooled build checks that cargo can resolve offline. If not, one
  `cargo fetch` runs under a mmrc-wide lock (so parallel builds don't all fetch), then the
  build runs offline; if even that fails, it runs online, and so do runs with the same
  `Cargo.lock` for the next 5 minutes. Your own choice stands: with `--offline`, `--frozen` or
  `net.offline` (in a config file, `--config` or `CARGO_NET_OFFLINE`) mmrc neither fetches nor
  adds `--offline`. A run with `-Z build-std` always runs online: std's
  own dependencies are not in your `Cargo.lock`.
- **Its own `CARGO_HOME`.** An offline run whose locked packages are all extracted gets a
  `CARGO_HOME` overlay of links to yours with its own lock files, so parallel pooled builds
  never wait on cargo's package-cache lock. Compiles see the real `CARGO_HOME` paths, so they
  share cache entries with plain builds. It has the files your cargo config includes. The
  overlay is used only with a cargo version mmrc was tested against, and not when the config
  includes a file by a path with `..`; otherwise the run uses your `CARGO_HOME`.

# Storage in depth

All of mmrc's bulky data lives in one folder per machine: the state dir, or `<storage>/mmrc`
after `mmrc setup --storage <dir>`. That folder is private to you and marked as mmrc's
(`.mmrc-storage`); nothing else in `<dir>` is touched, and a `mmrc` folder there that mmrc did
not make is refused. Setup stops the daemon and moves what is there: by a rename on the same
volume, by a copy that verifies each file onto another. A move that does not finish is
recorded and finished by the next `mmrc setup`. When the storage folder is missing (its drive
unplugged), nothing creates it: compiles run uncached, `status` and each build's first line
say so, peers send it no work, and caching resumes by itself when the drive is back. The same
holds for a drive that hangs (it has not answered for 10 s: a network mount whose server is
gone, or a macOS dialog about files on a drive that waits for an answer, which may be about
another app). A
`[[store]]` drive that hangs holds up only the target dirs on it: their compiles run uncached,
the other stores serve, and nothing is evicted there until it answers.

macOS mounts an external drive without owners unless told otherwise: every user of the Mac may
then change what is on it, the storage folder included. On a Mac with other users
`sudo diskutil enableOwnership /Volumes/<name>` ends that; `doctor` warns.

| Machine | Do |
|---|---|
| one disk | nothing: the defaults |
| a laptop with an external drive | `--storage` on the external drive, plus `--build-dir` |
| a workstation with a big second drive | `--storage` on the big drive, plus `--build-dir` |
| many worktrees and coding agents | the same: the biggest fast drive, plus `--build-dir` |
| CI runners and containers | `--storage` on the persistent volume |

**Stores per volume** are opt-in. Target dirs on another volume use the default store, and
restores there are copies, unless a `[[store]]` entry names that volume's store (`mount`,
`root`) or `per_volume_stores = true` gives each volume `<mount point>/.mmrc-store`. `doctor`
prints the `[[store]]` lines to add.

**The store** keeps the most recently used entries within `cache_size_gb`. Below
`min_free_bytes` (10 GiB) free on its volume it shrinks by the shortfall and stores nothing
new; below 2 GiB free nothing is stored or copied until space returns. On a machine that
compiles for its peers it also keeps, in the same space and for a day after their last use, the
inputs and outputs of their jobs: the next job that needs one is not sent it again.

**Older builds** go by themselves, whatever the budget, as soon as a newer one takes their
place: a cached result once the same checkout has a newer build of that unit (package, target,
profile, features, flags, toolchain), and a unit in a target dir once the build that replaced it
has ended. That holds for build dirs, pool slots and every target dir mmrc built in, wherever
it is. A unit counts as replaced when the cargo command that built it has since built the same
target anew; what another command, other features or a check built stays, so that no command
has to build again what it would have found done.

A cached result stays while it is some checkout's current build: ten worktrees at one commit
share one copy, two at different commits have one each, and switching between them hits. Going
back to an earlier commit compiles again what differs. The results of a deleted checkout go an
hour after its last build, those of one that built nothing for `stale_idle_days` (30) after that.
What a machine compiled for others is no build of its own: those files go once unused for a day.

What nothing replaced goes by age. Every half hour while anything is built (every five minutes
while less than 10% of the drive is free), mmrc deletes:

- in those dirs, any unit no build used for a day (six hours while less than 10% of the drive
  is free). What the newest build of each profile made, or was built from, stays;
- build dirs and pool slots not built for a week, or an hour after their worktree was deleted;
- target dirs elsewhere (`--target-dir`, a project's own `target`) an hour after their worktree
  was deleted (`gone_idle_days` sets another time), or idle for `stale_idle_days` (30).

`tidy_unit_days` keeps replaced units in target dirs that long; `tidy = false`
turns all of this off.

**The storage folder's budget** (with a storage folder): its store, pools and build dirs,
and the target dirs mmrc built in elsewhere on its drive, together stay within
`min(storage_share of the drive, what they hold + free space - 15% of the drive)`, at least 5%
of the drive. `storage_share` is 50% unless set (5 to 95); the store's part
never goes above `cache_size_gb` when that is set. A budget pass runs every half hour (every five
minutes while less than 10% of the drive is free), in the
tidy pass, and at start once the store is counted (minutes for a large one; until then
`mmrc status` shows the part counted so far). Between passes, and before the first, the drive
is looked at every 30 seconds: with less than 10% of it free, the store gives up its coldest
entries until 15% is, down to a quarter of its own cap. With less than 10% free a pass starts
with the units of step 5, before it measures anything: that takes seconds, the measuring of
large build dirs minutes. A pass
measures build dirs and pools by what deleting them would free (a restored file counts only the
blocks it does not share with the store). Over budget it frees, down to 90% of the budget:

1. build dirs and pool slots whose worktree is gone, then those not built for a day;
2. units of which there is a newer one, by whatever command, unused for two hours, least
   recently used workspace first;
3. the store's coldest entries, its cap lowered down to half of its own;
4. build dirs and pool slots idle for an hour (ten minutes while less than 10% of the drive is
   free), least recently used first;
5. in the workspaces in use, units that neither their newest build nor any of the last two hours
   used (30 minutes while less than 10% of the drive is free): programs and tests built once,
   and the old libraries they were linked from;
6. more of the store, down to a quarter of its own cap.

Step 4 takes target dirs elsewhere only while less than 10% of the drive is free. A workspace
that comes back rebuilds from the store. A running build (its cargo lock, or a pool
slot's lease) is never touched, nor a dir mmrc has no record of.

Units go from one profile dir at a time, so a release build does not keep `debug` from being
cleaned. In a dir that is always being built in, the clean-up waits in line for cargo's lock as
the next build does, holds it for a second or two, and deletes only after the next build has gone
on. While a `cargo test` or `cargo run` there runs its programs, nothing goes. A unit counts as
used whenever the command that built it runs, also where cargo finds it fresh.

**A drive that runs low** is looked at every two seconds while anything is built. With less than
10% of it free the clean-up above starts at once, and again every minute. With less free than
4 GiB and 2 GiB for each slot (at most 5% of the drive), only as many compiles that write to
it run at once as there is room for, down to one; fewer go to peers too, as their results are
written here. Builds go on, only slower: nothing fails or stops for it. A
waiting build, `mmrc top`, `mmrc status` and `mmrc doctor` say so, and it ends by itself once
there is room. Compiles that write to another drive are not held back.

**The daily tidy pass** (at low priority, also once after the daemon's first build) covers
target dirs the daemon has served: a target dir whose worktree is gone goes after
`gone_idle_days` (1) idle; any target dir after `stale_idle_days` (30); in live target dirs a
superseded unit goes once unused for `tidy_unit_days` (1) and old `incremental/` leftovers go
too, as do the files of old upgrade transfers and the checkouts copied here for
[other machines' commands](#builds-for-other-platforms) after 14 days unused;
toolchains mmrc installed itself go after 30 days unused; the state dir's `.jsonl` files are capped at 10 MiB. Every removal holds cargo's
lock on what it removes. With `tidy = false` target dirs and toolchains are left alone; the log
cap, the old transfers and checkouts and the budget above still run.

A build mmrc had no part in counts as use too. A dir that was there before cargo built in it
(`CARGO_TARGET_DIR` named it, so it has no `CACHEDIR.TAG` of cargo's) is removed only if
everything at its top is cargo's; when one is kept for what it holds, `mmrc status` says so.

**The janitor** reclaims target dirs the daemon has served when a volume runs low, least
recently used first: with less than 10% free those idle for a day, or ten minutes after their
worktree was deleted, until 15% is free; with less than max(20 GiB, 5%) free those idle for 3
days; with less than 5% free those idle for an hour, and build dirs and pool slots of the storage
folder idle for ten minutes, until 10% is free. Each reclaim is a line in `<state dir>/janitor.jsonl`, and `status --here`
shows the latest. `janitor = false` keeps whole target dirs.

## Encryption at rest

`encrypt_cache = true` (off by default; `mmrc setup --ask-each` asks) encrypts this machine's store
on disk: every blob, entry and manifest is sealed with XChaCha20-Poly1305 under `<store>/sealed/`, named
by the same content hashes, so lookups and sharing don't change. A damaged, truncated or
swapped file is a miss, never a wrong output.

The key is made by the daemon on first use and kept in the login Keychain on macOS (item `mmrc
cache key`), and in `<state dir>/cache.key` (0600) on Linux and Windows. It is never asked
for: a locked or missing key means cache misses, never a prompt or a failed build, and
`status` and `doctor` say so. Switching it on or off converts the store in the background,
file by file. Peers send outputs as plaintext inside the farm's TLS; a machine that encrypts
seals what it receives.

The cost is on hits: an encrypted output is decrypted into the target dir instead of cloned
(about 2.3 ms per MiB restored on an Apple silicon Mac, against 0.6 ms for 10 MiB cloned).

It protects the cache on a disk taken from a machine that is off, where the disk has no
full-disk encryption. It does not protect a running, logged-in machine, target dirs and build
dirs (the compiler reads and writes plaintext), or compiles in progress. On Linux and Windows
the key file sits in the state dir, so the store is protected only where the state dir is not
on the same disk. Plaintext from before the conversion may remain in free disk blocks, and
file names (content hashes) and sizes are not hidden.

# The farm in depth

Each machine has a long-lived ed25519 key (`<state dir>/identity.key`). The farm is a set of
signed records (members, roles, removals, networks), each signed by the admin that made it, and
every member keeps the same set. When admins remove each other at the same time, the one
that has been an admin longest stays. The daemon talks to each member over TLS 1.3 on the farm port,
both sides proving their keys inside the channel. Joins by code use SPAKE2, so the code is
never sent and can't be guessed offline; a code takes 5 tries, then closes. Members gossip the
records and each member's addresses. A member whose session drops is retried with backoff,
and at once when this machine wakes or changes network.

**A copied state dir.** Two machines with one key would be one member to the others. So a state
dir that was copied to another machine (a cloned disk or home, a migration) keeps its settings
there, but the machine gets a key and a farm of its own at the daemon's first start, and `mmrc
doctor` says so: join the farm with a new invite. What came along is kept beside it as
`*.of-<id>`, and is taken up again if the folder goes back. mmrc tells a Mac by its hardware, a
Linux or Windows machine by its machine id and host name together; in a container, or with the
state dir on a network drive, it leaves the key as it is.

**One owner per unit.** Among this machine and the peers whose session is up, each unit has
one owner, picked by rendezvous hashing over the unit. A machine that misses a unit asks its
owner, and either compiles it or waits for the identical compile running elsewhere and then
fetches the result. A fetched result is used only when its full key, computed from this
machine's own files and toolchain, matches.

**A sleeping or crashed peer** costs at most `peer_stale`, 10 to 30 s depending on the peer's
network jitter: a peer that sends nothing for that long has its sessions ended, and every build
waiting on it compiles locally. The same when it lives but answers nothing about a unit for that
long, as with a hung disk: it is asked about no other until it answers. A peer that drops out
briefly stays in the owner set for 30 s, so a momentary drop moves no units. While machines'
views differ, the worst case is a duplicate compile, never a wrong result.

**Upgrades.** An upgrade first asks the machine's own mmrc for its version, peer protocol and
`remote_admin`, and changes nothing if it can't tell, the machine is newer or it is view-only.
The same OS and CPU get the binary copied; otherwise a release build runs `cargo install mmrc
--version <yours> --locked` there, and a development build sends the source of its commit
(nothing, with uncommitted changes) and runs `cargo install --path` there. The machine does all
of this itself, over an exchange on the farm port that stays the same in every version, and
only for an admin. Then only mmrc's own service is refreshed there and its daemon restarts
into the new binary, started by the old one whatever had started that; the row says `upgraded` once
the new daemon answers. None of that machine's setup answers change. One upgrade of a machine
runs at a time; one another machine already has under way is waited for, and a machine that has
the build already is left as it is. Meanwhile the row reads `upgrading: …` with the step (`↻`);
a failure reads `upgrade failed: …` with the reason (`✕`) for 10 minutes, or about one once the
machine is connected on this build.

**The restart handoff.** A daemon whose binary is replaced starts the new binary itself and
hands it the listening socket and `daemon.lock`. The new daemon accepts within a second; the
old one only drains: its queued requests resubmit to the new one, its running compiles finish
where they started, and a request for a unit the old one is compiling waits for it and finds it
in the store. What it runs for other machines, compiles and whole commands, it ends too, however
long that takes (up to 4 hours, or until the new daemon is stopped), while the new daemon serves
everything else. If the new binary doesn't come up within 30 s, the old daemon drains as on a
stop: it stops accepting, sends queued requests back, lets its compiles finish for up to 120 s
and exits, and the service starts it again. A stop signal or `mmrc stop` that comes during the
handoff or the drain reaches the new daemon. When the drain ends, the new daemon adds what the
old one counted meanwhile to its own counters and indexes what it stored. A wrapper that can't
reach an expected daemon retries for at least 60 s before running rustc itself.

**The index of the store.** A daemon keeps the index of its store in `<store>/index` too (saved
now and then, as it ends, and before a handoff; encrypted with the store), so the next one reads
only what changed since, in seconds where a large store takes minutes. Without that file, or with
a damaged one, it reads every file of the store again.

## Discovery

Every daemon announces itself over Bonjour (`_mmrc._tcp`) with a random name that changes at
every start, the peer protocol, whether it has a join code open, and a tag only members of its
farm can tell apart. Members that see each other's tags connect; strangers are never connected
to. Strangers of another farm on a network nobody marked raise one question for the admins in
`mmrc status`: whether this network is private (`mmrc farm network private|not-private`).

Bonjour does not cross a VPN. An interface is a VPN's when the system says it is a tunnel, its
name is one a VPN gives its interfaces (`tailscale0`, `wt0`, `zt…`, `CloudflareWARP`,
`nebula1`, `wg0`, …), or its address is in a range a VPN always uses (100.64.0.0/10,
fd7a:115c:a1e0::/48, ZeroTier's ranges). Every minute and after a network change the daemon
reads what each VPN's own command lists (`tailscale status --json`, `netbird status --json`,
`zerotier-cli -j listnetworks` and `listpeers`) and asks each online machine it does not know
yet, over the farm's TLS, whether it is a member; only a machine that proves a member's key is
recorded. On a VPN with many machines a look asks for about 30 s, and the next one goes on with
the rest. WireGuard, Nebula and the others list no peers to a user: their members are reached at
the addresses they tell.

**Direct cables.** A macOS interface whose provider is Thunderbolt IP (or a bridge made only of
those), a Linux interface whose driver is `thunderbolt-net`, or a Windows Thunderbolt or USB4
networking adapter is direct. A Thunderbolt-to-Ethernet adapter is an ordinary network port.
The daemon listens on each direct interface on a port of its own, bound to that interface, and
tells members its direct addresses. A member whose connection arrives there, at that
interface's address and from an address on that link, is not asked this machine's PIN; this
machine decides that from the connection itself, never from anything the other side says.

## Time saved

Time saved is the compile time this machine did not spend. Each request counts once, never
below zero, and a compile that falls back or fails saves nothing:

- A **cache hit** saves the compile that made the result, at this machine's speed, less the
  request's own time (finding, fetching and restoring it).
- A request that **follows** a compile already running saves that compile less its wait.
- A **compile on a peer** saves the compile it would have taken here, less the time spent
  sending its inputs and receiving its outputs, and less any wait beyond that.

`mmrc status` shows this machine's, `saved today 44m · lifetime 239 days`; the menu (`Saved 44m
today · 239 days in all`) and `mmrc top` show the whole farm's. The lifetime reads in its largest unit;
under a minute reads `<1m`. Today starts over at local midnight. The totals are kept in the
state dir (`saved.json`), so they survive restarts and upgrades; `mmrc uninstall --purge`
resets them.

# The service and logs

- **Socket activation:** the service owns the daemon's listening socket (launchd, systemd;
  on Windows the task starts the daemon at logon), so connects queue in the kernel while the
  daemon starts or restarts.
- **Without a service** a wrapper that finds no daemon asks the service manager for an
  on-demand one (`launchctl`, `systemd-run --user`, Task Scheduler), so the daemon never
  inherits one agent's sandbox or limits. `MMRC_AUTOSTART=0` turns that off.
- **What a restart keeps:** besides the counters, which toolchains each peer had ready and on
  which mmrc build (a peer still on that build is used at once), the `cache-first` units seen,
  placement's estimates, the janitor's records, how long each package's build script ran and
  which checkouts built in each target dir, each in the state dir.
- **Logs:** the daemon logs to daily files `<state dir>/logs/daemon.log.<date>`, keeping 7, each
  capped at 50 MB; a repeated warning is logged at most once a minute. The level is the config's
  `log` (a `tracing` filter, default `info`), overridden by `MMRC_LOG`. `mmrc farm log local`
  prints the end of it.
