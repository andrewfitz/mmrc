# Installation details

The [README](../README.md#set-up-one-machine) has the three commands that install mmrc. This page has the
details for each operating system, the changes that setup makes, the paths and the upgrade.

- [macOS](#macos), [Linux](#linux), [Windows](#windows)
- [What setup changes](#what-setup-changes)
- [Where things live](#where-things-live)
- [VPNs and direct cables](#vpns-and-direct-cables)
- [Upgrade](#upgrade)
- [Migrate from sccache](#migrate-from-sccache)

## macOS

- **Tools:** install the Xcode Command Line Tools (`xcode-select --install`) or Xcode.
- **Service:** a launchd agent owns the daemon's socket. Builds queue in the kernel while the
  daemon starts or restarts.
- **Menu bar item:** it starts at login. See [the manual](manual.md#the-menu-bar-item).
- **Kernel limits:** setup offers to raise `kern.ipc.somaxconn` to 1024. It also offers to raise
  `kern.maxproc` and `kern.maxprocperuid` for many parallel builds. This asks for `sudo` once.
  `/Library/LaunchDaemons/dev.mmrc.sysctl.plist` applies the limits at boot.
- **External drives:** macOS asks once whether mmrc can use files on a removable volume. Click
  **Allow**. Setup signs mmrc with a signing identity of this Mac's own, so the approval stays
  valid after an upgrade.
- **First runs:** macOS can check each new program the first time it runs. This takes 60 to 75 ms
  for each test binary or build script after a rebuild. `mmrc doctor` measures it.

To skip the first-run check, open **System Settings > Privacy & Security > Developer Tools**.
Switch on your terminal app and the app that your agents run in. mmrc never changes that setting.

## Linux

- **Tools:** install `gcc` or `clang` from your distribution (`build-essential` on Debian and
  Ubuntu).
- **Service:** a systemd user service and socket. mmrc needs systemd for the service. On WSL, add
  `systemd=true` below `[boot]` in `/etc/wsl.conf`.
- **Build servers:** setup turns on lingering, so the service runs without a login session. If
  that needs an administrator, run `sudo loginctl enable-linger $USER`.
- **Tray icon:** it needs a desktop that shows StatusNotifierItems. KDE does, and GNOME does with
  the AppIndicator extension.

## Windows

Windows support is experimental. It has had little use on real machines, and reports are welcome.

- **Tools:** install the Visual Studio Build Tools with the C++ workload. mmrc supports the MSVC
  toolchains (`*-pc-windows-msvc`).
- **Service:** a Task Scheduler task for your user, `\mmrc\daemon`, starts at logon. It needs no
  administrator rights. The daemon runs from its own copy of `mmrc.exe`, so `cargo install` can
  replace `mmrc.exe` at any time.
- **PATH:** setup puts `%USERPROFILE%\.mmrc\bin` first on your user `PATH`. Windows reads the
  machine's `PATH` before the user's. A `cargo` on the machine's `PATH` comes first, and
  `mmrc doctor` says so.
- **Firewall:** setup offers two rules, `mmrc-farm` for the farm port and `mmrc-daemon` for the
  program. It asks for administrator approval once. Without the rules, this machine can send
  compiles, but other machines cannot send compiles to it.
- **Windows on Arm:** it runs x64 and x86 programs. It can take the units of an x64 machine that
  load proc macros. See [mixed farms](manual.md#mixed-farms).

## What setup changes

The plan shows each change before setup makes it. `mmrc uninstall` undoes the changes and names
what it leaves.

- **The service** for the daemon, which starts at login.
- **`$CARGO_HOME/config.toml`**, after a backup:
  - `build.rustc-wrapper` is the absolute path of `mmrc`. Setup replaces another wrapper, such as
    sccache, only when you agree.
  - `build.rustc` is `~/.mmrc/libexec/rustc`, a link to mmrc. A cargo run with an empty
    `RUSTC_WRAPPER` still compiles through mmrc. Setup writes it only when rustup supplies your
    rustc, and it does not change a value of your own.
  - `[profile.dev] incremental = false`, so mmrc can cache workspace crates. See
    [`mmrc incremental`](manual.md#mmrc-incremental).
  - An `include` leads to a file where the daemon keeps `build.jobs`. The value counts the slots
    of the machines that this one sends to, so one build can fill the farm. A `jobs` value of
    your own wins. Cargo reads includes from version 1.94.
- **The cargo shim**, `~/.mmrc/bin/cargo`. A marked block in your shell files puts it first on
  `PATH`. The shim runs the next `cargo` on `PATH`. It also makes test binaries and rustdoc use
  the machine's slots.
- **Fast development builds** ([`mmrc dev fast`](manual.md#mmrc-dev)), unless this machine has a
  choice already. Setup changes no project.
- **The menu bar item or tray icon**, which starts at login.
- **A farm.** A machine in no farm starts its own. On a network that an admin marked private,
  setup offers to join the farm there.
- **Targets of other members.** Setup offers to add the std of their hosts with
  `rustup target add`, so that their units can compile here.
- **A pointer for coding agents.** Setup adds a few lines to each agent instruction file that
  exists: `~/.claude/CLAUDE.md`, `~/.codex/AGENTS.md`, `~/.gemini/GEMINI.md`,
  `~/.config/opencode/AGENTS.md`, `~/.config/amp/AGENTS.md`, `~/.config/goose/.goosehints` and
  `~/.codeium/windsurf/memories/global_rules.md`.
- **Kernel limits** on macOS, and **firewall rules** on Windows.

## Where things live

| | macOS | Linux | Windows |
|---|---|---|---|
| State dir (`MMRC_DIR`): store, pools, logs, socket | `~/Library/Caches/mmrc` | `$XDG_CACHE_HOME/mmrc`, else `~/.cache/mmrc` | `%LOCALAPPDATA%\mmrc` |
| Config (`MMRC_CONFIG`) | `~/.config/mmrc/config.toml` | `$XDG_CONFIG_HOME/mmrc/config.toml`, else `~/.config/mmrc/config.toml` | `%APPDATA%\mmrc\config.toml` |
| Setup's records | `~/Library/Application Support/mmrc` | `$XDG_STATE_HOME/mmrc`, else `~/.local/state/mmrc` | `%APPDATA%\mmrc\setup` |
| Service | `~/Library/LaunchAgents/dev.mmrc.daemon.plist` | `mmrc.socket` and `mmrc.service` in `~/.config/systemd/user` | Task Scheduler `\mmrc\daemon`, defined in `%LOCALAPPDATA%\mmrc\service` |
| Cargo shim, rustdoc link, `mmrc` | `~/.mmrc/bin` | `~/.mmrc/bin` | `%USERPROFILE%\.mmrc\bin` |
| rustc link (`build.rustc`) | `~/.mmrc/libexec/rustc` | `~/.mmrc/libexec/rustc` | `%USERPROFILE%\.mmrc\libexec\rustc.exe` |
| Menu bar item or tray icon | `~/Library/LaunchAgents/dev.mmrc.menubar.plist` | `$XDG_CONFIG_HOME/autostart/mmrc-menubar.desktop` | Registry value `mmrc menubar` in `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` |

The socket is `<state dir>/daemon.sock`, unless `MMRC_SOCKET` gives another path. The daemon
writes one log file each day to `<state dir>/logs/` and keeps seven. `mmrc config` prints the
paths in use.

## VPNs and direct cables

**VPNs.** Members on different networks reach each other over a VPN that they share. There is
nothing to configure. mmrc works with Tailscale, Headscale, NetBird, ZeroTier, Cloudflare WARP,
WireGuard, OpenVPN, Nebula, Netmaker and the system's own VPN connections.

To join from another network, give the member's VPN name or address:

```sh
mmrc farm join <code> --at desktop.example.ts.net
```

mmrc tries the local network first and the VPN second. `mmrc doctor` shows how it reaches each
member, and whether Tailscale relays the connection. On a metered connection, mmrc compresses
harder and sends less.

**Thunderbolt and USB4 cables.** Connect two machines with a cable. They find each other on it, and
their sessions move to the cable. When you unplug it, the sessions move back to the network.

- `mmrc top` shows the link as `direct`, `local`, `vpn` or `routed`.
- A member that connects over the cable does not need this machine's PIN.
- On Linux, the interface must be up and must have IPv6. Run `sudo modprobe thunderbolt_net` and
  `sudo ip link set thunderbolt0 up`.
- Jumbo frames (MTU 9000) on both machines raise throughput. mmrc never changes network settings.
  `mmrc doctor` prints the command for each machine.
- In a farm of three or more machines, every machine must reach every other one. mmrc never sends
  a job through a third machine.

## Upgrade

Run this command on one machine:

```sh
cargo install --locked mmrc
```

The daemon sees the new binary, starts it, and hands over its socket. Builds continue during the
handover, and running compiles finish in the old daemon.

Machines upgrade each other. A machine that meets a member with an older mmrc upgrades it to its
own version. To do it by hand, press `u` in `mmrc top`, or run `mmrc farm upgrade <machine>`. Only
admins upgrade other machines, and never to an older version. A machine with
`remote_admin = false` upgrades itself only.

Run `mmrc setup` again only when the release notes say so. `mmrc service refresh` installs the
service definition again. See [the manual](manual.md#the-farm-in-depth) for the handover rules.

## Migrate from sccache

sccache and mmrc are both a `RUSTC_WRAPPER`, and cargo runs only one.

1. Run `mmrc setup`. It offers to replace `sccache` in `build.rustc-wrapper`.
2. Remove `RUSTC_WRAPPER=sccache` from your shell profile. `mmrc doctor` shows which wrapper
   applies.
3. Run `sccache --stop-server`, then delete its cache directory.

mmrc also caches binaries, tests, dylibs, cdylibs and proc macros. It shares identical compiles
that run at the same time, and it sends work to your own machines instead of cloud storage. Like
sccache, it does not cache incremental compiles.
