# mmrc

**mmrc, the multi-machine Rust compiler.** It compiles each Rust unit once, across every
checkout on a machine and every machine you own, and shares the result. It is a
`RUSTC_WRAPPER` plus a small daemon on each machine; cargo, your projects and your workflow
stay as they are.

```sh
cargo install --locked mmrc
mmrc setup                       # on each machine: shows its plan and asks once
mmrc farm invite                 # on one machine; on the others: mmrc farm join <code>
```

After that every `cargo` build goes through mmrc, and the machines of one farm compile for
each other. `mmrc top` shows the whole farm; the menu bar item (a tray icon on Windows and
Linux) shows it at a glance.

![mmrc top: three machines, one problem with its fix, and a build's jobs](docs/images/top.png)

The [user manual](docs/manual.md) describes every command and its output, the menu bar item,
and how mmrc decides where each compile runs. Coding agents read
[docs/agents.md](docs/agents.md) (`mmrc agents` prints it).

## Contents

- [What it does](#what-it-does)
- [Setup](#setup): [requirements](#requirements), [macOS](#macos), [Linux](#linux),
  [Windows](#windows), [what setup changes](#what-setup-changes),
  [where things live](#where-things-live)
- [Everyday use](#everyday-use)
- How-tos:
  [build a farm](#build-a-farm),
  [choose where compiles run](#choose-where-compiles-run),
  [VPNs and direct cables](#vpns-and-direct-cables),
  [fast edits with cache-first](#fast-edits-with-cache-first),
  [reuse build-script runs](#reuse-build-script-runs),
  [storage and cleanup](#storage-and-cleanup),
  [many agents at once](#many-agents-at-once),
  [mixed farms](#mixed-farms),
  [upgrade](#upgrade),
  [migrate from sccache](#migrate-from-sccache)
- [Troubleshooting](#troubleshooting)
- [Uninstall](#uninstall)
- [Security and the threat model](#security-and-the-threat-model)
- [Limitations](#limitations)
- [Configuration reference](#configuration-reference): [config file](#the-config-file),
  [environment](#environment), [commands](#commands)
- [Contributing](#contributing), [License](#license)

## What it does

- **Caches every crate type**: libraries, binaries, tests, proc macros, build scripts and
  dylibs, keyed by everything rustc reads. A unit compiled in one target dir is restored as a
  copy-on-write clone into every other target dir on the machine: other checkouts, worktrees
  and branches of the same project included. The runs of registry and git packages' build
  scripts (the C and C++ that `aws-lc-sys`, `libsqlite3-sys` or `zstd-sys` compile) are
  stored and restored too.
- **Compiles each unit once**: when several cargo runs (coding agents, worktrees, CI jobs)
  need the same unit at the same time, one rustc compiles it and the rest wait for its result.
  Cargo's pipelining still works: the others get the metadata as soon as the first writes it.
- **Spreads work over your machines**: units compile on another machine of your farm when
  they finish sooner there, over TLS, on the local network, a VPN or a Thunderbolt or USB4
  cable. Each unit compiles once across the farm. Machines of any OS and CPU can be mixed; a
  unit only goes where it produces the same output.
- **Builds and tests for any platform**: `cargo test --target x86_64-unknown-linux-gnu` on a Mac
  runs on the farm's Linux machine and prints here. Without one mmrc says so and
  cross-compiles with the tools you have
  ([how](docs/manual.md#builds-for-other-platforms)).
- **Keeps the machine usable**: one cap on compiles, build scripts, tests and rustdoc for
  the whole machine, measured against cores and free memory, however many cargos run. Built
  for hundreds of uncoordinated agents on one box.
- **Never breaks a build**: if the daemon is missing, restarting, slow or confused, the build
  carries on as plain cargo would. Failed compiles are never cached.
- **Looks after itself**: storage on the drive you choose, a cache sized from the disk, old
  target dirs and superseded units tidied away, machines upgrading each other, and a daemon
  that restarts or upgrades without failing a build.
- **Shows and runs the farm**: `mmrc top` and the menu bar item show every machine with its
  OS and CPU, jobs, slots, CPU, memory, disk, cache and build progress, and each problem with
  its fix. From them (or `mmrc farm`) you can pause a machine, cancel a job, change its
  slots, tidy or clear its cache, restart it and upgrade it.

# Setup

## Requirements

On every machine:

- **Rust through [rustup](https://rustup.rs).** A peer that lacks the exact toolchain of a
  build is asked to install it with rustup, side by side, so all of them build alike. Rust from
  Homebrew, nix or a distribution works, but only that machine compiles its own work (setup
  offers to switch Homebrew's rust to rustup's).
- **A C compiler and linker**, as Rust needs anyway.
- **Nothing else by hand.** Setup's plan includes the tools builds often need and the machine
  lacks (`cargo-nextest`, what builds for other platforms), see
  [missing tools](docs/manual.md#mmrc-install).
- **arm64 or x86_64**, on macOS, Linux or Windows ([experimental](#windows)), in any mix.

The three commands at the top are the whole install. `cargo install` puts `mmrc` and
`mmrc-trampoline` (a small helper build scripts run through) in cargo's bin dir. `mmrc setup`
checks the machine, prints everything it will do and asks once (`Go ahead? [Y/n]`).

```sh
mmrc setup --dry-run                      # print the plan, change nothing
mmrc setup --yes                          # apply without asking (scripts, provisioning)
mmrc setup --storage /Volumes/Big         # keep the cache on a bigger drive
mmrc setup --storage /mnt/big --build-dir # ...and cargo's intermediate build files too
```

Open a new terminal afterwards so the new `PATH` applies, then run `mmrc doctor`: it checks
everything and prints a fix for each problem.

## macOS

- **Tools:** the Xcode Command Line Tools (`xcode-select --install`) or Xcode.
- **Service:** a launchd agent, `~/Library/LaunchAgents/dev.mmrc.daemon.plist`, that owns the
  daemon's socket, so builds queue in the kernel while the daemon starts or restarts.
- **Menu bar item:** started at login (see [the manual](docs/manual.md#the-menu-bar-item)).
- **Kernel limits:** setup offers to raise `kern.ipc.somaxconn` to 1024 and `kern.maxproc` /
  `kern.maxprocperuid` for many parallel builds. This asks for `sudo` once and installs
  `/Library/LaunchDaemons/dev.mmrc.sysctl.plist` to apply them at boot.
- **External drives:** with the cache on an external drive, macOS asks once whether mmrc may
  use it (a "would like to access files on a removable volume" dialog). Click Allow. Setup signs
  mmrc with a signing identity of this Mac's own, made the first time, so that one Allow holds
  across later upgrades.
- **First runs:** `mmrc doctor` measures whether macOS checks each new program the first time
  it runs (about 60 to 75 ms per test binary or build script after each rebuild). When it does,
  it says how to skip the check: System Settings > Privacy & Security > Developer Tools, with
  your terminal app (and the app your agents run in) switched on. mmrc never changes that
  setting.

## Linux

- **Tools:** your distribution's `gcc` or `clang` (`build-essential` on Debian and Ubuntu).
- **Service:** a systemd user service and socket, `~/.config/systemd/user/mmrc.socket` and
  `mmrc.service`. systemd is required; on WSL, turn it on in `/etc/wsl.conf` (`[boot]`,
  `systemd=true`).
- **Machines nobody logs in to** (a build server): setup turns on lingering, so the service
  runs without a login session. Where that needs an administrator, setup and doctor say so:
  `sudo loginctl enable-linger $USER`.
- **Tray icon:** on desktops that show StatusNotifierItems (KDE, GNOME with the AppIndicator
  extension, most panels). Setup writes its autostart entry wherever the machine offers a
  desktop session, also when run over ssh.
- **Thunderbolt or USB4 cables:** the `thunderbolt_net` module and the interface up (see
  [VPNs and direct cables](#vpns-and-direct-cables)).

## Windows

Windows support is experimental: it is written and linted, but has had little use on real
machines. Reports are welcome.

- **Tools:** the Visual Studio Build Tools with the C++ workload, as rustup asks for. The MSVC
  toolchains (`*-pc-windows-msvc`) are supported.
- **Service:** a per-user Task Scheduler task, `\mmrc\daemon`, started at logon; no
  administrator rights. The daemon runs from a copy of `mmrc.exe`
  (`%LOCALAPPDATA%\mmrc\bin\mmrc-daemon.exe`), so `cargo install` can replace `mmrc.exe`
  while it runs; the daemon restarts on the new binary.
- **PATH:** setup puts `%USERPROFILE%\.mmrc\bin` (the cargo shim, the rustdoc link and
  `mmrc.exe`) first on your user `PATH`, which cmd, PowerShell, ssh sessions and apps
  started from the desktop all read. Windows puts the machine's `PATH` before the user's: a
  `cargo` on the machine's `PATH` still comes first, and setup and doctor say so.
- **Firewall:** Windows Defender Firewall blocks connections into the farm port until a rule
  allows them. Setup offers two rules, `mmrc-farm` for the farm port and `mmrc-daemon` for the
  daemon's program (one administrator prompt). Without them the machine still sends its
  compiles and joins farms; other members can't reach it to send it theirs.
- **Tray icon:** in the notification area, started at logon.
- **Arm64 and x64:** Windows on Arm runs x64 and x86 programs, so it can take the units of
  an x64 machine that load proc macros (see [mixed farms](#mixed-farms)).

## What setup changes

Each change is in the plan setup shows; `mmrc uninstall` undoes them, and names what it
leaves (see [Uninstall](#uninstall)).

- **The service** for the daemon, started at login (launchd, systemd `--user`, Task
  Scheduler).
- **`$CARGO_HOME/config.toml`** (backed up first):
  - `build.rustc-wrapper` = the absolute path of the installed `mmrc`, never a bare name, so
    another `mmrc` on some agent's `PATH` can't talk to this daemon. An existing wrapper
    (sccache) is replaced only if you agree.
  - `build.rustc` = `~/.mmrc/libexec/rustc`, a link to mmrc kept off `PATH`, so a cargo run
    with an empty `RUSTC_WRAPPER` still compiles through mmrc. Run as `rustc`, mmrc finds the
    real rustc as cargo would (rustup's `RUSTUP_TOOLCHAIN`, so `+toolchain` and
    `rust-toolchain.toml` keep working). Only where your rustc is rustup's: cargo would not
    notice an upgrade of any other rustc behind the link. A `build.rustc` of your own is left
    alone.
  - `[profile.dev] incremental = false`, so workspace members are cached too (see
    [cache-first](#fast-edits-with-cache-first)).
  - an `include` of `mmrc-include.toml` beside it, which includes `<state dir>/cargo-jobs.toml`,
    where the daemon keeps `build.jobs` at this machine's slots plus the serve slots of the
    peers it sends to and a third more of those, so one build can keep the farm full. While
    several builds run, one that starts gets fewer, down to half this machine's slots. A `jobs`
    you set yourself wins. Cargo reads includes from 1.94 on; an older one (a pinned toolchain)
    ignores them and runs as many jobs as this machine has cores.
- **The cargo shim**: `~/.mmrc/bin/cargo`, a link to mmrc, put first on `PATH` by a marked
  block in your login profile and the files non-login shells read (`~/.zprofile`,
  `~/.zshenv`, `~/.bash_profile` or `~/.profile`, `~/.bashrc`, fish's `conf.d`, nushell's
  `config.nu`), or on Windows by your user `PATH`. It runs the next `cargo` on `PATH`
  (normally rustup's) and makes mmrc the runner for test binaries and rustdoc, so they share the machine's slots. `mmrc`
  itself goes in the same dir.
- **[Fast development builds](#fast-development-builds)** (`mmrc dev fast`), unless this machine
  has a choice already. No project is changed.
- **The menu bar item or tray icon** at login.
- **The farm:** a machine in no farm starts one of its own. On a network an admin marked
  private, setup offers to join the farm there.
- **Other members' targets:** with a rustup toolchain, setup offers to add the std of other
  members' hosts (`rustup target add`), so their units can compile here.
- **A pointer for coding agents**, in each agent instruction file that exists:
  `~/.claude/CLAUDE.md`, `~/.codex/AGENTS.md`, `~/.gemini/GEMINI.md`,
  `~/.config/opencode/AGENTS.md`, `~/.config/amp/AGENTS.md`, `~/.config/goose/.goosehints`
  and `~/.codeium/windsurf/memories/global_rules.md`.
- **macOS:** the kernel limits; **Windows:** the firewall rules.

Setup is safe to re-run and never downgrades anything. `--ask-each` asks before each change
instead of once, and `--join-token <token>` joins a farm as part of it.

## Where things live

| | macOS | Linux | Windows |
|---|---|---|---|
| state dir (`MMRC_DIR`): store, pools, logs, socket | `~/Library/Caches/mmrc` | `$XDG_CACHE_HOME/mmrc`, else `~/.cache/mmrc` | `%LOCALAPPDATA%\mmrc` |
| config (`MMRC_CONFIG`) | `~/.config/mmrc/config.toml` | `$XDG_CONFIG_HOME/mmrc/config.toml`, else `~/.config/mmrc/config.toml` | `%APPDATA%\mmrc\config.toml` |
| what setup changed (for `mmrc uninstall`) | `~/Library/Application Support/mmrc` | `$XDG_STATE_HOME/mmrc`, else `~/.local/state/mmrc` | `%APPDATA%\mmrc\setup` |
| service | `~/Library/LaunchAgents/dev.mmrc.daemon.plist` | `~/.config/systemd/user/mmrc.socket`, `mmrc.service` | Task Scheduler `\mmrc\daemon`; its definition in `%LOCALAPPDATA%\mmrc\service` |
| cargo shim, rustdoc link, `mmrc` | `~/.mmrc/bin` | `~/.mmrc/bin` | `%USERPROFILE%\.mmrc\bin` |
| rustc link (`build.rustc`) | `~/.mmrc/libexec/rustc` | `~/.mmrc/libexec/rustc` | `%USERPROFILE%\.mmrc\libexec\rustc.exe` |
| menu bar item or tray icon at login | `~/Library/LaunchAgents/dev.mmrc.menubar.plist` | `$XDG_CONFIG_HOME/autostart/mmrc-menubar.desktop` | `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, value `mmrc menubar` |

The daemon's socket is `<state dir>/daemon.sock` unless `MMRC_SOCKET` says otherwise. Its
logs are daily files in `<state dir>/logs/`, seven kept. `mmrc config` prints the paths in use.

# Everyday use

Nothing changes: run `cargo build`, `cargo test`, `cargo clippy` as always, in as many
checkouts, worktrees and terminals as you like. While a compile waits more than 5 s, cargo's
output shows a line starting with `mmrc:` saying why and what to do, which is almost always
nothing:

```
mmrc: serde: queued 12 s for a compile slot, 3 of 9, ~40 s; 8 of 8 slots busy, 4 builds; nothing to do; this build will proceed — avoid starting more builds in parallel
```

A `check`, `clippy`, `test`, `bench`, `run` or `nextest run` started while another cargo builds
the checkout builds in a pooled target dir instead of waiting for it, and says so; `build` and
`doc` wait ([how](docs/manual.md#plain-cargo-the-shim-and-the-pool), and `[cargo] when_busy`).

To look:

```sh
mmrc status                # this machine: slots, queue, builds, storage, rules, peers
mmrc status --here         # this checkout's builds right now, and what each unit waits for
mmrc doctor                # everything checked, with a fix for each problem
mmrc top                   # the whole farm, live
mmrc farm status           # the same, once
```

`mmrc cargo <args>` runs cargo in a warm target dir leased from a pool for this checkout, so
parallel runs in one checkout never wait on cargo's target-dir lock (outputs are in the
leased dir: use `mmrc cargo run` and `mmrc cargo test`).

The [manual](docs/manual.md#commands) shows each command's output and what it means.

## The menu bar item

![The menu while three builds run, with the submenu of one of them](docs/images/menu.png)

*The menu while three builds run, with the submenu of one of them (demo data).*

The icon is two meshed gears: this machine is the large one in front, the rest of the farm the
small one behind. A gear is solid while its machines compile, the large one only halfway up while
at least half of this machine's cores are free. A badge marks a problem, compiles waiting for a
chosen machine, an update or a placement rule; faint gears crossed out mean the daemon is not
running.

| ![](docs/images/icon-idle.png) | ![](docs/images/icon-some.png) | ![](docs/images/icon-here.png) | ![](docs/images/icon-here-farm.png) | ![](docs/images/icon-idle-problem.png) | ![](docs/images/icon-here-waiting.png) | ![](docs/images/icon-idle-upgrade.png) | ![](docs/images/icon-here-farm-rule.png) | ![](docs/images/icon-down.png) |
|:-:|:-:|:-:|:-:|:-:|:-:|:-:|:-:|:-:|
| idle | compiling here | busy here | here and on the farm | a problem | compiles waiting | update | a rule | not running |

The menu says what builds now, how far each build is and about when it is done, or what it waits
for; how busy each machine is; the time mmrc saved, day by day, what came from the cache and the
disk it uses; and what is wrong, with the command that fixes it right under it. Each row opens a
submenu with more about it and what you can do: build a project first, pause a machine or have it
compile less at once, clean up. **Compile On** sets [placement rules](#rules-for-a-while-mmrc-send).
On Windows and Linux the same menu comes from a tray icon. Every row is described in the
[manual](docs/manual.md#the-menu-bar-item).

# How-tos

## Build a farm

Machines that share work form a **farm**: machines that know each other's keys and talk over
TLS on the farm port (`farm_port`, default 47811). The first machine set up starts a farm of
its own.

1. **On a machine of the farm:** `mmrc farm invite` prints a one-use join code, open for 10
   minutes, and the `--at` addresses to reach this machine by.
2. **On the new machine** (set up with `mmrc setup`): `mmrc farm join <code>`. On the same
   network it finds the inviting machine by itself; from elsewhere add `--at <host>:<port>`
   as the invite prints. The menu's **Add a Machine…** (under **More**) runs `mmrc farm invite` in a terminal.
3. **Check it:** `mmrc farm members` lists the farm, `mmrc farm status` every machine and its
   state, and `mmrc doctor` explains any that isn't `up`.

Members find each other on the local network by themselves (Bonjour); once one has reached
another it remembers the address. `mmrc farm add <host:port>` gives a member's address by hand.

**Private networks: joins without a code.** An admin can mark the network it is on private:
`mmrc farm network private`. A fresh machine set up on that network offers to join the farm
without a code (setup asks, or run `mmrc farm join`; both show the farm's key and what joining
lets its admins do), as a worker; admins see it in `mmrc status` and the menu until one runs
`mmrc farm ack`. Networks are told apart by their router; VPNs, tunnels and bridges never count
as private. A Windows machine can join this way, but can't tell networks apart: mark them on, and
join through, a macOS or Linux admin.

**Roles.** The first machine and machines joined by code are **admins**: they invite, add and
remove members, mark networks and upgrade other machines. Machines joined on a private network
or with a token are **workers**: they send and serve work. `mmrc farm remove <machine>` takes a
machine out: only an admin brings it back (`restore`, or a new invite), not a token it holds or a
private network, and the removal names what else would let it in under a new key. `mmrc farm
leave` takes this machine out. The farm's network secret changes when one leaves.

**CI and short-lived machines.** `mmrc farm token create [--ephemeral] [--expires 30d]` prints
a token; `mmrc setup --join-token <token>` (or `MMRC_JOIN_TOKEN=<token> mmrc setup --yes`)
joins with it. Ephemeral members are dropped after 24 hours unseen; `mmrc farm token revoke
<id>` ends a token.

**A PIN per machine.** `mmrc farm pin set` asks for a PIN of 6 or more digits. Until another
member proves it once (`mmrc farm pin enter <machine>` there), this machine serves it nothing.
Five wrong tries a minute lock that member out for a minute, doubling up to an hour; after 20 in
an hour, from all members together, no one can prove it for the rest of the hour. `mmrc farm pin
off` removes it.

One `cargo build` then spreads across every machine: cargo's `-j` follows the farm's slots,
recounted every few seconds as machines come and go, and each unit goes where it finishes
soonest.

## Choose where compiles run

By default mmrc decides per unit: here while a slot is free, on a peer when the peer finishes
it sooner (the [manual](docs/manual.md#how-placement-decides) explains how). You can narrow
that three ways.

### For one build: `MMRC_SEND_TO` and `MMRC_LOCAL_COMPILES`

| Setting | Per build | Values |
| --- | --- | --- |
| `send_to` | `MMRC_SEND_TO` | peers by the name `mmrc top` shows, or by label, comma-separated (default: all) |
| `local_compiles` | `MMRC_LOCAL_COMPILES` | `"all"` (default), a count `N`, or `0` |

```sh
# This build: everything a peer can take goes to the desktop.
MMRC_SEND_TO=desktop MMRC_LOCAL_COMPILES=0 cargo build

# This build: at most 2 compiles here, the rest to any peer labelled "ci".
MMRC_SEND_TO=ci MMRC_LOCAL_COMPILES=2 cargo build
```

- `MMRC_SEND_TO` alone only narrows where the overflow goes: a build that fits here still
  compiles here.
- `local_compiles = 0` sends every unit a chosen peer can take; `N` keeps at most N compiles
  here at once. The unit waits for a chosen peer rather than take a local slot.
- Work that can't leave compiles here at once: cache hits, build scripts, and units no chosen
  peer can take (a link the peer makes differently, proc macros for another host, a toolchain
  the peer lacks).
- A name that matches no peer, or a bad value, is said once on the build's stderr. The same
  keys in the config set this machine's default.

### Rules for a while: `mmrc send`

To keep this machine free for two hours, or build one repository on the desktop only, set a
placement rule, from the command line or the menu's **Compile On** submenu:

```sh
mmrc send desktop --for 2h        # everything goes to desktop; nothing compiles here
mmrc send desktop --here          # desktop and this machine, nothing else
mmrc send ci                      # every other machine labelled "ci"
mmrc send here --until 18:00      # this machine only (nothing is sent), until 18:00
mmrc send desktop --dir .         # only builds under this folder
mmrc send                         # what is in force here, until when, and what waits
mmrc send release                 # let the waiting builds compile here
mmrc send auto [--dir <path> | --all]   # back to automatic
```

```
$ mmrc send
this machine: desktop only, until 17:31 (2h left)
serving: this machine takes no work from others until 17:31 (--keep-serving keeps it serving)
```

- **How long:** `--for 90m`, `2h`, `1h30m` or `1d` (a bare number is minutes), `--until 18:00`
  or `--until tomorrow` (06:00), or until you change it. The end is a clock time, so it
  survives sleep and restarts.
- **Where:** machine-wide, or per folder (`--dir`): a build matches when its directory or
  target dir is under the folder, the deepest folder winning. A build's own variables come
  first, then a folder rule, then the machine-wide rule, then the config.
- **Serving:** while a rule leaves this machine out, it takes no work from other machines
  either (they show it as "not taking work until 17:31"); `--keep-serving` keeps it serving.
- **Waiting:** under a rule a unit waits for a chosen machine rather than compile here. When
  none can take it (offline, another toolchain or mmrc, a unit it can't build), the build's
  stderr says so at once, a notification comes once per cause, and the menu offers **Compile
  Them Here** and **Turn Rule Off**:

  ![The menu while compiles wait for an offline machine](docs/images/menu-waiting.png)

- Rules are this machine's, kept in its state dir (`placement.json`), never in a repository.
  `mmrc send --json` prints them for scripts.

### Pause a machine

`mmrc farm serve <machine> off` stops a machine taking other machines' compiles (its running
ones finish); `mmrc farm send <machine> off` keeps its own compiles there. Both persist until
turned on again. The menu's **Pause Work from Other Machines** and `s` / `x` in `mmrc top` do the same.

## VPNs and direct cables

**VPNs.** Members on different networks reach each other over any VPN they share, with
nothing to configure: Tailscale (and Headscale), NetBird, ZeroTier, Cloudflare WARP,
WireGuard, OpenVPN, Nebula, Netmaker, or a VPN connection of the system's own. Each member
tells the others its VPN addresses (and its Tailscale MagicDNS or NetBird name); they are
tried after the addresses on the network the machine is on. Where the `tailscale`, `netbird`
or `zerotier-cli` command is installed, members also find each other among the machines that
VPN lists. To join from elsewhere, give the member's VPN name or address: `mmrc farm join
<code> --at desktop.example.ts.net`. `mmrc doctor` and `mmrc status` say which VPNs this
machine is on and how each member is reached (local network, cable or VPN, and for Tailscale
whether it relays). Over a metered link (`metered`), mmrc compresses harder and charges each
MB shipped in its placement.

**Thunderbolt and USB4 cables.** A cable between two machines is a farm link. Plug it in;
there is nothing to set up. Each end gets link-local addresses on its Thunderbolt Bridge
(macOS), `thunderbolt0` (Linux) or Thunderbolt/USB4 networking adapter (Windows), the two find
each other on the cable, and sessions and remote compiles go over it while it is in. Pull it
and they move to the next way at once; plug it back and they return within seconds.

- `mmrc top` shows the link in its LINK column (`direct`, `local`, `vpn`, `routed`).
- A member whose connection arrives on the cable is not asked for this machine's PIN.
- **Linux** needs the interface up: `sudo modprobe thunderbolt_net` and `sudo ip link set
  thunderbolt0 up`, with IPv6 on for its link-local address. `mmrc doctor` says what is
  missing.
- **Jumbo frames** (MTU 9000) on both ends raise throughput. mmrc never changes network
  settings; `mmrc doctor` prints the command for each end when the MTU is 1500.
- **More than two machines:** every machine must reach every other one: cable each pair, or
  join them through a Thunderbolt Bridge. mmrc never passes a job through a third machine, and it
  uses TCP over a cable, not RDMA.

## Fast development builds

`mmrc dev fast`, which setup turns on, compiles what cargo builds in its `debug` dir (`build`,
`check`, `clippy`, `test`, `run`) for the shortest wait. It holds for every project on the
machine, with the project's own compiler and without a change to the project:

- **Threads.** rustc's front end, one thread in a stable Rust, runs on up to eight while the
  machine has free cores, and on one when it has none. mmrc's own library compiles in 11 s
  instead of 37 s this way.
- **No optimizing of your own crates.** A project that raises its dev profile's `opt-level`
  gets 0 for the workspace's crates. Where a package's tests then run for longer than the
  compiler saves, mmrc measures that and compiles the package a level up. Dependencies and proc macros keep their level: they
  compile once and run often. A crate with a level of its own in the project
  (`[profile.dev.package.<crate>]`) keeps it too.
- **Debug info for backtraces only** (`line-tables-only`). A debugger then shows lines, not
  variables: `debug=keep` keeps what the project has.

Release builds (`--release`, `cargo publish`, `cargo install`) and profiles with a name of
their own are never touched.

```sh
mmrc dev                                      # the mode here and why
mmrc dev fast                                 # for this machine's builds
mmrc dev fast --dir ~/src/app                 # for the builds under that directory
mmrc dev fast opt-level=1 opt-level.codec=3   # another level, and one crate's
mmrc dev off --dir ~/src/app                  # as cargo asks
mmrc farm dev all fast                        # on every machine of the farm
MMRC_DEV="fast debug=full" cargo test         # one build
```

The settings are `opt-level`, `opt-level.<crate>`, `debug` and `threads=on|off`. The threads
are an unstable option of rustc, which mmrc opens for that option alone: unstable features stay
refused as a stable compiler refuses them. A crate's key names no number of threads,
so fast builds are cached and shared like others; the first one after switching compiles
everything once. If the compiler crashes with several threads, mmrc compiles that crate again
with one.

## Whole commands on idle machines

While compiles wait for a slot here, `cargo check` and `cargo clippy` run on an idle machine of the
same platform. Tests do too where you say so:

```sh
mmrc offload                              # what goes from here, and why
mmrc offload tests --dir ~/src/app        # cargo test and nextest run go too
mmrc offload off                          # every command runs here
MMRC_OFFLOAD=off cargo check              # one command
```

A command that fails there runs here as well, and the result here counts. If the other machine
lacks a tool or library the build needs, mmrc says which and offers to
[install it there](docs/manual.md#missing-on-another-machine). Choose `tests` only for
tests that need nothing of this machine, such as a local database or files outside the checkout.
[The manual](docs/manual.md#mmrc-offload) lists what always stays.

## Fast edits with cache-first

Incremental compilation makes an edit to your own crates rebuild several times faster (on a
67-crate workspace, an edit to a crate most others use went from 213 s to 26 s), but its
outputs can't be cached: they differ from a non-incremental compile's. Cargo only builds
workspace and path crates incrementally; registry and git dependencies are cached either way.
Setup writes `incremental = false` into cargo's dev profile, and mmrc has two modes for your
own crates:

- **`off`** (the default): they build without incremental, so every compile is cached and
  shared, and a fresh worktree or target dir builds from the cache.
- **`cache-first`**: each workspace unit is looked up in the cache (this machine's store and
  the peers') and used on a hit. On a miss it compiles here with incremental on and is not
  stored. A fresh worktree gets what the cache has (from builds with the mode off: CI, other
  machines), and the edit loop gets incremental speed.

```sh
mmrc incremental                              # the mode here and why
mmrc incremental cache-first --dir ~/src/app  # for the builds under that directory
mmrc incremental cache-first                  # for this machine's builds
mmrc incremental default --dir ~/src/app      # remove that directory's choice
MMRC_INCREMENTAL=off cargo build              # one build
```

`incremental = "cache-first"` in the config sets the machine's default, and
`incremental_populate = true` stores a crate's first miss so later fresh worktrees hit it.
Keep cargo's own `incremental = false`: a compile cargo itself makes incremental runs uncached
in either mode, and `mmrc doctor` says so when those dominate.

## Reuse build-script runs

The build scripts of registry and git packages (their packages under `$CARGO_HOME/registry`
or `$CARGO_HOME/git`) are looked up before they run. A run is keyed by the script binary, the
variables cargo gives it, the C toolchain's variables (`CC`, `CFLAGS`, `CPATH`, `CMAKE*`,
`PKG_CONFIG*` and the rest) and tools on `PATH`, the CPU's features, the SDK and OS build, the
variables in `env_extra`, and the files and
variables the run declared with `rerun-if-changed` and `rerun-if-env-changed`, and the contents
of what other build scripts built and handed to it (`DEP_*`). Its `OUT_DIR` and output are stored
with the target dir's paths taken out and put back on restore.

- A run is served only after a second run in another target dir gave the same result; a
  script whose runs differ (a timestamp, say) always runs, as does one whose output names a
  path outside its package, the target dir and `CARGO_HOME`, or that is handed such a path by
  another build script.
- What the folders named by `CPATH`, `LIBRARY_PATH`, `PKG_CONFIG_PATH`, `CMAKE_PREFIX_PATH`
  (and CMake's other search paths) and
  the `-I`, `-isystem`, `-L` and `-F` of `CFLAGS`, `LDFLAGS` and the like hold is keyed too: after
  a header or library there changes, the scripts run again. A small folder counts by its files'
  contents, a large one by their names, sizes and times.
- Your own packages' build scripts always run, as do those of packages in `local_only`.
- Stored runs share the store, its budget and the farm (which needs the same `CARGO_HOME`
  path, host tools and CPU features on both machines).
- `mmrc status` shows `scripts  12 restored, 4 ran, 2 verified`; `cache_build_scripts = false`
  turns it off.

## Storage and cleanup

All of mmrc's bulky data (the store, the `mmrc cargo` pools and peers' scratch dirs) lives in
one folder per machine: the state dir, or a `mmrc` folder in the folder or drive you choose.

```sh
mmrc setup --storage /mnt/big-disk               # move mmrc's storage there
mmrc setup --storage /mnt/big-disk --build-dir   # and cargo's intermediate files too
```

- `--storage` records `storage = "<dir>"` in the config, makes `<dir>/mmrc` (private, marked
  as mmrc's) and moves what is there now, verifying each file before the old copy goes.
- `--build-dir` puts cargo's intermediate files for every workspace in
  `<dir>/mmrc/build/{workspace-path-hash}` through an optional `include` that
  `$CARGO_HOME/config.toml` leads to (cargo 1.94 or newer reads it; an older one builds in
  `./target`); final binaries stay in each project's `./target`. With the drive
  unplugged cargo skips the include and builds in `./target`; compiles run uncached until the
  drive is back.
- Clones need one volume: a restore into a target dir on another drive is a copy, and
  `status` says how much was copied that way this week, with the fix.

**Space is managed by itself:**

- **The store** keeps the most recently used entries within `cache_size_gb`, by default
  `min(max(10% of the volume, 50 GiB), 25% of the volume)`. Below `min_free_bytes` (10 GiB)
  free it shrinks and stores nothing new.
- **Older builds go by themselves** from the storage folder and from every target dir mmrc built
  in, wherever it is: a cached result or a unit as soon as a newer build takes its place, a
  unit no build used for a day, a build dir
  not built for a week, a target dir an hour after its worktree was deleted. On a nearly full
  drive, sooner. Building again compiles nothing it would have found done.
- **With a storage folder**, its store, pools and build dirs, and the target dirs mmrc built in
  elsewhere on its drive, share one budget:
  `min(storage_share of the drive, what they hold + free - 15% of the drive)`, at least 5% of
  the drive; `storage_share` is 50% unless set (5 to 95). The store's part never goes above
  `cache_size_gb` when that is set.
  Over it, mmrc frees the cheapest bytes first: build dirs of deleted worktrees, then those not
  built for a day, then superseded units, then the store's coldest entries, then build dirs
  idle an hour, and last units no recent build used. A running build is never touched.
- **The daily tidy pass** removes target dirs whose worktree is gone (after a day idle), any
  target dir idle 30 days, superseded units unused for a day, and toolchains mmrc installed
  itself after 30 days unused (yours never). A build mmrc had no part in counts as use, and a
  dir that held your own files before cargo built in it is never removed.
- **Builds don't fill the drive**: with less than 10% of it free, mmrc reclaims target dirs it has
  built in that have been idle a day, with less than 5% those idle an hour. While that is not
  enough, fewer compiles that write there run at once, down to one: builds go on, only slower,
  and `mmrc status` says so.
- **A storage drive that is unplugged or hangs** holds up no build: compiles that need it run
  uncached until it answers again.

**Clean up by hand:**

```sh
mmrc clean            # empty every store and remove the pools of deleted checkouts
mmrc farm tidy local  # run the tidy pass now
```

`mmrc clean` empties the cache for every build on this machine (builds recompile, then cache
again); running cargo processes keep their pool slots. `status` shows the storage line:

```
storage    cache 38 of 102 GiB (auto), 412 GiB free; tidied 23.4 GiB this week (3 dirs, 1,204 units)
```

`encrypt_cache = true` encrypts the store on disk; see the
[manual](docs/manual.md#encryption-at-rest).

## Many agents at once

mmrc is built for many uncoordinated cargo runs on one machine: agents, worktrees, CI.

- **One cap for the machine.** Every compile, build script, test binary and rustdoc takes a
  slot from one pool of `cores` tokens, however many cargos run. A compile is admitted only
  while memory allows (a reserve of 12.5% of RAM, at most 4 GiB, after what running compiles
  are expected to grow by); small ones pass one that waits for memory. On a Mac, half the
  memory of idle programs counts as free while there is plenty and nothing was swapped out; on
  Linux half of it does with swap (not on a spinning disk), up to a third of the free swap, or
  of what a cgroup's swap limit leaves (none of the last 4 GiB), while little of it comes back.
- **One folder first.** `mmrc priority <folder>` gives the builds in that folder three of every
  four slots that free up on this machine ([manual](docs/manual.md#mmrc-priority)).
- **One compile per unit.** Builds that need the same unit share one compile; the others wait
  for it (`waiting 12 s for an identical compile led by …`).
- **Tests keep their pace.** Compiles run at a lower CPU priority than the tests and programs
  beside them, so a test with a time limit isn't starved by a build.
- **Fair queues.** A compile other builds wait on goes first; then a build with a single
  compile outstanding (an edit-compile-test loop); then the build served least recently.
- **Stuck leaders are replaced.** A compile stopped for 10 s or idle for 2 minutes hands its
  unit to one of the builds waiting on it.
- **Agents know the rules.** Setup points each coding agent at `mmrc agents`
  ([docs/agents.md](docs/agents.md)): build normally, read `mmrc:` lines, check with `mmrc
  status --here`, and leave the machine's settings to you.

`MMRC_DISABLE=1` is the one way to run rustc outside mmrc, uncached and uncapped. Clearing
`RUSTC_WRAPPER` still compiles through mmrc's `build.rustc`, and rustc processes started
outside mmrc (with `RUSTC` set too, say) are found, counted against the slots and named as a problem.

## Mixed farms

Peers of any OS and CPU can share a farm. A unit goes to a peer only where it produces the
same output:

- **The same host triple** takes a unit when it has exactly the unit's toolchain (installed
  with rustup when asked, side by side), and for a unit that links, the same C compiler,
  linker and SDK versions.
- **Another host triple** (another CPU or OS) takes units that load no proc macro when it has
  a rustup toolchain of the same release and commit with the unit target's std; it compiles
  them with an explicit `--target`, so the output is the same as here.
- **Proc-macro users** compile only on a machine that runs this host's programs: a Mac with
  Rosetta 2 for an Intel Mac, Linux with qemu-user in `binfmt_misc`, Windows on Arm for x64.
  Such a peer says so and installs this host's toolchain side by side.
- **Windows** machines' units compile only on Windows peers. A macOS or Linux machine's
  dependencies (registry and git crates) that link nothing and carry no debuginfo compile on a
  Windows peer (`cargo check`, clippy, or `[profile.dev.package."*"] debug = false`).
- **Linking** across hosts: units that link with the toolchain's own `rust-lld` (wasm, UEFI,
  bare metal), and Apple-target units between Macs of different architectures with the same
  Xcode.
- **Codegen backends** (Cranelift, say) and LLVM plugins: such units are cached and compile
  only on the machine that asked.

`mmrc status` and `mmrc doctor` show, per peer, what it takes and why, with the fix (`takes
every compile (the same host)`, or a toolchain to install there). The
[manual](docs/manual.md#mixed-farms) has the details.

## Upgrade

```sh
cargo install --locked mmrc        # on any machine; the daemon picks it up by itself
```

- **The daemon hands over.** A daemon whose binary is replaced starts the new binary itself
  and hands it the listening socket and its lock. The new daemon accepts within a second; the
  old one lets its running compiles finish and exits. Builds carry on throughout.
- **Machines upgrade each other.** A machine that meets a member with an older mmrc upgrades
  it to its own. By hand: `u` on a machine in `mmrc top`, `mmrc farm upgrade <machine>`, or the
  menu's **Upgrade** command. The same OS and CPU get the binary copied; another gets `cargo
  install mmrc --version <yours> --locked` run there (or, for a development build, the source
  of its commit). It takes compiles meanwhile, unless the two versions' messages differ. Only
  admins upgrade others, never to an older version, and a machine with
  `remote_admin = false` is left alone.
- `mmrc setup` again only when a release's notes say so; `mmrc service refresh` reinstalls the
  service definition after an upgrade that changes it.

## Migrate from sccache

mmrc replaces sccache: both are a `RUSTC_WRAPPER`, and cargo runs only one.

1. Run `mmrc setup`; it offers to replace `sccache` in `build.rustc-wrapper`. Remove
   `RUSTC_WRAPPER=sccache` from your shell profile. `mmrc doctor` shows which wrapper applies.
2. `sccache --stop-server`, and delete its cache dir when you are done with it.
3. Differences: mmrc also caches binaries, tests, dylibs, cdylibs and proc macros, shares
   identical compiles in flight, and sends work to your own machines instead of cloud
   storage. Like sccache it does not cache incremental compiles; `cache-first` uses the cache
   before compiling incrementally.

# Troubleshooting

| You see | Do |
|---|---|
| `mmrc: command not found` | open a new terminal (setup put `~/.mmrc/bin` on `PATH`), or run `~/.mmrc/bin/mmrc` |
| no `mmrc:` lines and `mmrc status` shows no builds while one runs | `mmrc doctor` in the project: another rustc wrapper, an empty `RUSTC_WRAPPER` with `RUSTC` set, or `MMRC_DISABLE=1` bypasses mmrc |
| a note "N rustc processes ran outside mmrc in <dir> (<cause>)" | a cargo there ran with an empty `RUSTC_WRAPPER`, and with `RUSTC` set or as `cargo clippy`: build without them |
| a build seems stuck | `mmrc status --here`: it says what each unit waits for |
| `waiting … for <machine>, as a placement rule says` | a rule of yours sends this build's compiles there: `mmrc send release` (this build) or `mmrc send auto` (rule off; a folder's rule: with `--dir <path>`) |
| a machine shows `lost` or `✕` in `mmrc top` | `mmrc doctor` on this machine and on that one |
| `PIN needed` for a peer | `mmrc farm pin enter <machine>` |
| cable plugged in, link not `direct` | `mmrc doctor` on both machines: it says whether the interface is down, has no address or lacks its driver |
| a peer's toolchain is unavailable | install that toolchain there with rustup, or leave `accept_toolchain_installs` on there |
| "<machine> builds with …, which other machines can't install" | that machine's Rust is from Homebrew, nix or a distribution, so it compiles its own work: run `mmrc setup` there (it switches Homebrew's rust to rustup's) or install rustup |
| a macOS dialog about a removable volume | click Allow (once per Mac) |
| `unmanaged mode (…)` in cargo's output | the build carries on uncached; `mmrc doctor` says why |
| a target dir, or an old build's files, gone | the tidy pass or the storage budget reclaimed it; `mmrc status --here` lists reclaims; build again (it comes from the cache) |
| debugger or panic paths read `/mmrc-src/…` | they stand for the checkout: lldb `settings set target.source-map /mmrc-src <checkout>`, gdb `set substitute-path /mmrc-src <checkout>` |
| a cargo sits for minutes with no CPU and no children, before any compile | a rare cargo lock hang outside mmrc (see [limitations](#limitations)): interrupt it and run it again |
| every compile fails with `could not execute process` and a path of mmrc's that is not there | mmrc was removed before `mmrc uninstall`. Its daemon, if it still runs, takes mmrc's settings out of cargo's config within two minutes; if not, delete the `rustc-wrapper` and `rustc` lines that name mmrc from `$CARGO_HOME/config.toml` |
| anything else | `mmrc doctor`, then `mmrc farm log <machine>` for that machine's log (`local` for this one) |

# Uninstall

```sh
mmrc uninstall           # undo what setup changed here (shows the plan and asks first)
mmrc uninstall --purge   # also delete the cache, state and this machine's key
cargo uninstall mmrc
```

Do it on each machine, **`mmrc uninstall` first**: without the binary, cargo's config names a
program that is not there. It restores the cargo config byte for byte where nobody edited it
since, and takes out the shim and its `PATH` block, the service, the menu bar item or tray
icon's start at login, the kernel limits (macOS), the firewall rules (Windows) and the agent
pointers. It leaves, and names, the rustup, Homebrew, `cargo install` and package manager steps
it ran (with the commands that undo them), the config file and the backups. Peers are left alone; remove the machine
from the farm with `mmrc farm remove <machine>` on an admin.

# Security and the threat model

**What listens.** The daemon runs as you. Locally it listens on a socket in its state dir
(`daemon.sock`, a Unix domain socket on every OS), mode 0600 in a dir created 0700 (on
Windows, with an access list for you alone). A state dir that already exists must belong to
you and not be writable by other users, or mmrc refuses it and builds run plain rustc.
Anything that can connect to that socket can make the daemon read and write files as you.

On the network the daemon listens on the **farm port, TCP 47811** (`farm_port`; if it is
taken, a free port) and, on each Thunderbolt or USB4 interface, on one port bound to that
interface. Every connection is **TLS 1.3**, and both ends prove their member keys inside the
channel. A machine that is not a member gets only the join, token and network-question
exchanges, rate limited, and by them this machine's public key. The daemon announces itself over
Bonjour (`_mmrc._tcp`) with a random name that changes at every start and a tag only members of
its farm can tell apart: nothing in it names the machine, its user or its farm.

- **Members are the trust.** A member compiles your sources and proc macros, and can serve
  you cached outputs. A result fetched from a peer is used only if its key, computed from your
  own files and toolchain, matches. Of your environment, only the variables a compile's key
  covers, those you list in `remote_env_allow` and, for a command that runs on another
  machine, a fixed list of build settings leave your machine.
- **Commands of other machines.** A member's `cargo test --target <this platform>` runs here, and
  its checks and tests while it is full and this machine idle ([`mmrc
  offload`](docs/manual.md#mmrc-offload)), on a copy of its checkout, as the user mmrc runs as. A member can do no more by it than by a
  proc macro this machine compiles for it. `accept_commands = false` turns it off here.
- **Joining needs an admin's consent**: a join code (one use, 10 minutes, 5 tries, checked
  with SPAKE2 so it is never sent and can't be guessed offline; someone on your network can use
  up its tries, so that you need a new one, but not get in), a token, or a network an admin
  marked private (the machine joins as a worker, and admins see it until one acknowledges
  it). Removing a member changes the farm's network secret.
- **A PIN** (`mmrc farm pin set`) makes this machine serve nothing to a member until that
  member proves it once; tries are limited and lock out. A member whose connection arrives on
  a direct cable, as this machine sees the connection, is not asked.
- **What a member's messages may cost.** A message is at most 32 MiB and refused if decoding
  it would take more than 128 MiB. A machine serves at most 256 sessions of one member at once
  and 1024 in all.
- **What other machines may do here.** Members with `accept_toolchain_installs` on (the
  default) may have the daemon install an exact toolchain with rustup, or add a component or
  a target's std to it, never a default change and never Homebrew; and install `cargo-nextest`
  from crates.io for a command of theirs (not with `auto_install = false`). Admins, unless
  `remote_admin = false`, may switch serving and sending, cancel jobs, edit slots, turn one of
  its peers on or off, reload its config, tidy, install the
  [missing tools](docs/manual.md#mmrc-install) that need no root and, by name from a fixed list,
  [libraries builds need](docs/manual.md#missing-on-another-machine) with its package manager
  (never where the system asks for a password),
  clear the cache, restart and upgrade this machine's mmrc, never to an older version. Every
  action is logged on the target machine with the machine that asked.
- **What other machines can read here.** Any member, admin or not and whatever `remote_admin`
  says, can read this machine's jobs and problems; an admin also the end of its daemon log and
  its `mmrc doctor` report. User names are taken out and each path is cut to its last part; crate
  and folder names stay.
- **The machine key** is an ed25519 key in a 0600 file in the state dir; anyone who can read
  your files can act as this machine. `mmrc uninstall --purge` deletes it; a reinstall is a
  new machine.
- **`mmrc setup` runs package managers** (rustup, and Homebrew to install rustup or uninstall
  Homebrew's rust) on this machine only, each after a yes. A yes to installing missing tools
  sets `auto_install = true`: mmrc then installs those that need no root by itself.
  `mmrc install --no-auto` turns it off.
- **Encryption at rest** (`encrypt_cache`, off by default) protects the store on a disk taken
  from a machine that is off; see the [manual](docs/manual.md#encryption-at-rest) for what it
  does and doesn't cover.

Out of scope: a machine an attacker already controls as your user, and build scripts and proc
macros of crates you build (they run as you, with or without mmrc). Report vulnerabilities as
[SECURITY.md](SECURITY.md) says.

# Limitations

- **Untracked inputs.** rustc records the files and environment variables a compile reads,
  and the key covers them. A proc macro or build script that reads other files or variables
  can be served a stale result: list such crates in `local_only`, or such variables in
  `env_extra`.
- **Remapped paths.** Non-incremental compiles name the checkout `/mmrc-src` and the target
  dir `/mmrc-target` in debuginfo, panic locations and absolute-path diagnostics, so that
  checkouts share units. Point a debugger back with a source map (see
  [troubleshooting](#troubleshooting)). Units whose output names their own dir
  (`env!("CARGO_MANIFEST_DIR")`, `env!("OUT_DIR")`) are shared only within that dir.
- **macOS debug maps.** A binary's debuginfo stays in the object files of the target dir that
  first built it, so a restored binary's backtraces and debugger need that target dir to exist.
- **Windows PDBs.** A binary, proc macro or build script restored from the cache comes with
  the PDB, import library and exports file of the target dir that first linked it, which name
  that target dir and checkout.
- **Windows links are not reproducible.** Two MSVC links of the same unit differ in a
  timestamp and the PDB's GUID, so relinking a proc macro makes its dependents miss the cache
  once, and an interrupted transfer of a relinked binary starts over.
- **Across hosts**, a Windows machine's units compile only on Windows peers; a unit that loads
  a proc macro compiles only on a machine that runs this host's programs; a macOS or Linux
  machine's workspace units, and its code with debuginfo, never compile on Windows; and Linux
  machines of different architectures never link for each other.
- **Registry and git units are shared between machines only with the same `CARGO_HOME`
  path**, as rustc writes those paths into the outputs. Builds are correct either way; only the
  hit rate drops. Setting `CARGO_HOME` to one absolute path that exists on every machine
  fixes it.
- **Not cached:** `-C split-debuginfo=packed` (and macOS's default `packed` when cargo doesn't
  pass `unpacked`), compiles that write other files beside their outputs (`-C save-temps`,
  `-Z self-profile`, `-Z dump-mir` and the like, or a link map: `-C link-arg=-Wl,-Map=...`), compiles under a
  `RUSTC_WORKSPACE_WRAPPER` other than clippy-driver, and an rlib that takes in a static
  library only its source names (`#[link(kind = "static")]`), found through a `-L` outside the
  target dir.
- **`cargo gc` and pooled runs.** `mmrc cargo` runs record package use through an overlay
  of `CARGO_HOME` that mmrc merges back afterwards; until it can (it needs `sqlite3` and a
  known schema), `cargo gc` may take those packages for unused. `mmrc doctor` says so.
- **Linux** needs systemd for the service; **Windows**, the MSVC toolchains.
- **Cargo's own lock hang.** Several cargo processes sharing one `CARGO_HOME` can, rarely,
  leave one asleep for good waiting on `$CARGO_HOME/.package-cache-mutate` while no process
  holds it. This happens with plain cargo and no mmrc, before any compile starts, so mmrc
  can't see it. A cargo that sits for minutes with no CPU and no child processes may be this
  case: interrupt it and run it again. A pooled run (`mmrc cargo`, or plain cargo with
  `pool = true` under `[cargo]`) that gets a `CARGO_HOME` of its own never waits on that lock.

# Configuration reference

## The config file

The file is strict: an unknown key is an error, reported with its line. On an error the daemon
keeps running on the last config that loaded and reports the error in `status`, `doctor`,
`mmrc config` and the menu. The daemon reads the file again within two seconds of an edit, and
every key takes effect then except `farm_port`, `storage`, `jobserver_epoch_minutes` and
`hash_cache_entries`, which wait for the next daemon start. `mmrc config` prints the effective
configuration with every default filled in.

Every key is optional:

```toml
# Compiles
cores = 16                  # compile slots and their codegen threads (default: the CPU count)
local_only = ["my_crate"]   # crate names never cached
env_extra = ["MY_FLAG"]     # extra environment variables in the key (and sent to peers)
incremental = "off"         # workspace crates: "off" (all cached) or "cache-first"
incremental_populate = false  # cache-first: a crate's first miss is compiled cached and stored
cache_build_scripts = true  # restore registry and git packages' build-script runs
memory_reserve_mb = 2048    # memory no compile is admitted into (default: 12.5% of RAM, at most 4096)
swapout_warn_pages_per_s = 256  # the rate of pages (16 KiB) going out to swap and back in that holds admission
notices = "auto"            # "off": no `mmrc:` lines on cargo's stderr
log = "info"                # the daemon's log filter (MMRC_LOG wins)

# Storage
storage = "/mnt/big-disk"   # store, pools and scratch in <storage>/mmrc (default: the state dir)
storage_share = 50          # most of its drive the storage folder takes, in percent (5 to 95; 15% always left free)
cache_size_gb = 100         # store budget, and its ceiling in a storage folder (default: min(max(10% of volume, 50 GiB), 25%))
min_free_bytes = 10737418240  # free-space floor on a store's volume (default 10 GiB)
per_volume_stores = false   # a store per volume for target dirs on other volumes
encrypt_cache = false       # encrypt the store on disk
janitor = true              # reclaim idle target dirs (under disk pressure and in the tidy pass)
tidy = true                 # the daily tidy pass
tidy_unit_days = 1          # replaced units in target dirs stay this long (at least 1; unset: they go at once)
gone_idle_days = 1          # target dirs of removed worktrees (at least 1)
stale_idle_days = 30        # any target dir (at least 1)
hash_cache_entries = 1000000  # files whose content hash the daemon remembers
jobserver_epoch_minutes = 10  # a fresh jobserver this often, so lost tokens come back

# mmrc cargo's target-dir pools
pool_size = 8               # target dirs per checkout (up to four times as many while all are busy)
pool_root = "/fast/mmrc-pools"   # default <storage>/mmrc/pools, else <state dir>/pools
pool_max_gb = 200           # all pools together (default: min(20% of volume, 200 GiB))
pool_idle_days = 7          # a pool slot unused this long is reclaimed (at least 1)

# The farm
farm_port = 47811           # the farm's TCP port (if taken, a free one)
serve_peers = true          # take compiles from other machines
serve_slots = 14            # most compiles for others at once (default: CPU count - 2, at least 1; never more than cores)
local_compiles = "all"      # compiles here at once for units a chosen peer can take: "all", N or 0
send_to = ["desktop"]       # peers this machine's compiles may go to, by name or label (default: all)
labels = ["ci", "desk"]     # this machine's groups in `mmrc top`
remote_admin = true         # false: view-only from other machines' top and farm commands
accept_toolchain_installs = true  # members may have rustup install an exact toolchain here
auto_install = true         # install missing tools builds need by itself (default: off; setup offers it)
skip_tools = ["qemu"]       # tools never offered nor installed here unless named
accept_commands = true      # members' `cargo test --target <this platform>`, and what they offload, runs here
remote_env_allow = ["DATABASE_URL"]  # extra variables sent to peers (not keyed)
remote_max_ship_mb = 2048   # largest input set of a unit sent to or taken from a peer
metered = "auto"            # "yes": links cost money (harder compression, fewer probes); "auto" asks the OS
metered_cost_ms = 500       # placement time charged per MB shipped over a metered link (0: none)
developer_dir = "/Applications/Xcode.app/Contents/Developer"  # macOS: what this machine links with

[cargo]
pool = false                # plain `cargo` builds in the pool too
when_busy = true            # check/clippy/test/bench/run/nextest run take a free pool slot while another cargo holds the checkout

[[store]]                   # the store for target dirs on the volume mounted at `mount`
mount = "/mnt/data"
root = "/mnt/data/.mmrc-store"
```

Paths are absolute or start with `~/`.

## Environment

| Variable | |
|---|---|
| `MMRC_DISABLE=1` | the wrapper and the rustc link run plain rustc, uncached and uncapped: the one way to bypass mmrc |
| `MMRC_SEND_TO`, `MMRC_LOCAL_COMPILES` | where this build's compiles go (as `send_to` and `local_compiles`) |
| `MMRC_INCREMENTAL=cache-first\|off` | this build's mode for workspace crates |
| `MMRC_INCREMENTAL_POPULATE=1` | as `incremental_populate` |
| `MMRC_DEV="fast [<setting>=<value>…]"\|off` | how fast this build's development profile compiles (as `mmrc dev`) |
| `MMRC_METERED=auto\|yes\|no` | as `metered`, winning over the config |
| `MMRC_NOTICES=0` | no `mmrc:` lines from this process |
| `MMRC_JOIN_TOKEN` | a farm token `mmrc setup` joins with |
| `MMRC_AUTOSTART=0` | a build never asks the service manager for a daemon |
| `MMRC_LOG` | the daemon's log filter |
| `MMRC_DIR`, `MMRC_CONFIG`, `MMRC_SOCKET` | another state dir, config file or socket |

## Commands

`mmrc help <command>` (or `mmrc <command> --help`) prints one command's usage;
`mmrc farm help` lists every farm command. The [manual](docs/manual.md#commands) shows their
output.

| Command | |
|---|---|
| `mmrc setup [--yes \| --ask-each \| --dry-run] [--storage <dir> [--build-dir]] [--join-token <token>] [--keep-homebrew]` | set up this machine (shows the plan and asks first) |
| `mmrc uninstall [--yes \| --ask-each \| --dry-run] [--purge]` | undo setup here (shows the plan and asks first) |
| `mmrc install [<name>...] [--yes \| --dry-run] [--auto \| --no-auto] [--skip]` | install the tools builds need and this machine lacks (shows them and asks first) |
| `mmrc doctor` | check the setup, this project and the peers, with a fix for each problem (exit 1 on a `FAIL` line) |
| `mmrc status [--here] [--json]` | this machine, or this checkout's builds now |
| `mmrc top [--json]` | watch and manage the farm |
| `mmrc farm <command>` | the farm: `status`, `members`, `invite`, `join`, actions on a machine, tokens, PINs |
| `mmrc send …` | placement rules: where this machine's compiles go |
| `mmrc priority …` | the folder whose builds go first on this machine |
| `mmrc dev …` | how fast development builds compile here |
| `mmrc incremental …` | how workspace crates build here |
| `mmrc menubar [--login on\|off]` | the menu bar item (macOS) or tray icon (Windows, Linux) |
| `mmrc cargo <args>` | cargo in a warm, pooled target dir for this checkout |
| `mmrc clean [<store>…]` | empty every store and remove the pools of deleted checkouts |
| `mmrc config [--json]` | paths, the effective configuration and any config error |
| `mmrc stats` | counters as JSON |
| `mmrc metrics` | the farm as Prometheus text |
| `mmrc service install \| uninstall \| print \| check \| refresh` | the login service |
| `mmrc daemon`, `mmrc stop` | run the daemon in the foreground, stop it |
| `mmrc agents` | the guide for coding agents |
| `mmrc run`, `mmrc build-script` | run by cargo: a test binary or build script, admitted |

# Contributing

```sh
cargo test --features test-hooks          # the integration tests need the feature
scripts/check-release-hooks.sh            # release binaries: no test hooks, PUBLISHED is true
cargo clippy --all-targets --features test-hooks -- -D warnings
```

To run only what a change concerns, which takes seconds instead of minutes:

```sh
cargo test --lib key::                                    # the unit tests of one module (src/key.rs)
cargo test --features test-hooks --test local pool::      # one file: tests/pool.rs
cargo test --features test-hooks --test remote remote_job::clippy_unit_runs_on_peer   # one test
```

The files in `tests/` are modules of a few test binaries: `local` (one machine), `remote` (peers and
farms), `agent_scale` (hundreds of wrappers, on its own) and `build_info`. `tests/roots/` says which
file is in which; name a new file there.

`tests/remote_real.rs` is the one test that uses a real peer. It is ignored by default: set
`MMRC_TEST_PEER`, `MMRC_TEST_PEER_NAME`, `MMRC_TEST_PEER_DIR` and `MMRC_TEST_MEMBER_DIR` (the file
says to what) and run it with `--test remote remote_real:: -- --ignored`. `scripts/soak-agents.py`
is the agent-scale soak test (macOS; `--self-test` checks its checkers, `--quick --work <scratch dir>`
runs 8 agents for 10 minutes under chaos in a disk image of its own), and `scripts/flake-watch.sh`
reruns tests that were flaky under load.

# License

Licensed under either of MIT or Apache-2.0 at your option.
