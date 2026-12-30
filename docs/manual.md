# mmrc user manual

mmrc stands for Multi-Machine Rust Compiling. This manual gives its commands, interface text and
placement rules. Start with the
concepts, then install mmrc and follow the daily examples. Read the later sections for farms,
settings, storage, problems and reference details.

Other pages: the [README](../README.md) for the first build, [installation](installation.md) for each
operating system, [configuration](configuration.md) for every setting, and the [agents guide](agents.md)
for coding agents. [SECURITY.md](../SECURITY.md) has the threat model.

The examples use a farm with two machines, `laptop` and `desktop`, and a workspace at
`~/src/app`.

## Contents

- [How mmrc works](#how-mmrc-works)
- [Install and setup](#install-and-setup)
  - [`mmrc setup`](#mmrc-setup), [`mmrc install`](#mmrc-install), [`mmrc uninstall`](#mmrc-uninstall)
- [Commands](#commands)
  - [`mmrc status`](#mmrc-status), [`mmrc status --here`](#mmrc-status---here), [`mmrc doctor`](#mmrc-doctor)
  - [`mmrc cargo`](#mmrc-cargo), [`mmrc clean`](#mmrc-clean), [`mmrc config`](#mmrc-config), [`mmrc stats`](#mmrc-stats)
- [Several machines](#several-machines)
  - [`mmrc farm`](#mmrc-farm), [`mmrc top`](#mmrc-top), [the menu bar item](#the-menu-bar-item)
  - [How placement decides](#how-placement-decides), [the farm in depth](#the-farm-in-depth)
- [Sharing across checkouts](#sharing-across-checkouts)
  - [Build-script runs](#build-script-runs), [many builds on one machine](#many-builds-on-one-machine)
- [Settings](#settings)
  - [`mmrc send`](#mmrc-send), [`mmrc priority`](#mmrc-priority), [`mmrc dev`](#mmrc-dev)
  - [`mmrc incremental`](#mmrc-incremental), [`mmrc offload`](#mmrc-offload)
- [Storage](#storage)
- [Problems](#problems)
  - [Common problems](#common-problems), [notices](#notices-on-cargos-stderr), [limitations](#limitations)
- [Reference](#reference)
  - [`mmrc metrics`](#mmrc-metrics), [`mmrc run` and `mmrc build-script`](#mmrc-run-and-mmrc-build-script)
  - [Time saved](#time-saved), [The service and logs](#the-service-and-logs)

# How mmrc works

cargo runs mmrc instead of rustc (`build.rustc-wrapper`). For each compile, mmrc's wrapper
asks the daemon on this machine, which:

1. Computes the unit's key from everything rustc will read: sources, dependencies, flags,
   environment and toolchain.
2. Looks for the result in this machine's store, then with the peer that owns the unit. Each
   unit has one owner among the connected machines. A result found is restored into the target
   dir as a copy-on-write clone.
3. On a miss, joins the same compile if one is running for another build, here or on a peer.
4. Otherwise places the compile: on this machine when a slot is free, on a peer when it
   finishes sooner there ([how placement decides](#how-placement-decides)). The result is
   stored and shared.

If the daemon is missing or restarting, the wrapper runs rustc itself and the build continues.
This is unmanaged mode: uncached, at most one compile per core. The wrappers count those
compiles through files in the state dir. While they cannot write there, they run as plain cargo
runs them, without that limit.

# Install and setup

## `mmrc setup`

Sets up this machine. It checks the machine, prints the whole plan and asks once
(`Go ahead? [Y/n]`). It is safe to re-run and never downgrades anything. See
[what setup changes](installation.md#what-setup-changes).

| Option | |
|---|---|
| `-y`, `--yes` | apply the plan without showing it and asking first |
| `--ask-each` | ask before each change instead |
| `--dry-run` | print the plan and change nothing |
| `--storage <dir>` | keep mmrc's storage in that folder or drive, moving what is there |
| `--build-dir` | cargo's intermediate files of every workspace in the storage folder too |
| `--join-token <token>` | join the farm this token names (`MMRC_JOIN_TOKEN` does the same, out of the process list) |
| `--keep-homebrew` | keep Homebrew's rust instead of switching to rustup's |

**Toolchains.** The reference is the rustc that your login shell runs. If it is Homebrew's
rust, setup does three things:

- It installs the same release with rustup and makes it the default.
- It uninstalls Homebrew's `rust`, unless another installed formula needs it.
- It puts rustup's proxies where every `PATH` finds them.

A rust from a distribution, from nix or your own stays as it is. Setup then says what to run to
build with rustup's rust.

**Setting it up by hand** instead: `mmrc service install`, then point cargo at mmrc by its
absolute path, for one shell (`export RUSTC_WRAPPER="$(command -v mmrc)"`. PowerShell:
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
| `qemu` | runs the other CPU's Linux programs (Debian and Ubuntu, and Arch on x86_64) | the package manager, with `sudo` |
| `sqlite3` | lets pooled cargo runs share cargo's record of used crates (Linux) | the package manager, with `sudo` |
| `c-compiler` | links every Rust program (Linux) | the package manager, with `sudo` |

`mmrc install <name>...` takes only those. `--dry-run` only shows them. `--yes` does not ask.
Without a terminal, nothing is installed unless you give `--yes`.

**By itself.** `mmrc install --auto`, or a yes to `mmrc setup`, sets `auto_install = true`: mmrc
then installs a tool a command needs before it runs the command, and the rest in the background,
without another question. It never runs anything that needs `sudo` that way:
`mmrc doctor` lists what is left. One that failed is tried again a day later, or at once by
`mmrc install`. `--no-auto` turns it off.

**Going without.** qemu is not offered where another machine of the farm runs those programs:
tests go there. `mmrc install --skip qemu` keeps a tool off this machine for good
(`skip_tools` in the config). Naming it to `mmrc install` still installs it.

`mmrc farm install <machine>` does the same on another machine of the farm.
`mmrc uninstall --purge` removes the zig and the build tools mmrc downloaded. `mmrc uninstall`
names the commands that remove the rest.

### Missing on another machine

Each machine tells the farm which common build tools and system libraries it has. A machine can
lack one that this machine has, or a [command that went there](#mmrc-offload) can fail for want
of one. `mmrc top`, the menu bar, `mmrc doctor` and `mmrc farm status` then show one notice:

```
node-m is missing ffmpeg: 26 commands stay here. Install?
```

- **cmake, pkg-config, nasm, protoc and ninja** need no package manager and no password: mmrc
  downloads them into its own folder and checks their SHA-256. With `auto_install` on, that
  machine does so by itself once another machine of its platform has them. The commands mmrc runs
  there find them, after any the machine has itself. There are downloads for macOS on Apple
  silicon, glibc Linux on x86_64 and arm64, and Windows on x86_64. Elsewhere they come from the
  package manager.
- **Libraries such as ffmpeg, OpenSSL or GTK** come from the machine's package manager: Homebrew,
  apt, dnf, zypper, pacman, apk or winget. They are installed only after a yes: the menu bar's
  **Install**, `i` in `mmrc top`, or `mmrc farm install node-m ffmpeg`. If the system wants a
  password, the notice says so, and `mmrc install ffmpeg` on that machine asks for it there. On a
  Mac without Homebrew the notice says to install Homebrew first.

The notice goes when the thing is there, however it got there. To let that machine go without it,
select **Do Not Offer Again** in the menu bar or run `mmrc farm install node-m ffmpeg --skip`.
Another machine can only name things on this list, never an address or a command. It can do so
only if that machine's `remote_admin` is on.

## `mmrc uninstall`

This command undoes setup on this machine. It prints the whole plan and asks once
(`Go ahead? [Y/n]`). It takes out:

- setup's keys in `$CARGO_HOME/config.toml` (a file that nobody edited comes back byte for byte)
- the cargo shim and its `PATH` block
- the service, and the start at login of the menu bar item or tray icon
- the kernel limits (macOS) and the firewall rules (Windows)
- lingering, if setup turned it on (Linux)
- the agent pointers

`--yes` undoes it all without a question. `--ask-each` asks before each change. `--dry-run` prints
what it would undo. `--purge` also deletes the state dir (the cache, pools, logs and the
machine's key) and the other store roots. Run it again and it asks nothing. It does not change
peers.

At the end it names what it leaves. These are the config file, the backups made before each
change, and the rustup, Homebrew, `cargo install` and package manager steps that it ran. Each
step comes with the command that undoes it.

## `mmrc service`

| | |
|---|---|
| `mmrc service install` | run the daemon at login: a launchd agent (macOS), a systemd `--user` socket and service (Linux), a Task Scheduler task (Windows) |
| `mmrc service uninstall` | remove it |
| `mmrc service print` | show the definition without installing it |
| `mmrc service check` | exit 0 if the service is installed from this binary, unchanged and loaded, else 1 |
| `mmrc service refresh` | reinstall an installed service that is not up to date (it installs none) |

`mmrc setup` installs the service. These are for doing it by hand.

## `mmrc daemon` and `mmrc stop`

`mmrc daemon` runs the daemon in the foreground. `mmrc stop` stops it, saving its counters
first. An installed service starts it again on the next build.

## `mmrc menubar`

Starts the [menu bar item](#the-menu-bar-item) (macOS) or tray icon (Windows, Linux). One runs
per state dir. `mmrc menubar --login on|off` starts it at login or not. Setup turns that on.
the menu's **Open at Login** checkmark does the same as `--login`.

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
build      ~/src/app (target ~/src/app/target): 6 running, 1 queued, 0 following, 1 remote, longest wait 4 s
           gen: not sent: here 2.0 s + wait 1.0 s + slack 0.0 s vs desktop 6.5 s
store      2.6 GiB
scripts    12 restored, 4 ran, 2 verified
storage    cache 38 of 102 GiB (auto), 412 GiB free, tidied 23.4 GiB this week (3 dirs, 1,204 units)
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
- **storage**: the size of the stores against what they may hold, the free space, and what the
  tidy pass freed this week. A store may hold its budget (`auto`, `set`, or the part that the
  `storage budget` leaves it). It may also hold the blocks that target dirs share with it, which
  take no more room. With a storage folder, the line shows its budget:
  `budget 412/466 GiB (50% of drive): store 94 GiB, pools 91 GiB, build 227 GiB in 44 workspaces`.
  The brackets add `, 15% kept free` when the free-space reserve is the limit. The end adds
  `, 60 GiB in 12 target dirs elsewhere` for target dirs outside the folder.
- **rule** and **waiting**: a [placement rule](#mmrc-send) in force, and units waiting for a
  machine it chose.
- **peer**: one line for each member, with:
  - whether it is connected
  - how many slots it lends now and how many more it could lend (`none free` when its own work
    fills them)
  - whether its toolchain is ready for this machine's units, and whether it links the same way
  - what it compiled for this machine, and what fell back
  - the bytes moved, on the wire and before compression
  - the link to it, and what a job there costs
- **saved**: compile time this machine did not spend ([time saved](#time-saved)).

Some lines appear only when they have something to say:

- a config error
- a problem on this machine now (`problem    1.2G free on the storage drive. Free space, …`)
- a service that is not installed
- VPNs
- problems of the farm
- a store that is being converted for encryption

`--json` prints everything as JSON. Each of `problems` (this machine's, as in `mmrc top`) and
`farm_problems` is `{"code", "text", "fix"}`. `code` is stable, `text` is the line that `status`
prints, and `fix` is the fix in a few words. Each of `farm_notes` is one object named by its
kind:

- `{"new_network": {"id", "label", "machines"}}` (shown to admins only)
- `{"other_farm": {"machines"}}`
- `{"private_join": {"member", "label", "network"}}`

## `mmrc status --here`

The builds of the checkout you are in, unit by unit, with what to do:

```
$ mmrc status --here
build      ~/src/app (target ~/src/app/target)
  running  app: nothing to do
  queued   core_lib, gen (longest wait 42 s): nothing to do. They will proceed. mmrc does the throttling
  follows  macros: an identical compile led by ~/src/app-2. Nothing to do. Do not cancel it
  waiting  big_dep for office-mac only, as placement says: nothing to do. `mmrc send release` compiles waiting units here
  remote   baker compiling on desktop: nothing to do
fallbacks  3 compile(s) here ran without the daemon today (no_daemon 3): nothing to do. mmrc retries the daemon on every compile. `mmrc doctor` says why
janitor    reclaimed ~/src/old/target (3.0 GiB, idle 14 days), 2 h ago
```

`--json` gives:

- `here` (the directory)
- `builds`, each with `dir`, `target_dir`, `running`, `queued`, `following`, `remote`, `waiting`,
  `oldest_wait_secs` and `kept`
- `fallbacks_today`, `fallback_reasons` and `janitor`
- `daemon_error` (why the daemon did not answer, else `null`)

## `mmrc cargo`

`mmrc cargo <args>` runs cargo in a pooled target dir of the current checkout. It leases a free
one of `pool_size` (8) and holds it until cargo exits. So parallel runs in one checkout never
wait on cargo's target-dir lock, and they usually find a warm dir. When all of them are held for
3 s, it takes one more, up to twice `pool_size`. It waits when those are held too. While less than
10% of the drive is free, the pool does not grow, and the run waits for one of the first `pool_size`.
All checkouts together are limited then too: a new run waits while they hold twice `pool_size` slots,
or `pool_size` with less than 5% free. After 10 minutes it builds all the same.
Outputs are in the leased dir, not in `./target`. Use `mmrc cargo run`, `mmrc cargo test` or the
paths in `--message-format=json`.

`mmrc cargo --pool-status` lists the dirs, busy or free. For more, see
[plain cargo, the shim and the pool](#plain-cargo-the-shim-and-the-pool). A command for another
platform goes to a machine of that platform, as with the shim. See
[builds for other platforms](#builds-for-other-platforms).

## `mmrc clean`

```
$ mmrc clean
mmrc: cleaned ~/Library/Caches/mmrc/store: freed 3.2 GiB
```

This command empties every store of this machine and the store dirs given as arguments. It also
removes the pools of deleted checkouts, except the slots that a running cargo holds. Every build
on the machine then compiles again and refills the cache. Builds that run meanwhile continue, and
what they store can stay. If a file cannot be deleted, the command names it and deletes the
rest. It asks nothing. It is a command for the user, not for an agent. The tidy pass and the
budget keep the cache within its limits without it.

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

This command prints the paths in use, then the effective configuration with every default filled
in. `# (auto)` marks a value sized from the machine. It also prints the config file's error, if
there is one. `--json` prints the same as JSON.

## `mmrc stats`

This command prints the daemon's counters as JSON. When no daemon runs, it prints the last saved
ones (`<state dir>/stats.json`). The counters include:

- requests, hits, local compiles and remote compiles
- `remote_hits` (units fetched from a peer's store) and `remote_waits` (units that waited for a
  compile on a peer)
- fallbacks and passthroughs, with their reasons
- build-script runs restored and verified
- bytes sent and received
- `store_errors` (results that could not be stored) and `store_no_room` (results not stored
  because the drive is short of free space)

The counters start at zero with each daemon, thus after a restart or an upgrade. The
[time saved](#time-saved) is kept.

# Several machines

## `mmrc farm`

`mmrc farm help` lists every farm command. `<machine>` is a name from `mmrc farm status`.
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
Each machine is shown by its name and a short fingerprint of its key, `desktop (9bbe90)`.
`mmrc farm members` also shows 16 digits of it, to compare with the key of a farm that offers to
take a machine. `mmrc farm` commands take either.

### Acting on a machine

| Command | What it does |
|---|---|
| `mmrc farm serve <machine> on\|off` | take compiles from other machines, or not. Running ones finish. The setting persists |
| `mmrc farm send <machine> on\|off` | send its own compiles to other machines, or keep them there (persists) |
| `mmrc farm dev <machine>\|all fast [<setting>=<value>…]\|on\|off` | the [fast mode](#mmrc-dev) of its development builds, or of every machine's (persists) |
| `mmrc farm cancel <machine> <job-id>` | end a job that it serves for another machine (ids in `details`). That machine then compiles it itself |
| `mmrc farm slots <machine> [--cores N] [--serve-slots N]` | edit its config (backed up) and reload |
| `mmrc farm peer <machine> <peer> on\|off` | let it use one of its peers, or not |
| `mmrc farm reload <machine>` | reload its config |
| `mmrc farm tidy <machine>` | run its tidy pass now |
| `mmrc farm install <machine> [<name>…]` | install the [tools it is missing](#mmrc-install) that need no root, or [those named](#missing-on-another-machine). With `--skip` it goes without them |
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
(shown once. This machine admits with it. On a new machine, mmrc setup --join-token <token>, or MMRC_JOIN_TOKEN=<token> mmrc setup --yes)
```

| Command | |
|---|---|
| `mmrc farm join <code> [--at <host:port>]` | join with a code. `--at` gives the address of the inviting machine when it is not on this network |
| `mmrc farm join --token <token> [--at <host:port>]` | join with a token |
| `mmrc farm join [--farm <id>]` | join the farm of this private network, as a worker |
| `mmrc farm token create [--ephemeral] [--expires 30d]`, `token revoke <id>` | tokens for CI and other machines |
| `mmrc farm network private\|not-private [--id <id>]` | mark the network this machine is on (or the one `--id` names, from `networks`) |
| `mmrc farm ack` | accept the machines that joined on a private network |
| `mmrc farm remove\|restore <machine>` | take a machine out of the farm, or back in |
| `mmrc farm leave` | take this machine out of the farm: it starts one of its own |
| `mmrc farm add <host:port>` | a member's address, given by hand |
| `mmrc farm pin set\|off`, `pin enter <machine>` | set this machine's PIN, or prove another machine's |

## `mmrc top`

A live view of every machine of the farm, up to 50.

![mmrc top](images/top.png)

From the top:

- **The first line** shows whether the farm is well and how busy it is. It starts with this
  machine's name, then `● ok` or what is wrong (`✕ 1 offline`, `▲ 2 problems`, `◌ 1 lost`). Then
  it shows the farm's compile slots in use, the compiles queued, the builds, today's cache hits
  and the time saved. A placement rule in force is there too. The right side says when the
  figures are not fresh: `◌ data 30s old`, `PAUSED` or `✕ daemon not answering`. The last figures
  stay.
- **Machines:** one row for each machine, with these columns:
  - Its health symbol: `●` ok, `◐` serving or sending switched off, `▲` a problem, `↑` an older
    mmrc, `◌` lost or still starting, `↻` upgrading, `✕` offline or an upgrade failed. When its
    detail shows `↑` as `newer mmrc`, upgrade this machine instead.
  - Its state in words, its OS and its CPU.
  - SLOTS: compile slots busy of all (`3/12`). Compiles outside mmrc count as busy.
  - QUEUED: compiles that wait there.
  - CPU use (`█` mmrc's compiles, `▒` other programs) and GPU use of all programs. `—` means that
    the machine has no GPU or cannot say. A CPU full of compiles is normal. It turns yellow when
    other programs keep more than half of it busy, because compiles are slow there.
  - Memory, and today's cache HIT rate.
  - NET: its interface (`Wi-Fi`, `1 GbE`, `10 GbE`, `cable`, `USB 1 GbE`, or `vpn` when it reaches
    all its peers over one). A peer's speed is that of the slower end.
  - LINK: the way from this machine (`direct`, `local`, `vpn`, `routed`).
  - PING: the median round trip of the last 10 seconds. It is yellow from 200 ms.
  - DISK: free space on the store's drive.
  - CACHE: its size. `2.4G+` means that it is still being counted after a start. The cache already
    works.
  - VER: its mmrc version.

  As the terminal narrows, the least important columns go first.
- **Problems:** what is wrong now on any machine, each with its fix, the ones that stop a
  machine's work (`✕`) first. Each is checked again every few seconds and goes by itself once
  fixed. With no problem there is no such section.
- **The selected machine's builds and jobs.** The title counts the compiles running there, sent out
  (`remote`) and queued, and says what holds the queue: `all 10 slots busy`, or
  `6/10 slots, waiting for memory`. Then its builds, one checkout's together, each with its
  build dir and progress: `~64%  ~2m left` once earlier builds of the same command agree (both are
  guesses from the units they compiled. `nearly` from 95%), the units done before that, or
  `waits for another build` while that one builds in the same dir. Then each job, oldest first:
  `running`, `queued 3 of 25`, `waiting for memory`, `following` another build's compile of the same
  thing, `remote <peer>`, or `served` for another machine. A job that ended stays
  five seconds with its outcome: `✓ done`, `✓ cache hit`, `✓ done on desktop`, `✓ shared`,
  `↩ fell back`, `✕ failed`, `· cancelled`. A name without a machine (`webapp`) is a folder on the
  selected machine. Another machine's has its name (`desktop:service`).
- **The line above the keys:** what each link of the selected machine moved, how many compiles
  went over it, and the jobs it took for others today. An answer, a question or an error replaces
  it for a moment.

Colour marks only what needs a look, and always beside a symbol or a word: with `NO_COLOR` nothing
is lost.

Keys (the last line shows the ones that do something now. `?` shows them all, and on its second page
what the words mean):

| Key | |
|---|---|
| `↑` `↓` `j` `k` | select a machine (Home and End jump). A click does too, and a second click opens its detail |
| wheel, PgUp, PgDn | scroll its builds and jobs, or the detail, log or help shown. Over a machine table that does not fit, the wheel scrolls the table. To select text with the mouse, hold Shift, or Option in some Mac terminals |
| Enter, `→` | its detail: problems, slots, why units are not sent, CPU, memory and the last 10 minutes. Below that: cache, time saved, links and what they moved, the cost of a job there, switches and who set them, version, platform and toolchains |
| `←`, Esc | back to its jobs |
| `/` | filter by name, state, label or arch |
| `o`, `g` | sort by name, CPU, queued or problems, and group by label. The order by CPU or queued is made again every 10 seconds, so rows hold still |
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

# The menu bar item

`mmrc menubar` (started at login by setup) puts mmrc in the macOS menu bar. On Windows and
Linux the same menu comes from a [tray icon](#the-tray-icon-on-windows-and-linux). It shows the
farm from this machine's side, and every command in it is also a command line.

## The icon

Two meshed gears: this machine is the large one in front, the rest of the farm the small one
behind. A gear is an outline while its machines are idle and solid while they compile. The large
one is filled halfway up while at most half of this machine's cores compile. A badge in the
bottom-right corner marks what needs attention, and the tooltip says it in words (`mmrc: all is
well, building on 2 machines`).

| Icon | State |
|:-:|---|
| ![](images/icon-idle.png) | the daemon runs, nothing compiles |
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

1. **The header** has a symbol, the place where this machine's work compiles, and the amount of
   work. The symbol is a green check when all is well, or a hammer while builds run. It is an
   orange triangle for problems, and an hourglass while compiles wait for a machine. It is an
   arrow for an update, and a red cross when the daemon is down. The place is `Idle`,
   `Building on This Mac` or `Building on 2 machines`. The amount reads
   `3 builds · 18 compiling · 3 queued`.
2. **What needs you**, when something does: a problem, an update, a question. Each says what is
   wrong and on which machine, with the command that fixes it right under it
   ([problems and their fixes](#problems-and-their-fixes)).
3. **Builds**: one row for each build here. It has the folder, the cargo command, the progress and
   the time left (`58% · 1 min left`). Progress is measured against the last runs. A build that
   mmrc has not seen before shows the units done instead (`34 done`). A build with nothing running
   says what it waits for: `for a free core`, `for memory`, `for the same compile in site` or `for
   node-s, which is offline`. The submenu has the units done, the time taken, what compiles here
   and on other machines, and:
   - **Build This First**: its compiles take three of every four slots that free up here
     ([`mmrc priority`](#mmrc-priority)), until **Stop Building This First**, which the main menu then has too.
   - **Compile On**: where this folder's builds compile ([below](#compile-on)).
4. **Machines**: one row for each machine, with a bar of its compile slots in use. This machine's
   work has the accent color, and other machines' work is grey. The figure is what `mmrc top`
   counts (`12 of 18`). Otherwise a word stands there: `idle`, `sending` (files are on their way,
   nothing compiles yet), `paused`, `kept free` (by a rule), `waiting`, `upgrading…`, `upgrade
   failed` or `offline`. The submenu has the machines it compiles for, its last 10 minutes, its
   CPU (mmrc's part in the accent color), memory, free disk and system, and:
   - **Pause Work from Other Machines** or **Resume**, on that machine (`mmrc farm serve <machine>
     off`).
   - **Compiles at Once**: every core, or fewer to leave room for other work (`mmrc farm slots`).
   - **Clean Up Cache**, **Restart mmrc**, and **Upgrade** when it runs an older mmrc.
5. **What mmrc gained** on this machine:
   - **Time saved today**, with a column for each of the last 7 days. The submenu has the days, the
     total, and the same for all machines of the farm.
   - **From the cache today**: the share of compiles that came from the cache, day by day in the
     submenu.
   - **Disk used**, as part of its drive (grey: everything else on it). The submenu has what uses
     it, its limit, and **Clean Up Now**. mmrc cleans up by itself every day.
6. **Compile On**, with where compiles go now beside it (`automatic`, `node-s only until 13:00`):
   [below](#compile-on).
7. **Pause Work from Other Machines** (⌘P): other machines' compiles stop coming here. This
   machine's still go out (`mmrc farm serve local off`). While paused, or while a rule keeps this
   machine free, it reads **Resume Work from Other Machines**.
8. **Open mmrc top…** (⌘T), in a new Terminal window.
9. **More**: **Run mmrc doctor…** (⌘D), **Add a Machine…** (`mmrc farm invite` in Terminal: it
   prints a code to join with), **Open the Config File**, **Restart mmrc** (⌘R. Builds in progress
   reconnect and carry on), **Open at Login**, and the version.
10. **Quit Menu** (⌘Q): builds keep going through mmrc, only the menu closes.

With many builds or machines the menu lists the ones that matter most (the build that goes first,
then those longest under way. The machines with problems, then the busiest) and the rest under **N
More Builds** and **N More Machines**. With one machine there is nothing about a farm in it.

When the daemon is down, the menu says `mmrc is not running` (`Builds run as plain cargo until
it starts`) and offers **Start mmrc**, or **Set Up mmrc…** when no service is installed. When a
daemon of another version runs, it says `mmrc needs a restart` and offers **Restart mmrc**.

The menu shows the newest figures as it opens. While it is open nothing in it moves: its entries
keep their places and their figures stay live. A command's result shows as a line at the top of
the menu for a minute. The menu also shows the daemon's notifications (a rule ended, compiles
waiting). With no menu bar item running, the daemon shows them itself.

## Compile On

The Compile On submenu shows what is in force and sets [placement rules](#mmrc-send):

- **Automatic**: no rule. Each unit goes wherever it finishes soonest, this machine first.
- **Keep This Mac Free** and **Only This Mac**, each with a submenu of durations: **For 1
  Hour**, **For 2 Hours**, **Until Tomorrow, 06:00**, **Until I Change It**. Keep This Mac Free
  names every other machine (`mmrc send <all others>`). Only This Mac is `mmrc send here`.
- **Machines**: a checklist of the farm's machines and This Mac that always shows where
  compiles may go, each peer with its state (`ready`, `busy`, `offline`, `gone`). Untick a
  machine to keep compiles off it. Tick them all to go back to Automatic. At least one
  machine stays ticked.
- **How Long**, while a rule is in force: **One Hour More**, or a new end from now.
- **For One Folder**: the folders built lately, each with where its builds compile (`automatic`,
  `as every build`, `node-s only`), and the same choices for that folder alone. A build's own
  submenu has them too.
- While a rule leaves this machine out, a line says it takes no work from others until the
  rule ends. **Resume Work from Other Machines** in the main menu lets it take some anyway, and
  the rule stays (`--keep-serving`).

While compiles wait for a machine that a rule chose, the menu says how many and why (`6 compiles
wait for node-s`). Two items follow. **Compile Them Here** (⌘↩) does the same as
`mmrc send release`, just this once. **Turn Rule Off** ends the rule.

## Problems and their fixes

The menu shows each problem of any machine with its machine, its detail and one command. The
command fixes the problem where a command can:

| Problem | Command |
|---|---|
| Disk low | **Clean Up Cache** (a tidy pass on that machine) |
| Memory is short | **Pause Work from Other Machines** on that machine |
| Config file error | **Open the Config File** |
| cargo runs another mmrc | **Run mmrc setup…** |
| Target dir on another drive | **Build on the Storage Drive…** (`mmrc setup --build-dir`) |
| Farm port cannot be opened | **Open the Config File** |
| Storage folder missing, Cannot be reached, Toolchain problem, Compiles ran without mmrc, … | **Details in mmrc doctor…**. For another machine: **Details from <machine>…** (`mmrc farm doctor <machine>`) |

With more than three, the rest are under **N More Problems**.

When machines run an older mmrc, **Upgrade <machine> to 1.1.0…** asks first and upgrades them as
`mmrc farm upgrade` does. When this machine is the older one, **Upgrade This Mac to 1.1.0…** runs
`cargo install --locked mmrc` in Terminal.

Notes are short titles. Each submenu holds one line of detail and the answers:

| Note | Its submenu |
|---|---|
| New network | **Mark Network Private**, **Not Private** |
| Another farm nearby | **Join That Farm…** (runs `mmrc farm join` in Terminal, which asks first) |
| A machine joined on a private network | **Accept <machine>** (or **Accept All N Machines**), **Remove <machine>…** (runs `mmrc farm remove` in Terminal, which asks first) |

## The tray icon on Windows and Linux

`mmrc menubar` on Windows puts the icon in the notification area. On Linux it is a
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
  `~/.config/autostart/mmrc-menubar.desktop` (Linux) starts it. On macOS a launchd agent does.
  On Linux, started before the panel, the icon waits up to 2 minutes for a tray host.

# How placement decides

Each compile that the cache cannot serve goes through these steps, in order:

1. **A placement rule** ([`mmrc send`](#mmrc-send)) that leaves this machine out: the unit
   goes to a chosen machine, or waits for one rather than compile here. A unit that started
   here or runs on a build script's or test's grant is not held.
2. **A unit that may not go to a peer takes a local slot** (and waits for one): the reasons
   are [below](#why-a-unit-stays-here).
3. **The `local_compiles` cap**, when set: a local slot while fewer than that many local
   compiles run, else a chosen peer, else it waits for either.
4. **A peer where it finishes sooner**: a measured peer with room whose expected time beats the
   compile here. The expected time is the cost of moving the bytes plus the compile at the peer's
   speed. A unit on its build's critical path stays here if it can start here now.
5. **A free local slot**: here. Meanwhile the peers are asked about the unit's toolchain, so
   their answers are in once local slots run out.
6. **A peer with room**, when the unit would otherwise wait. The unit goes if its time here is more
   than its time there. Its time here is its wait, its compile and its slack. The slack is how much
   later it could finish without a later end of its build.
7. **Otherwise it queues for a local slot**, and each time a slot frees, a peer reports room
   or a toolchain answer comes, it looks again.

With several peers, a unit goes to the one with room that finishes it first. Room includes
memory. Each peer says how much memory a compile could still have there. mmrc subtracts what the
jobs on their way will need, predicted from the last compiles of the same crate.

Machines with different amounts of RAM can finish at about the same time. The smaller one then
takes the unit while over a quarter of its slots are free. This holds only for a unit that needs
at most twice the RAM that the machine has for each slot. So the big machines keep room for the
compiles that only they can take.

A peer whose slots are all busy has room for a few more jobs, which wait there so that its slots
do not run dry. Their number is the number of its slots that come free while a job goes there and
back. It is at least a third of its busy slots and at most one for each, for all machines
together. A peer whose next compile waits for memory counts as full, whatever slots it has left.

A unit goes to wait there only if it is done sooner than here with that wait counted. mmrc takes
it back in two cases: a slot here comes free first and the unit is done no later here, or it
waited longer than expected. `QUEUED` in `mmrc top` counts these jobs.

A peer with enough waiting jobs counts too, with the wait for one of its slots. A unit can be done
clearly sooner there than on a slower machine with room. It then waits here for that slot or for
one here, whichever comes first. Each unit counts those that wait before it. So the later ones
take the slower machine, and none waits much longer than expected.

mmrc learns a peer's costs for each link (cable, local network, VPN) from the jobs it runs. The
way out and the way back each have their own speed. mmrc tries a peer that it has not measured. It
learns how fast a peer compiles from the same crates compiled here. It trusts a slow peer a little
more for every few minutes without a job, so it tries that peer again. If all jobs over a link
were too small to time, mmrc assumes the usual speed of that kind of route. A unit whose link
failed on a peer keeps off that peer for up to 7 days. Another peer can still take it.

Inputs go out in turn. Over a link that one upload fills, units send one after another. One more
is prepared, so the first starts to compile as soon as it can. Over a faster link, as many send at
once as raise the total rate. mmrc measures which case it is. There is nothing to set.

Units on their build's critical path send first. Then come those that save the most time for each
byte still to send. A better unit passes a large one between two frames. A large unit sends
something at least every 10 s, and after 30 s nothing passes it. Peers reached over the same
interface share one queue. A unit that cannot send soon waits here, where a slot can come first
(`link busy`).

mmrc also gives units back. When the peer has said what it lacks, a unit that would be done sooner
here comes back (`remote_not_worth` in `mmrc stats`). So does a unit that still sends when a slot
here is free, if the rest takes longer to send than to compile (`remote_taken_back`). What several
units need goes once, with one of them. For the others, the time until it is there counts as their
own sending. Under a rule or a cap that sends units away, they go however long that takes.

Any problem with a remote compile ends in a local compile, counted under `fallback_reasons` in
`mmrc stats`. Such problems are a lost connection, a refusal, a missing toolchain, changed inputs,
a failed compile, an output that names the peer's paths, silence, and a transfer error. A rule or
a cap can keep compiles off this machine. A unit whose peer is busy or lost then waits for a
chosen peer again. A unit lost three times compiles here.

Errors in your own code from a peer are shown as the result, as a compile here would show them.
Build the unchanged unit again and it compiles here. Cargo's `-j` follows the farm's slots, so
cargo hands out enough units at once to fill every machine.

## Why a unit stays here

`mmrc status` shows, under each build, why its queued units were not sent
(`gen: not sent: …`), and `mmrc top` counts the short words in a machine's details
(`not sent  22 other platform, 3 no room`):

| Word | Detail | Meaning |
|---|---|---|
| `slower there` | `here 2.0 s + wait 1.0 s + slack 0.0 s vs desktop 6.5 s` | the best peer would finish it later than here. `, on the critical path` follows when it is on it |
| `no room` | `desktop: 14 of its 14 slots in use, 3 jobs on their way`, `3 compiles wait there for a slot`, `needs 2799 MB of memory, 424 MB free there` or `last said 5 s ago how busy it is` | what keeps each peer from taking it now |
| `sooner on a full one` | `laptop has room, but desktop would finish it sooner once a slot is free there` | it waits a little for the faster machine, or a slot here, rather than go to a slower one |
| `link busy` | `2 units send to desktop before it, about 41.0 MB to send` | a peer has room, but the link to it is taken, and no other peer would finish the unit sooner than here. The unit goes when it can send next, or starts here if a slot comes first |
| `runs here` | `its build script runs here: no compile` or `its tests run here: no compile` | not a compile. A build script, a test or rustdoc waits for a slot, and those run where the command runs ([`mmrc offload`](#mmrc-offload) moves whole commands). A build script goes before queued compiles unless it lately ran for a minute or more |
| `sending off` | this machine sends no work to peers now | `mmrc farm` has sending switched off here |
| `came back` | it came back from a peer: its compile failed there, or peers refused it or were lost with it several times | it compiles here. A unit that a peer refuses, cannot take in time or is lost with goes to any other machine first |
| `no peer` | no chosen peer is connected. One that connects while the unit waits takes it | no peer, or none that `send_to` or a rule allows |
| `stays here` | no peer may compile it. The list below names the cases | this compile cannot produce the same output elsewhere |
| `kept here` | this same compile failed its checks on a peer, or an output held a path of the machine that made it. Or its link failed on every chosen peer, or it failed on a peer and nothing new would ship | a peer tried this kind of unit before and it did not work, or its output holds a path that a peer cannot write as it is here. The unit stays here for a while, or until a compile here holds no such path |
| `no toolchain` | no connected peer can have its toolchain and target, or `desktop: its toolchain there: syncing` | see [mixed farms](#mixed-farms) |
| `links here` | its linker cannot be matched on a peer, or it names a library that only the linker's own folders hold | see [the linking rule](#the-linking-rule) |
| `store full`, `no store` | its store has no room for the result, or cannot be opened | the result could not be kept |
| `started here` | it printed output here already | a compile that took over from a stopped one stays |
| `on a grant` | it runs on the tokens of the build script or test that started it | a compile run by a build script or test (trybuild, say) |

`stays here` applies to:

- a target JSON, and a link with a custom `-C linker`
- an incremental compile, and `-C target-cpu=native`
- a dynamic library on a macOS peer
- inputs over `remote_max_ship_mb` (for an hour)
- a `--remap-path-prefix` of the user's
- a codegen backend (Cranelift, for example) or an LLVM plugin
- a macro that asks git (`git_version!`)
- sources outside the checkout. A package that the build takes by a path from another workspace
  counts with the git checkout it is in. A file that the code names by `../..` goes along.
- a unit for another target (`--target`) that loads a proc macro and has no peer of this platform

`kept here` applies to a path in the output that a peer cannot write as it is here. Such paths are
`env!("OUT_DIR")` kept as a string, and `env!("CARGO_MANIFEST_DIR")` in a crate that also reads
files by it or uses a macro that may.

## Builds for other platforms

Name the target and mmrc finds the machine:

```
$ cargo test --target x86_64-unknown-linux-gnu
mmrc: on buildbox (x86_64-unknown-linux-gnu)
   Compiling app v0.1.0 (~/src/app)
…
test result: ok. 12 passed; 0 failed
```

Some targets do not run on this machine (`--target`, `CARGO_BUILD_TARGET` or `build.target`). For
them, `build`, `test`, `run`, `bench` and `nextest run` go to the first of these that exists:

1. A machine of the farm that is that platform, the one with the shortest queue if there are
   several. A glibc Linux machine takes the musl target of its CPU too.
2. A machine that runs the target's programs emulated (Rosetta 2, qemu-user, Windows on Arm),
   this one before others.
3. This machine, cross-compiled with what it has: a C compiler for the target
   (`aarch64-linux-gnu-gcc`, mingw-w64), else `cargo-zigbuild`, or `cargo-xwin` for Windows.
   One that is missing is [installed first](#mmrc-install) with `auto_install` on, else named
   with the command that adds it.
   A Mac builds for both kinds of Mac and for iOS with Xcode alone. A target the rustup
   toolchain lacks is added to it first (not with `accept_toolchain_installs = false`).

A line says when it is not the first. Tests and programs that nothing can run are built, then
reported `NOT RUN` with exit code 101. So a pass always means that they ran.

If the one machine that runs them is being upgraded or connects again, they wait for it, and a line
says so. Builds and checks, which this machine can do too, wait ten minutes at most. Where
`cargo-zigbuild` or `cargo-xwin` builds for `nextest run`, `cargo test` runs every test. Nextest's
filters and profile do not apply then, and a line says so.

Cargo is left to it when its config has a `runner` for the target, or for a build a `linker`
that is here. For WebAssembly, bare metal and Android, which build alike everywhere. And for
`doc`. `check` and `clippy` go to a machine that is the platform, whose C compiler and libraries
their build scripts need. With none in the farm, and with `--fix` or `--message-format`, cargo
runs them here. Commands for this machine's own platform move only while it is full:
[`mmrc offload`](#mmrc-offload).

**On the other machine** the command runs on a copy of the checkout, with that machine's own
linker and mmrc. It uses the toolchain that you build with here. rustup installs that toolchain
there if `accept_toolchain_installs` allows it. For an undated `nightly` or `beta` that is the one
of the same day (`nightly-2026-12-22`), beside what is there. `cargo-nextest` is
installed there too when a command needs it, unless `auto_install = false`.

- **What goes:** the files that git tracks or would add, of the checkout and of path dependencies
  outside it. The cargo configs and toolchain files above them go too. After the first time only
  changes are sent, and cargo there rebuilds only those.
- **What stays:** what cargo built, `.git`, and what git ignores. Cargo reads some ignored files,
  so these go: the workspace's `Cargo.lock`, each `.cargo/config.toml` from the folder of the
  command up, and a package of the build that git ignores as a whole.
- **Tokens:** cargo's `credentials.toml` stays here, and a token for crates.io written in a
  `.cargo/config.toml` is taken out of the copy. One for another registry in that file goes
  along: cargo there may need it to get your packages.
- **Of the environment:** `RUSTFLAGS` and `RUSTDOCFLAGS`, `CARGO_PROFILE_*`, `CARGO_TERM_*`,
  `RUST_LOG`, `RUST_BACKTRACE`, `RUST_TEST_THREADS`, `NEXTEST_*`, `CI`, `SOURCE_DATE_EPOCH` and
  the like, and what `env_extra` and `remote_env_allow` list.
- **What comes back:** the output as it is printed, with this machine's paths, and the exit
  code. For a build its programs and libraries, in `target/<target>/<profile>/`. Files a test or
  program writes stay there.
- Piped input goes along. The keys of a terminal do not. Ctrl-C ends the command there too.
- A copy nobody used for 14 days goes, or for 12 hours while the disk is short of space.

`accept_commands = false` in a machine's config keeps the other members' commands off it. It
still takes their compiles.

## Mixed farms

A unit goes to a peer of the same host triple only if the peer has a toolchain with exactly the
unit's toolchain fingerprint. A unit that links also needs the same link identity
([below](#the-linking-rule)). The fingerprint covers only what rustc runs: the driver, the host std
and the libraries they load. So installs of one release can serve each other when they differ in
components, path or other targets' std.

A peer of another host triple has another CPU or OS. It takes units that load no proc macro when it
has a matching rustup toolchain. That toolchain is of the same release and commit, and its std for
the unit's target is byte for byte this machine's. The peer compiles them with an explicit
`--target`, so the output is the same. Such units share one cache entry across hosts. The peer's
line in `mmrc status` and `mmrc doctor` (`takes …`) says what stays local, why, and the fix:

- **Proc-macro users.** rustc records each proc macro's build in every crate that loads it, and that
  record names the host. So those crates compile only on a machine that runs this host's programs. A
  peer that runs them emulated says so. It takes them with this host's toolchain, installed side by
  side (`rustup toolchain install <release>-<host> --force-non-host`). Such peers are:
  - an Apple silicon Mac with Rosetta 2 (`softwareupdate --install-rosetta`), for an Intel Mac
  - a Linux machine with qemu-user registered in `binfmt_misc`, for the other architecture
  - Windows on Arm, for x64 and x86
  - Windows on x64, for x86
- **Paths.** A Windows machine's units never compile on macOS or Linux. rustc hashes a Windows path
  by its components, and a Unix machine splits the path in another way. A macOS or Linux machine's
  units compile on a Windows peer when they write the same there. These are dependencies outside
  the workspace that link nothing and have no debuginfo: `cargo check` and clippy, or
  `[profile.dev.package."*"] debug = false`. The workspace's own units stay local.
- **Toolchains.** A peer that accepts installs (`accept_toolchain_installs`, on by default) adds a
  missing toolchain or target std with rustup when asked. It takes no unit until it has it. A peer
  that does not accept installs takes none, and `status` says so with the fix. `mmrc setup` offers
  to add the std of the other members' hosts to this machine's toolchain.
- **Linker pieces.** A peer's copy of a toolchain can lack llvm-tools or llvm-bitcode-linker that
  this machine's copy has. mmrc asks it once to add them, under the same
  `accept_toolchain_installs`. Until it has them, only the links that run those pieces stay here. A
  link for an Apple target that strips nothing and names no linker runs none of them.

## The linking rule

Units that run the system linker are binaries, tests, proc macros, build scripts and dylibs. They go
to a peer only if its C compiler, linker and SDK versions equal this machine's. Those versions are
its link identity. Libraries, the large majority, need only the matching toolchain. Two machines
with different Xcode or clang versions keep linking local. `status` and `doctor` show
`linking local: <local cc> vs <peer cc>` or `linking same`.

A Windows machine's link identity is the versions of its MSVC tools, its `link.exe` and its Windows
SDK. Some compiles always link locally: those whose environment sets `COMPILER_PATH`,
`GCC_EXEC_PREFIX`, or Nix's `NIX_LDFLAGS` or `NIX_CFLAGS_LINK`. A link in an MSVC developer prompt
is local too.

Link arguments can choose a linker (`-C link-arg=-fuse-ld=…`, `-B<dir>`, `--ld-path=…`). Such a unit
is keyed by the contents of the linker that it runs, and it links locally.

A unit can name a native library, through its own build script's `rustc-link-lib` or a `-l` link
argument. If no `-L` folder has that library but one of the linker's own folders does, the unit
links locally too. It is keyed by that library's contents. The linker's own folders are `/usr/lib`,
`/usr/local/lib` and the compiler's, but not the SDK.

A library that a dependency names is not on the command line of the final link. In an `-L` folder it
is keyed by its contents (`.a`) or by what its link leads to (`.so`, `.dylib`). In one of the
linker's own folders it is not keyed. After such a system library changed its version name
(`libfoo.so.2` to `libfoo.so.3`), a program can still ask for the old one. Build it once from scratch
with `MMRC_DISABLE=1`.

Options that only a link reads (`-C linker`, `-C link-arg`, `-C linker-flavor`, …) are keyed only for
units that link. So a library built with another linker is the same unit. `rustflags` differ. Cargo
puts them into every unit's `-C extra-filename`, so a linker chosen through `rustflags` shares
nothing with a build without it. To use another linker on some machines only, name a wrapper script
as the `linker` (one that runs `cc -fuse-ld=mold "$@"`).

Across hosts, a unit links on a peer in two cases. In the first, it links with the toolchain's own
`rust-lld` (wasm, UEFI and bare-metal targets). In the second, both machines are Macs with the same
link identity, and the unit targets an Apple platform. Linux machines of different architectures
never link for each other.

## What a peer gets

A remote compile gets its inputs: the files that its last `.d` named and its package's source tree.
For a crate that loads a macro, it gets the whole package and the dirs beside it that it read from.
It also gets these environment variables:

- those that rustc recorded the compile reading (`env!`)
- cargo's own (`CARGO_PKG_*`, `CARGO_MANIFEST_DIR`, `OUT_DIR`, …)
- `env_extra`
- those that you list in `remote_env_allow`, which the key does not cover

It never gets the jobserver, wrapper or `MMRC_*` variables.

Many tests keep their own dir as a string (`env!("CARGO_MANIFEST_DIR")`) to find their data. Such a
crate is compiled there with the dir's name here, so its output is the same. In a program or test
this holds for every variable with a path of the checkout or target dir, also `OUT_DIR` and
`CARGO_BIN_EXE_*`. A proc macro can read a variable without declaring it, such as sqlx's
`DATABASE_URL`. List that variable:

```toml
remote_env_allow = ["DATABASE_URL"]
```

Without it that compile fails on the peer and reruns locally, so the build still succeeds.
List such a variable in `env_extra` too to key it.

# Sharing across checkouts

For non-incremental compiles the wrapper remaps the checkout to `/mmrc-src` and the target dir to
`/mmrc-target` (`--remap-path-prefix`). The key uses the same placeholders. Two worktrees at the
same commit share every unit, workspace members included. Worktrees at different commits share
every unit whose sources, dependencies and environment are identical.

The outputs of a unit can still name its own checkout or target dir (`env!("CARGO_MANIFEST_DIR")`,
`env!("OUT_DIR")`). mmrc finds such a unit by a scan of the outputs and keeps it to that target dir
and checkout. This holds for link-time-optimized builds too (`-C linker-plugin-lto`), whose outputs
are LLVM bitcode. The scan reads paths as bitcode packs them, so mmrc shares and sends these units
like any other.

A unit can be built with a codegen backend (`-Z codegen-backend`, such as Cranelift) or an LLVM
plugin. mmrc caches it and keys it by the contents of the backend or plugin. It compiles only on the
machine that asked for it.

The cost: debuginfo, coverage data, panic locations and absolute-path diagnostics name
`/mmrc-src/…` and `/mmrc-target/…`. Point a debugger back with
`settings set target.source-map /mmrc-src <checkout>` (lldb) or
`set substitute-path /mmrc-src <checkout>` (gdb). `.d` files keep the real paths, so cargo's
freshness checks are unaffected. When the toolchain has `rust-src`, std's paths read
`/rustc/<commit hash>/library/…` as in the official std build. `settings set
target.source-map /rustc/<hash> <sysroot>/lib/rustlib/src/rust` steps into them (`<hash>` is
the `commit-hash` line of `rustc -vV`).

A compile's own arguments can remap the target dir, the checkout or a parent of either
(`--remap-path-prefix` in `RUSTFLAGS`). Your remap wins then. The unit is shared only within the same
target dir and checkout (counted as `bound_by_user_remap`).

Registry and git dependencies are shared across machines only if `CARGO_HOME` has the same path on
every machine. The reason is that rustc writes those paths into the outputs. The key uses
`$CARGO_HOME` as written. Machines whose home dirs differ can still share these units. Set
`CARGO_HOME` to one absolute path that exists on all of them. This also moves cargo's `bin` dir,
where rustup's proxies live.

## Build-script runs

mmrc also stores the runs of build scripts from registry and git packages. The C and C++ that
`aws-lc-sys`, `libsqlite3-sys` or `zstd-sys` compile then comes from the cache.

The key of a run covers:

- the script binary and the variables that cargo gives it
- the variables of the C toolchain (`CC`, `CFLAGS`, `CPATH`, `CMAKE*`, `PKG_CONFIG*` and the rest)
- the contents of the folders that those variables name
- the tools on `PATH`, the CPU's features, the SDK and the system version
- the variables in `env_extra`
- the files and variables that the run declared with `rerun-if-changed` and `rerun-if-env-changed`
- what other build scripts built and gave to it (`DEP_*`)

mmrc serves a run only after a second run in another target dir gave the same result. A script always
runs when its results differ. It also always runs when its output names a path outside its package, the
target dir and `CARGO_HOME`. The build scripts of your own packages always run, as do those of
packages in `local_only`.

The farm shares these runs between machines with the same `CARGO_HOME` path, tools and CPU features.
`mmrc status` shows them as `scripts  12 restored, 4 ran, 2 verified`. `cache_build_scripts = false`
turns this off.

## Many builds on one machine

Many cargo runs can work on one machine at the same time, for example coding agents, worktrees and CI
jobs. They need no coordination.

- **One limit.** Each compile, build script, test binary and rustdoc takes a slot from one pool of
  `cores` slots.
- **Memory.** A compile starts only when enough memory is free. mmrc keeps a reserve of 12.5% of RAM, at
  most 4 GiB. A small compile can pass one that waits for memory.
- **One compile for each unit.** Builds that need the same unit share one compile.
- **Order.** A compile that other builds wait for goes first. Next is a build with one compile left.
  Then comes the build that got a slot least recently.
- **Tests.** Compiles run at a lower CPU priority than tests, so a build does not make a test miss its
  time limit.
- **Stopped compiles.** A compile that is stopped for 10 s, or idle for 2 minutes, gives its unit to a
  build that waits for it.

`mmrc priority <folder>` puts the builds of one folder first. See [`mmrc priority`](#mmrc-priority).

# The farm in depth

Each machine has a long-lived ed25519 key (`<state dir>/identity.key`). The farm is a set of signed
records: members, roles, removals and networks. The admin that made a record signs it, and every
member keeps the same set. When admins remove each other at the same time, the one that has been an
admin longest stays.

The daemon talks to each member over TLS 1.3 on the farm port. Both sides prove their keys inside
the channel. Joins by code use SPAKE2, so the code is never sent and nobody can guess it offline. A
code takes 5 tries, then closes. Members pass the records and each member's addresses on to each
other. When a member's session drops, the daemon retries with backoff. It also retries at once when
this machine wakes or changes network.

**A copied state dir.** Two machines with one key would be one member to the others. A cloned disk
or home, or a migration, can copy a state dir to another machine. It then keeps its settings there,
but the machine gets a key and a farm of its own at the daemon's first start. `mmrc doctor` says so:
join the farm with a new invite. The old key and farm are kept beside it as `*.of-<id>`, and are used
again if the folder goes back.

mmrc identifies a Mac by its hardware. It identifies a Linux or Windows machine by its machine id and
host name together. In a container, or with the state dir on a network drive, it leaves the key as it
is.

**One owner per unit.** Each unit has one owner among this machine and the peers whose session is up.
Rendezvous hashing over the unit picks it. A machine that misses a unit asks its owner. It then
compiles the unit, or waits for the identical compile elsewhere and fetches the result. A fetched
result is used only when its full key matches. The machine computes that key from its own files and
toolchain.

**A sleeping or crashed peer** costs at most `peer_stale`, 10 to 30 s depending on the peer's
network jitter: a peer that sends nothing for that long has its sessions ended, and every build
waiting on it compiles locally. The same when it lives but answers nothing about a unit for that
long, as with a hung disk: it is asked about no other until it answers. A peer that drops out
briefly stays in the owner set for 30 s, so a momentary drop moves no units. While machines'
views differ, the worst case is a duplicate compile, never a wrong result.

**Upgrades.** An upgrade first asks the machine's own mmrc for its version, peer protocol and
`remote_admin`. It changes nothing if it cannot tell, if the machine is newer or if it is view-only.
A machine with the same OS and CPU gets the binary copied. On others, a release build runs
`cargo install mmrc --version <yours> --locked`. A development build sends the source of its commit
and runs `cargo install --path` there. With uncommitted changes it sends nothing.

The machine does all of this itself, and only for an admin. The exchange on the farm port stays the
same in every version. Then only mmrc's own service is refreshed there, and its daemon restarts into
the new binary. The old daemon starts the new one, whatever started the old one. None of that
machine's setup answers change. One upgrade of a machine runs at a time. If another machine already
upgrades it, this one waits for that upgrade. A machine that has the build already is left as it is.

Meanwhile the row reads `upgrading: …` with the step (`↻`). It says `upgraded` once the new daemon
answers. A failure reads `upgrade failed: …` with the reason (`✕`). It stays for 10 minutes, or for
about one minute after the machine is connected on this build.

**The restart handoff.** A daemon whose binary is replaced starts the new binary itself. It hands over
the listening socket and `daemon.lock`. The new daemon accepts within a second. The old one only
drains:

- Its queued requests go to the new daemon.
- Its running compiles finish where they started. A request for a unit that it compiles waits for it
  and finds it in the store.
- It ends what it runs for other machines, compiles and whole commands. That can take up to 4 hours,
  or until the new daemon is stopped. The new daemon serves everything else.

If the new binary does not come up within 30 s, the old daemon drains as on a stop. It stops
accepting, sends queued requests back and lets its compiles finish for up to 120 s. Then it exits, and
the service starts it again. A stop signal or `mmrc stop` during the handoff or the drain reaches the
new daemon.

When the drain ends, the new daemon adds the old one's counters to its own and indexes what the old
one stored. A wrapper that cannot reach an expected daemon retries for at least 60 s before it runs
rustc itself.

**The index of the store.** A daemon also keeps the index of its store in `<store>/index`. It saves it
now and then, when it ends, and before a handoff. The file is encrypted when the store is. The next
daemon reads only what changed since, in seconds where a large store takes minutes. If that file is
missing or damaged, the daemon reads every file of the store again.

## Discovery

Every daemon announces itself over Bonjour (`_mmrc._tcp`). It announces a random name that changes at
every start, the peer protocol, and whether it has a join code open. It also announces a tag that only
members of its farm can tell apart. Members that see each other's tags connect. The daemon never
connects to strangers. Strangers of another farm on a network that nobody marked raise one question for
the admins in `mmrc status`. The question is whether this network is private
(`mmrc farm network private|not-private`).

Bonjour does not cross a VPN. An interface is a VPN's in any of these cases:

- The system says that it is a tunnel.
- Its name is one that a VPN gives (`tailscale0`, `wt0`, `zt…`, `CloudflareWARP`, `nebula1`, `wg0`, …).
- Its address is in a range that a VPN always uses (100.64.0.0/10, fd7a:115c:a1e0::/48, ZeroTier's
  ranges).

Every minute and after a network change, the daemon reads what each VPN's own command lists. The
commands are `tailscale status --json`, `netbird status --json`, and `zerotier-cli -j listnetworks` and
`listpeers`. The daemon then asks each online machine that it does not know whether it is a member. It
asks over the farm's TLS and records only a machine that proves a member's key. On a VPN with many
machines, one look asks for about 30 s and the next one continues with the rest. WireGuard, Nebula and
the others list no peers to a user. mmrc reaches their members at the addresses that they tell.

**Direct cables.** An interface is direct in these cases:

- macOS: its provider is Thunderbolt IP, or it is a bridge made only of those.
- Linux: its driver is `thunderbolt-net`.
- Windows: it is a Thunderbolt or USB4 networking adapter.

A Thunderbolt-to-Ethernet adapter is an ordinary network port. The daemon listens on each direct
interface on a port of its own, bound to that interface. It tells members its direct addresses. A
member whose connection arrives at that interface's address, from an address on that link, is not
asked for this machine's PIN. This machine decides that from the connection itself, never from
anything that the other side says.

## Time saved

Time saved is the compile time this machine did not spend. Each request counts once, never
below zero, and a compile that falls back or fails saves nothing:

- A **cache hit** saves the compile that made the result, at this machine's speed, less the
  request's own time (finding, fetching and restoring it).
- A request that **follows** a compile already running saves that compile less its wait.
- A **compile on a peer** saves the compile it would have taken here. mmrc subtracts the time spent
  sending inputs and receiving outputs, and any wait beyond that.

`mmrc status` shows this machine's time saved: `saved today 44m · lifetime 239 days`. The menu
(`Saved 44m today · 239 days in all`) and `mmrc top` show the whole farm's. The lifetime is in its
largest unit. Under a minute it reads `<1m`. Today starts again at local midnight. The totals are in
the state dir (`saved.json`), so they survive restarts and upgrades. `mmrc uninstall --purge` resets
them.

# Settings

## `mmrc send`

Placement rules: where this machine's compiles go, for a while or until changed, machine-wide
or for one folder.

```
$ mmrc send desktop --for 2h
compiling on desktop only until 17:31. This machine takes no work from others meanwhile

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
| `mmrc send <machine>[,<machine>…]` | only on those machines. Give each by its name, or by a label for every machine that has it. This machine takes no work from others meanwhile |
| `… --here` | those machines and this one |
| `mmrc send here` | this machine only: nothing is sent |
| `--for 90m`, `2h`, `1h30m`, `1d` | for that long (a bare number is minutes) |
| `--until 18:00`, `--until 9`, `--until tomorrow` | until that local time (tomorrow: 06:00) |
| `--dir <path>` | only builds whose directory or target dir is under that folder |
| `--keep-serving` | keep taking other machines' work meanwhile |
| `mmrc send auto [--dir <path> \| --all]` | remove the machine's rule, a folder's, or every rule |
| `mmrc send release` | let the units that wait now, and the rest of their builds, compile here. The rule stays for other builds, and a rule change ends the release |
| `mmrc send [--json]` | what is in force here and for this folder, until when, and what waits. `--json` only shows, so it takes no machine and no command |

Machines are kept by their farm identity, shown by name. A name goes before another machine's
label of the same text. A label (`labels` in a machine's config) stands for the other machines
that have it when the rule is set, not for this one. One that leaves the farm stays in
the rule as "gone", and you are told once when every chosen machine is gone. When a rule
ends, serving resumes and you are told once. The menu's [Compile On](#compile-on) sets the
same rules.

While a unit waits for a chosen machine, the build's stderr says so at once:

```
mmrc: core_lib: compiles wait for desktop, which is offline, as a placement rule says: wake it or check its network. `mmrc send release` compiles the waiting units here, `mmrc send auto` turns the rule off (a folder's rule: with `--dir <path>`)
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
  free up**. The fourth goes by the usual turns, so the other builds
  keep moving. While nothing builds there it changes nothing.
- All builds in the folder and the folders in it count together, the compiles with the most
  work after them first. A compile of another build that one of them waits for moves up too.
- Its uploads to other machines go first. Their own queues are not changed: set it there too if
  that machine builds much itself.
- Running compiles are never stopped for it.
- One folder at a time, until changed, or for a while (`--for`, `--until`). `mmrc top` and `mmrc
  farm status` show it. It is yours to set: agents are told to leave it alone.
- `mmrc priority [--json]` shows the folder set. `--json` only shows.

## `mmrc dev`

How development builds (cargo's `debug` dir: the dev and test profiles) compile: `off` (the
default: as cargo asks) or `fast`.

```
$ mmrc dev fast
fast for this machine's builds: development builds have front-end threads on free cores, workspace crates at opt-level 0 or, where tests run long, 1, debug info for backtraces only, one feature set for the whole workspace. Release builds are untouched.

$ mmrc dev fast opt-level=1 opt-level.codec=3 --dir ~/src/app
fast opt-level=1 opt-level.codec=3 for builds under ~/src/app: development builds have front-end threads on free cores, workspace crates at opt-level 1, debug info for backtraces only, one feature set for the whole workspace, codec at opt-level 3. Release builds are untouched.

$ mmrc dev default --dir ~/src/app
removed the choice for ~/src/app
```

| Setting | Without it | |
|---|---|---|
| `opt-level=<0\|1\|2\|3\|s\|z\|keep>` | measured: `0`, or a level up | the workspace's own crates, but for its proc macros and build scripts, and for a crate the project gives a level of its own |
| `opt-level.<crate>=<the same>` | | one crate, whatever it belongs to |
| `debug=<0\|line-tables-only\|limited\|full\|keep>` | at most `line-tables-only` | the debug info of every crate |
| `threads=<on\|off>` | `on` | rustc's front end on several threads |
| `features=<workspace\|keep>` | `workspace` | one feature set for all builds of a workspace |

A crate named in the project's `[profile.dev.package.<crate>]` keeps the `opt-level` and `debug`
given there: only `opt-level.<crate>` changes it. `keep` leaves what the project's profile says. `CARGO_PROFILE_DEV_OPT_LEVEL` and
`CARGO_PROFILE_DEV_DEBUG` in a build's environment win over the mode's defaults, not over a
setting given here.

**The level is measured.** Without a setting, a package starts at `opt-level=0`. mmrc adds up the CPU
time of its compiles and of the test programs run on this machine. It tries the package one level up
when the tests take over a minute and more than twice what the compiles take. That level is 1, or the
project's own level if that is higher.

After three test runs mmrc compares the two. The package stays there if compiles and tests together
take at least 15% less. If its own code is not what is slow, mmrc tries the workspace's crates that it
links with it. A trial that does not pay off is undone, and repeated after two weeks at the earliest.
Only the next compile of a crate has the new level. Nothing is compiled again for it. `mmrc dev` lists
the packages that are a level up and what that saves. Each machine measures for its own builds.

mmrc uses `MMRC_DEV` first, for one build (`MMRC_DEV="fast opt-level=1"`). Then it uses the deepest
folder choice, then this machine's choice. mmrc adds its options after cargo's, where rustc lets them
win. Cargo's own record of a unit does not change. So after a switch, a crate is compiled with the new
options when cargo next compiles it, not at once.

**One feature set.** Cargo picks a dependency's features from the packages a command names. So
`cargo check -p a` and `cargo check -p b` can build the same crate twice, and every crate above it.
In fast mode all packages of the workspace pick them, whatever the command names. Every command then
uses the builds of `cargo build --workspace`. One command can build more crates than before. All
commands together build fewer.

This holds for `build`, `check`, `clippy`, `test`, `run`, `doc` and `nextest run` through
`mmrc cargo` or the `cargo` shim, with cargo 1.88 or newer. These builds keep cargo's own choice:
release builds and other profiles, `--no-default-features`, builds for a named target, and projects
whose cargo config sets `resolver.feature-unification`, `build.target` or `[unstable]`.

A package can compile here only because another one turns on a feature that it needs. Check that with
`MMRC_DEV="fast features=keep" cargo check -p <package>`. Use `features=keep` for a workspace whose
packages need features that exclude each other.

**Threads.** When a compile starts, it gets as many front-end threads as the machine has free cores, up
to eight. Each thread takes its core from the same jobserver as rustc's code generation. The unit's key
names no number, so every machine shares the result.

Two compiles with several threads can differ in the crate's hash. A build can continue with a crate's
metadata before the crate is finished on another machine. That machine then compiles it with one
thread. If the connection is lost, this machine writes the same metadata again. Builds that wait for
one another's compile get a threaded one when it is finished.

The same holds between a toolchain with the `rust-src` component and one without. They share results,
but their crate hashes differ. So metadata goes ahead only between machines that both have it or both
lack it.

rustc 1.88 or newer gets the threads. A stable rustc takes the option only with
`RUSTC_BOOTSTRAP=1`, which mmrc sets for the compile, with `-Zallow-features=`: a crate that
uses `#![feature(…)]` fails as before, with error E0725 for E0554. A build with `-Z` options of
its own gets no threads. A compiler that crashes with several threads runs again with one.

## `mmrc incremental`

How workspace crates build: `off` (the default: without incremental, every unit cached) or
`cache-first` (looked up in the cache. A miss compiles incrementally and is not stored).

```
$ mmrc incremental
here: off (the default)
  workspace crates build without incremental and every unit is cached and shared
this machine: off (default)

$ mmrc incremental cache-first --dir ~/src/app
cache-first for builds under ~/src/app: each workspace unit is looked up in the cache first. A miss compiles here with incremental on (fast edits) and is not stored.

$ mmrc incremental
here: cache-first (the choice for ~/src/app)
  each workspace unit is looked up in the cache first. A miss compiles here with incremental on (fast edits) and is not stored
this machine: off (default)
~/src/app: cache-first

$ mmrc incremental default --dir ~/src/app
removed the choice for ~/src/app
```

The order: `MMRC_INCREMENTAL` for one build, then the deepest folder choice, then this
machine's choice, then the config's `incremental`. In `cache-first`, mmrc adds
`-C incremental=<profile dir>/incremental` on a miss. Cargo's profile keeps
`incremental = false`, so the keys are the same in both modes. A hit leaves the incremental
state as it is. Rustc checks it against the sources on the next miss.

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

A command goes to another machine when compiles wait here and a new one would wait 10 seconds or more.
That machine must be connected and of the same platform. It must have no queue, a third of its slots
free and 2 GB of memory to spare. A machine that has a copy of the project comes first, then those with
the fastest link. Each machine takes one such command for every four slots at a time.

The command runs there as in [builds for other platforms](#builds-for-other-platforms): on a copy of the
checkout, with the same toolchain. All worktrees of a repository share its copies. Copies of a project
in plain folders beside each other share them too. A command that names a file outside the checkout
stays here.

**The result is the one you would get here:**

- A command that fails there runs here too, and its result here counts. Compiler errors are the
  exception: once one was the same on both machines, later ones are taken from there.
- One that fails there and passes here stays off that machine for a day. Other machines may still
  take it. After two in a row, all checks or tests of that repository stay off it, for ten minutes
  at first and up to a week. mmrc compares the build tools and libraries of both machines and names
  what is [missing there](#missing-on-another-machine). Once that is installed, the commands may go
  there at once.
- A test that changes files of the checkout runs again here, and stays here for 30 days. Files
  that git ignores do not count: they stay on the other machine, and a line says so. A command that
  only updates `Cargo.lock` runs again here once.
- A machine that could not start a command gets no more of its kind for ten minutes.
- If the other machine is lost, the command runs here. So it does while the drive with mmrc's
  storage hangs: the files to send could not be read.

**These always stay here:** `build`, `run`, `bench` and `doc`. `--fix`, `--no-run`, `--timings` and
`--message-format`. Commands started by cargo. One whose arguments name a file of this machine
outside the checkout (`--config-file /tmp/x.toml`). A build with a compiler that is not
rustup's, a rustc wrapper of its own or a manifest that names a path of this machine. Sources of
more than 1 GB or 50,000 files. Builds with a [placement rule](#compile-on), `MMRC_SEND_TO` or
`MMRC_LOCAL_COMPILES`. Test runs with `UPDATE_EXPECT`, `TRYBUILD`, `INSTA_*` or coverage
variables. And tests whose sources name a variable that is set here and is not sent. A variable
that the checkout's `.cargo/config.toml` sets to the same value in `[env]` does not count. List
others that may go in [`remote_env_allow`](configuration.md).

Choose `tests` for a project whose tests need nothing of this machine: no database or server on
`localhost`, no device, no files outside the checkout. A test that skips itself when such a thing
is missing would pass there without having tested anything.

Packages the build takes by a path outside its checkout (`path = "../core"`) go along with the
checkout they are in.

Some files that git ignores go along: those that a source file names, itself or by folder, in a string
(`"../test-media/a.mov"`). What a link leads to outside the checkout goes too. Hidden files that git
ignores do not. A project whose sources name an ignored `.env` file keeps its tests here.

`mmrc offload` lists what stays here at the moment and why.

The order: `MMRC_OFFLOAD` for one command, then the deepest folder choice (a worktree also follows
its main checkout's), then this machine's choice.

# Plain cargo, the shim and the pool

`mmrc setup` links `~/.mmrc/bin/cargo` to mmrc and puts that dir first on `PATH`. The shim
runs the next `cargo` on `PATH` (normally rustup's), so `+toolchain` and
`rust-toolchain.toml` work as before, and adds to that one cargo run:

- `--config target.<host>.runner = ["…/mmrc", "run"]` and `--config build.rustdoc`, so that test binaries
  and rustdoc share the machine's slots. This needs cargo 1.63 or newer, and applies only when nothing
  else sets a runner or rustdoc. Setup writes neither into any config file. A project can set its own
  runner for this machine's target, by its triple or by a `cfg(..)` that can hold for it. It keeps that
  runner, and `doctor` says that its tests run unadmitted. A runner for another target
  (`wasm32-unknown-unknown`, for example) changes nothing for the tests that run here.
- **While another cargo holds the checkout's build or target dir**, some commands build in a free pool
  slot instead of waiting, and say so. These are plain `cargo check`, `clippy`, `test`, `bench`, `run`
  and `nextest run`, and aliases of them (`cargo xtask`). They do this also when a config file or
  `CARGO_TARGET_DIR` puts the target dir elsewhere, but not with `--target-dir` or `--no-run`.
  - Runs started together count each other: one gets the dir. With every slot held, a run takes
    whichever is free first, a slot or the dir.
  - `build` and `doc` wait as cargo does, because you pick up their outputs by path.
  - A test or program can open `target/debug/<name>` by a fixed path. On such a run it finds an older
    file there, or none. Have it ask cargo (`env!("CARGO_BIN_EXE_<name>")`), or set
    `[cargo] when_busy = false`, which turns this off.
  - `[cargo] pool = true` makes plain `cargo` always use the pool.

Other subcommands run the real cargo directly. So does every command under `MMRC_DISABLE=1`, and every
command in a project whose own rustc wrapper is not mmrc. On macOS and Linux, apps started from the GUI
do not read login profiles, so they run cargo without the shim. On Windows they have the user `PATH`
too. Their compiles still go through mmrc.

**The pool** serves `mmrc cargo`, and plain cargo as above. It has `pool_size` target dirs for each
checkout, and more while all are busy ([`mmrc cargo`](#mmrc-cargo)). All together stay within
`pool_max_gb`: by default 20% of their volume, at most 200 GiB. The least recently used slots go first.
Each slot goes after `pool_idle_days` (7) without use. While less than 10% of their drive is free, slots
not used for ten minutes go too.

With a target dir set in a config or variable, `mmrc cargo` builds there while it is free, and always for
`build` and `doc`. A program that a pooled `cargo run` starts gets `CARGO_BUILD_BUILD_DIR` set to the
slot, unless you set it. So a cargo that it starts builds there too.

- **Open files.** Cargo runs a job for every compile slot of the farm, and each takes a few open
  files: the shim and `mmrc cargo` raise the shell's limit (256 on macOS) to 10,240 for it.
  `mmrc doctor` says so when another cargo runs with too low a limit.
- **Offline first.** A pooled build checks that cargo can resolve offline. If not, one `cargo fetch` runs
  under a lock for the whole machine, so that parallel builds do not all fetch. Then the build runs
  offline. If even that fails, it runs online, and so do runs with the same `Cargo.lock` for the next 5
  minutes. Your own choice stays: with `--offline`, `--frozen` or `net.offline`, mmrc neither fetches nor
  adds `--offline`. You can set `net.offline` in a config file, with `--config` or with
  `CARGO_NET_OFFLINE`. A run with `-Z build-std` always runs online, because std's own dependencies are
  not in your `Cargo.lock`.
- **Its own `CARGO_HOME`.** An offline run whose locked packages are all extracted gets an overlay of
  `CARGO_HOME`. The overlay has links to your files and its own lock files. So parallel pooled builds
  never wait on cargo's package-cache lock. Compiles see the real `CARGO_HOME` paths, so they share cache
  entries with plain builds. The overlay has the files that your cargo config includes. mmrc uses it only
  with a cargo version that mmrc was tested against, and not when the config includes a file by a path
  with `..`. Otherwise the run uses your `CARGO_HOME`.

# Storage

# Storage in depth

All of mmrc's bulky data is in one folder on each machine: the state dir, or `<storage>/mmrc` after
`mmrc setup --storage <dir>`. That folder is private to you and marked as mmrc's (`.mmrc-storage`). mmrc
touches nothing else in `<dir>`, and refuses a `mmrc` folder there that it did not make.

Setup stops the daemon and moves what is there. On the same volume it renames. To another volume it
copies and verifies each file. A move that does not finish is recorded, and the next `mmrc setup`
finishes it.

When the storage folder is missing (its drive is unplugged), nothing creates it. Compiles run uncached,
and `status` and each build's first line say so. Peers send it no work. Caching resumes by itself when the
drive is back. The same holds for a drive that has not answered for 10 s. That can be a network mount
whose server is gone. It can also be a macOS dialog about files on a drive that waits for an answer, also
one about another app.

A `[[store]]` drive that hangs holds up only the target dirs on it. Their compiles run uncached, and the
other stores serve. Nothing is evicted there until it answers.

macOS mounts an external drive without owners unless told otherwise: every user of the Mac may
then change what is on it, the storage folder included. On a Mac with other users
`sudo diskutil enableOwnership /Volumes/<name>` ends that. `doctor` warns.

| Machine | Do |
|---|---|
| one disk | nothing: the defaults |
| a laptop with an external drive | `--storage` on the external drive, plus `--build-dir` |
| a workstation with a big second drive | `--storage` on the big drive, plus `--build-dir` |
| many worktrees and coding agents | the same: the biggest fast drive, plus `--build-dir` |
| CI runners and containers | `--storage` on the persistent volume |

**Stores per volume** are off unless you set them. Without them, target dirs on another volume use the
default store, and restores there are copies. A `[[store]]` entry names a volume's store (`mount`,
`root`). `per_volume_stores = true` gives each volume `<mount point>/.mmrc-store`. `doctor` prints the
`[[store]]` lines to add.

**The store** keeps the most recently used entries within `cache_size_gb`. Below `min_free_bytes` (10 GiB)
free on its volume, it shrinks by the shortfall and stores nothing new. Below 2 GiB free, nothing is
stored or copied until space returns. A machine that compiles for its peers also keeps the inputs and
outputs of their jobs. It keeps them in the same space, for a day after their last use. So the next job
that needs one is not sent it again.

**Older builds** go by themselves as soon as a newer one takes their place, whatever the budget:

- a cached result, once the same checkout has a newer build of that unit (package, target, profile,
  features, flags, toolchain)
- a unit in a target dir, once the build that replaced it has ended

That holds for build dirs, pool slots and every target dir that mmrc built in, wherever it is. A unit counts
as replaced when the cargo command that built it has since built the same target anew. What another
command, other features or a check built stays. So no command has to build again what it would have found
done.

A cached result stays while it is some checkout's current build: ten worktrees at one commit
share one copy, two at different commits have one each, and switching between them hits. Going
back to an earlier commit compiles again what differs. The results of a deleted checkout go an
hour after its last build, those of one that built nothing for `stale_idle_days` (30) after that.
What a machine compiled for others is no build of its own: those files go once unused for a day.

What nothing replaced goes by age. Every half hour while anything is built (every five minutes
while less than 10% of the drive is free), mmrc deletes:

- in those dirs, any unit no build used for a day (six hours while less than 10% of the drive
  is free). What the newest build of each profile made, or was built from, stays.
- build dirs and pool slots not built for a week, or an hour after their worktree was deleted.
- target dirs elsewhere (`--target-dir`, a project's own `target`) an hour after their worktree
  was deleted (`gone_idle_days` sets another time), or idle for `stale_idle_days` (30).

`tidy_unit_days` keeps replaced units in target dirs that long. `tidy = false`
turns all of this off.

**The storage folder's budget** covers its store, pools and build dirs, and the target dirs that mmrc built
in elsewhere on its drive. Together they stay within
`min(storage_share of the drive, what they hold + free space - 15% of the drive)`, at least 5% of the
drive. `storage_share` is 50% unless set (5 to 95). The store's part never goes above `cache_size_gb` when
that is set.

A budget pass runs every half hour, in the tidy pass, and at start once the store is counted. While less
than 10% of the drive is free, it runs every five minutes. The count of a large store takes minutes. Until
then `mmrc status` shows the part counted so far.

Between passes, and before the first, mmrc looks at the drive every 30 seconds. With less than 10% free, the
store gives up its coldest entries until 15% is free, down to a quarter of its own cap. A pass then starts
with the units of step 5, before it measures anything. That takes seconds, and the measuring of large build
dirs takes minutes.

A pass measures build dirs and pools by what their deletion would free. A restored file counts only the
blocks that it does not share with the store. Over budget, the pass frees space down to 90% of the budget:

1. Build dirs and pool slots whose worktree is gone, then those not built for a day.
2. Units of which there is a newer one, by whatever command, unused for two hours, least
   recently used workspace first.
3. The store's coldest entries, its cap lowered down to half of its own.
4. Build dirs and pool slots idle for an hour (ten minutes while less than 10% of the drive is
   free), least recently used first.
5. In the workspaces in use, units that neither their newest build nor any build of the last two hours used
   (30 minutes while less than 10% of the drive is free). These are programs and tests built once, and the
   old libraries that they were linked from.
6. More of the store, down to a quarter of its own cap.

Step 4 takes target dirs elsewhere only while less than 10% of the drive is free. A workspace
that comes back rebuilds from the store. A running build (its cargo lock, or a pool
slot's lease) is never touched, nor a dir mmrc has no record of.

Units go from one profile dir at a time, so a release build does not keep `debug` from being cleaned. In a
dir where builds never stop, the clean-up waits in line for cargo's lock as the next build does. It holds the
lock for a second or two, and deletes only after the next build has continued. While a `cargo test` or
`cargo run` there runs its programs, nothing goes. A unit counts as used whenever the command that built it
runs, also when cargo finds it fresh.

**A drive that runs low** is looked at every two seconds while anything is built. With less than 10% of it
free, the clean-up above starts at once, and again every minute. The next limit is 4 GiB and 2 GiB for each
slot, at most 5% of the drive. With less than that free, only as many compiles that write to the drive run at
once as there is room for, down to one. Fewer go to peers too, as their results are written here.

Builds continue, only slower. Nothing fails or stops for it. A waiting build, `mmrc top`, `mmrc status` and
`mmrc doctor` say so. It ends by itself once there is room. Compiles that write to another drive are not held
back.

**The daily tidy pass** runs at low priority, and once after the daemon's first build. It covers target dirs
that the daemon has served. It removes:

- a target dir whose worktree is gone, after `gone_idle_days` (1) without use
- any target dir, after `stale_idle_days` (30) without use
- a superseded unit in a live target dir, once unused for `tidy_unit_days` (1)
- old `incremental/` leftovers
- files of old upgrade transfers, and checkouts copied here for
  [other machines' commands](#builds-for-other-platforms), after 14 days without use
- toolchains that mmrc installed itself, after 30 days without use

The state dir's `.jsonl` files are capped at 10 MiB. Every removal holds cargo's lock on what it removes. With
`tidy = false`, target dirs and toolchains are left alone. The log cap, the old transfers and checkouts and the
budget above still apply.

A build that mmrc had no part in counts as use too. A dir can exist before cargo builds in it, because
`CARGO_TARGET_DIR` named it. It then has no `CACHEDIR.TAG` of cargo's. mmrc removes such a dir only if
everything at its top is cargo's. When it keeps one for what it holds, `mmrc status` says so.

**The janitor** reclaims target dirs that the daemon has served when a volume runs low. The least recently used
go first:

| Free space | What goes | Until |
|---|---|---|
| less than 10% | those idle for a day, or for ten minutes after their worktree was deleted | 15% is free |
| less than max(20 GiB, 5%) | those idle for 3 days | |
| less than 5% | those idle for an hour, and build dirs and pool slots of the storage folder idle for ten minutes | 10% is free |

Each reclaim is a line in `<state dir>/janitor.jsonl`, and `status --here` shows the latest. `janitor = false`
keeps whole target dirs.

## Encryption at rest

`encrypt_cache = true` encrypts this machine's store on disk. It is off by default, and
`mmrc setup --ask-each` asks about it. Every blob, entry and manifest is sealed with XChaCha20-Poly1305 under
`<store>/sealed/`. The names are the same content hashes, so lookups and sharing do not change. A damaged,
truncated or swapped file is a miss, never a wrong output.

The daemon makes the key on first use. On macOS it keeps the key in the login Keychain (item
`mmrc cache key`), and on Linux and Windows in `<state dir>/cache.key` (0600). mmrc never asks for it. A locked
or missing key means cache misses, never a prompt or a failed build, and `status` and `doctor` say so. A switch
on or off converts the store in the background, file by file. Peers send outputs as plaintext inside the farm's
TLS. A machine that encrypts seals what it receives.

The cost is on hits, because an encrypted output is decrypted into the target dir instead of cloned. On an Apple
silicon Mac that takes about 2.3 ms for each MiB restored. A clone of 10 MiB takes 0.6 ms.

Encryption protects the cache on a disk taken from a machine that is off, where the disk has no full-disk
encryption. It does not protect:

- a running, logged-in machine
- target dirs and build dirs, where the compiler reads and writes plaintext
- compiles in progress

On Linux and Windows the key file is in the state dir. So the store is protected only where the state dir is not on
the same disk. Plaintext from before the conversion can remain in free disk blocks. File names (content hashes) and
sizes are not hidden.

# Problems

## `mmrc doctor`

`mmrc doctor` checks the setup, the project that you run it in, and the peers. It prints one line for each check,
tagged `ok`, `warn` or `FAIL`, with a fix for each problem. It exits 1 on a `FAIL` line.

```
$ mmrc doctor
ok    config: ok
ok    state dir: ~/Library/Caches/mmrc writable
ok    daemon: running on ~/Library/Caches/mmrc/daemon.sock (8 slots, 0 in use)
ok    storage: cache 38 of 102 GiB (auto), 412 GiB free, tidied 23.4 GiB this week (3 dirs, 1,204 units)
warn  first runs: macOS checks each new program the first time it runs: 60 ms here, about 2 s for a `cargo test` with 34 test binaries. To skip the check, open System Settings > Privacy & Security > Developer Tools and switch on your terminal app (and the app your agents run in). mmrc never changes this itself.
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
      incremental: off here (the default): workspace crates build without incremental and every unit is cached and shared. `mmrc incremental cache-first` gives fast edits and keeps the cache
      dev: off here (the default): development builds are compiled as cargo asks. `mmrc dev fast` makes them compile faster
      target dir: ~/src/app/target
ok    store: ~/Library/Caches/mmrc/store (same device as the target dir)
ok    clone: copy-on-write clones work in ~/Library/Caches/mmrc/store
ok    RUSTC_WRAPPER: mmrc ("~/.cargo/bin/mmrc" from ~/.cargo/config.toml)
ok    build.rustc: mmrc's rustc link (~/.mmrc/libexec/rustc from ~/.cargo/config.toml): a cargo with an empty RUSTC_WRAPPER still compiles through mmrc
ok    runner: test binaries and rustdoc admitted (mmrc adds the runner and rustdoc per invocation)
ok    cargo: plain cargo runs through mmrc's shim (~/.mmrc/bin/cargo). Apps started from the GUI do not read login profiles
ok    feature variants: none (each package was built with one feature set)
```

What it checks:

- **This machine:** the config, the state dir, the daemon and its service, storage, and the rustc on `PATH`. Also
  VPNs, the kernel limits (macOS) and firewall rules (Windows).
- **Each peer:**
  - its link, how it is reached, and its version
  - whether its toolchain is ready, and whether it links the same way
  - what it takes of this machine's work and why ([mixed farms](#mixed-farms))
  - direct cables: an interface that is down or has no address, a missing Linux driver, an MTU of 1500
- **Each common platform:** where a command for it goes
  ([builds for other platforms](#builds-for-other-platforms)), or what would build for it here.
- **This project:** its target dir, the store it uses and whether clones work there. Also the rustc wrapper and
  `build.rustc` in effect, the test runner, and which `cargo` runs.
- **Hints:**
  - the top reason that compiles ran uncached
  - incremental compiles that cargo made
  - restores that are copies between drives
  - a different mmrc that talks to the daemon
  - packages built with several feature sets at one version, worst first. To unify them, see
    [`cargo hakari`](https://docs.rs/cargo-hakari).

## Common problems

| Problem | Solution |
|---|---|
| `mmrc: command not found` | Open a new terminal, or run `~/.mmrc/bin/mmrc`. Setup put that folder on `PATH`. |
| `mmrc status` shows no builds while one runs | Run `mmrc doctor` in the project. Another rustc wrapper or `MMRC_DISABLE=1` can bypass mmrc. |
| "N rustc processes ran outside mmrc" | A cargo there ran with an empty `RUSTC_WRAPPER` and with `RUSTC` set. Build without them. |
| A build seems stuck | Run `mmrc status --here`. It says what each unit waits for. |
| A build waits for a machine "as a placement rule says" | Run `mmrc send release` for this build, or `mmrc send auto` to turn the rule off. |
| A machine shows `lost` or `✕` in `mmrc top` | Run `mmrc doctor` on both machines. |
| `PIN needed` for a peer | Run `mmrc farm pin enter <machine>`. |
| The cable is connected, but the link is not `direct` | Run `mmrc doctor` on both machines. |
| A peer lacks the toolchain | Install it there with rustup, or set `accept_toolchain_installs = true` there. |
| Other machines cannot install this machine's Rust | It comes from Homebrew, nix or a distribution. Run `mmrc setup` to change to rustup. |
| macOS asks about a removable volume | Click **Allow**. macOS asks once on each Mac. |
| `unmanaged mode (…)` in cargo's output | The build continues without the cache. `mmrc doctor` gives the reason. |
| A target dir or an old build is gone | mmrc removed it to free space. Build again, and it comes from the cache. |
| Panic or debugger paths start with `/mmrc-src/` | That name stands for the checkout. See [sharing across checkouts](#sharing-across-checkouts). |
| Cargo waits for minutes without CPU use, before any compile | This is a rare lock problem in cargo. Stop it and run it again. See [limitations](#limitations). |
| Each compile fails with `could not execute process` and a path of mmrc | Somebody deleted mmrc before `mmrc uninstall`. Delete the `rustc-wrapper` and `rustc` lines that name mmrc from `$CARGO_HOME/config.toml`. |

For any other problem, run `mmrc doctor`. `mmrc farm log <machine>` prints the end of a machine's log.

# Notices on cargo's stderr

While a compile waits more than 5 s, the wrapper prints a line on cargo's stderr (also under
`--message-format=json`. Stdout is unchanged), then at most one every 30 s, then a closing
line when the wait ends:

```
mmrc: serde and 6 more: queued 12 s for a compile slot, 3 of 9, ~40 s. 8 of 8 slots busy, 4 builds. Nothing to do. This build will proceed. mmrc does the throttling
mmrc: serde: got a compile slot after 40 s (was 3 of 9, ~40 s)
```

One crate speaks for all of its build that wait for the same thing. Each line names it and how
many more wait, the wait so far and a fact about it, and ends with what to do. The
[agents guide](agents.md#notices) lists every line and its meaning. `notices = "off"` in the
config, or `MMRC_NOTICES=0` for one process, turns them off.

# Limitations

- **Files that rustc does not see.** The key covers the files and variables that rustc records. A proc
  macro or build script can read others, and a stale result is then possible. Put such a crate in
  `local_only`, or such a variable in `env_extra`.
- **Backtraces on macOS.** The debuginfo of a binary stays in the object files of the target dir that
  first built it. Backtraces and debuggers need that target dir.
- **PDB files on Windows.** A restored binary has the PDB of the target dir that first linked it. The
  PDB names that target dir and checkout.
- **Links on Windows.** Two MSVC links of one unit differ in a timestamp and a GUID. After a proc macro
  links again, the crates that use it miss the cache once.
- **Different platforms.** A Windows machine's units compile only on Windows peers. Units that load a
  proc macro need a machine that runs this host's programs. See [mixed farms](#mixed-farms).
- **`CARGO_HOME`.** Machines share registry and git units only when `CARGO_HOME` has the same path on
  each. A different path lowers the hit rate, and builds stay correct.
- **Compiles that mmrc does not cache:**
  - `-C split-debuginfo=packed`
  - compiles that write other files beside their outputs, such as `-C save-temps`, `-Z self-profile` and
    link maps
  - compiles with a `RUSTC_WORKSPACE_WRAPPER` other than clippy-driver
  - an rlib that contains a static library which only its source names, from a `-L` folder outside the
    target dir
- **`cargo gc` and pooled runs.** `mmrc cargo` records the use of packages in its own copy and merges it
  later. Until then, `cargo gc` can delete those packages as unused. `mmrc doctor` says so.
- **Cargo's package-cache lock.** Several cargo processes with one `CARGO_HOME` can, in rare cases, leave
  one asleep on `$CARGO_HOME/.package-cache-mutate`. This also happens without mmrc. Stop that cargo and
  run it again. A pooled run with its own `CARGO_HOME` never waits on that lock.

# Reference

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

## `mmrc run` and `mmrc build-script`

Cargo runs these two commands. Do not run them by hand.

`mmrc run <binary> [args]` is the target runner that the cargo shim and `mmrc cargo` add. A test binary waits for a
slot and gets `RUST_TEST_THREADS` set to its grant, unless you set it. Other binaries (`cargo run`) start at once. A
test binary that has run for a minute gives its slots to compiles and build scripts that wait for one. It then runs
beside them. At most half as many test binaries as there are slots do so.

`mmrc build-script` runs a build script when a slot is free. It sets `NUM_JOBS` and a jobserver bounded by its grant,
so its `cc`, `make` and `cmake` children fit the machine. Many builds can start the same script of a registry package
at once. Two of them run it, and the others wait for the stored result.

# The service and logs

- **Socket activation:** the service owns the daemon's listening socket (launchd or
  systemd), so connections queue in the kernel while the daemon starts or restarts. On Windows, the
  task starts the daemon at logon.
- **Without a service**, a wrapper that finds no daemon asks the service manager for one on demand (`launchctl`,
  `systemd-run --user`, Task Scheduler). So the daemon never inherits one agent's sandbox or limits.
  `MMRC_AUTOSTART=0` turns that off.
- **What a restart keeps**, each in the state dir:
  - the counters
  - which toolchains each peer had ready and on which mmrc build (a peer still on that build is used at once)
  - the `cache-first` units seen, placement's estimates and the janitor's records
  - how long each package's build script ran, and which checkouts built in each target dir
- **Logs:** the daemon logs to daily files `<state dir>/logs/daemon.log.<date>`, keeping 7, each
  capped at 50 MB. A repeated warning is logged at most once a minute. The level is the config's
  `log` (a `tracing` filter, default `info`), overridden by `MMRC_LOG`. `mmrc farm log local`
  prints the end of it.
