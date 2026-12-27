# mmrc

**Multi-Machine Rust Compiling**

mmrc is a Rust compiler cache that works across several machines. It compiles each crate one time,
reuses the result in every checkout, and sends compiles to your other computers when they are faster.

It runs as a `RUSTC_WRAPPER` with a daemon on each machine. Cargo, your projects and your commands stay
the same.

```sh
cargo install --locked mmrc
mmrc setup
```

![mmrc top: three machines, one problem with its fix, and the jobs of a build](docs/images/top.png)

## Features

- **Cache for every crate type.** Libraries, binaries, tests, proc macros, build scripts and dylibs. A
  new worktree or branch gets its crates as copy-on-write clones.
- **One compile for each crate.** When several cargo runs need the same crate, one compiles it and the
  others wait for the result.
- **Distributed compiles.** Machines share work over a local network, a VPN, or a Thunderbolt or USB4
  cable. macOS, Linux and Windows can work together, on arm64 and x86_64.
- **Tests on other platforms.** `cargo test --target x86_64-unknown-linux-gnu` on a Mac runs on your Linux
  machine and prints its output on the Mac.
- **Fast development builds.** `mmrc dev fast` uses free cores for rustc's front end. mmrc's own library
  then compiles in 11 s instead of 37 s. Release builds do not change.
- **One limit for the machine.** All cargo runs share the same slots, counted by cores and free memory.
  Many coding agents can build at the same time.
- **Automatic cleanup.** The cache has a size limit, and mmrc deletes old target directories and
  replaced builds.
- **Builds that continue.** If the daemon stops, rustc runs without the cache.

## Requirements

- Rust 1.88 or newer to install mmrc. Use [rustup](https://rustup.rs), so that other machines can
  install the same toolchain.
- A C compiler and linker.
- macOS, Linux with systemd, or Windows, on arm64 or x86_64. Windows support is experimental.

## Set up one machine

`mmrc setup` checks the machine, prints its plan and asks once. `mmrc uninstall` undoes it.

| Option | Function |
|---|---|
| `--dry-run` | Print the plan and change nothing. |
| `--yes` | Apply the plan without a question. |
| `--storage <dir>` | Put the cache on another drive. |
| `--build-dir` | Put cargo's intermediate files there too. |

For example, `mmrc setup --storage /mnt/big --build-dir` puts all bulky data on one drive.

Open a new terminal and run `mmrc doctor`. It checks the setup and prints a fix for each problem. Then
use cargo as usual.

[Installation details](docs/installation.md) has the notes for each operating system and every change
that setup makes.

## Add machines

Machines that share work are a farm. On the first machine, run:

```sh
mmrc farm invite
```

It prints a join code that works one time, for 10 minutes. On the new machine, run:

```sh
cargo install --locked mmrc
mmrc setup
mmrc farm join <code>
```

If the new machine is on another network, add the `--at <host>:<port>` option that the invite prints.
Machines on the same network find each other. `mmrc farm status` lists them.

For CI, create a token with `mmrc farm token create`, then run `mmrc setup --join-token <token>`.

## Watch your builds

| Command | Function |
|---|---|
| `mmrc top` | Show the farm, live. |
| `mmrc status` | Show the slots, queue, builds and storage of this machine. |
| `mmrc status --here` | Show the builds of this checkout and what they wait for. |
| `mmrc doctor` | Check everything and print fixes. |

macOS also has a menu bar item. Linux and Windows have a tray icon with the same menu.

![The menu while three builds run](docs/images/menu.png)

When a compile waits for more than 5 seconds, cargo's output shows the reason:

```
mmrc: serde: queued 12 s for a compile slot, 3 of 9, ~40 s
```

In most cases you do not have to do anything.

## Choose where compiles run

mmrc chooses the machine that finishes each compile first. You can set your own rule:

```sh
mmrc send desktop --for 2h
mmrc send here --until 18:00
mmrc send auto
```

The first rule sends all compiles to `desktop` for two hours. The second keeps them on this machine. The
last one goes back to automatic.

For one build, use variables:

```sh
MMRC_SEND_TO=desktop MMRC_LOCAL_COMPILES=0 cargo build
```

To stop a machine from taking work, run `mmrc farm serve <machine> off`. [The
manual](docs/manual.md#how-placement-decides) explains how mmrc compares machines.

## Several cargo runs in one checkout

Cargo locks the target directory, so a second `cargo build` waits for the first. `mmrc cargo test` runs
in a separate target directory from a pool and does not wait. mmrc does this by itself for `check`,
`clippy`, `test` and `run` when another cargo has the checkout.

## Storage

The cache takes 10 percent of the drive or 50 GiB, whichever is larger, and never more than 25 percent.
mmrc always leaves 10 GiB free. It deletes a build when a newer one replaces it, and it never deletes a
target directory that a build uses. To free the cache by hand, run `mmrc clean`.

## Security

Every member of a farm can run code as your user on your machine, because compiles run build scripts and
proc macros. Add only machines that you trust. Connections use TLS 1.3, and each machine proves its key.
[SECURITY.md](SECURITY.md) has the threat model and the settings that limit members.

## Limitations

- mmrc does not cache incremental compiles. Setup turns them off for workspace crates.
  `mmrc incremental cache-first` uses both.
- A proc macro that reads files unknown to rustc can give a stale result. Add its crate to `local_only`.
- Machines share crates from the registry only when `CARGO_HOME` has the same path on each.

The manual has [all limitations](docs/manual.md#limitations).

## Documentation

- [Manual](docs/manual.md): every command with its output, placement, storage and problems
- [Installation details](docs/installation.md): operating systems, VPNs, cables, upgrades, sccache
- [Configuration](docs/configuration.md): config file, variables and commands
- [Guide for coding agents](docs/agents.md): also printed by `mmrc agents`
- [Contributing](CONTRIBUTING.md)

## License

MIT or Apache-2.0, at your option.
