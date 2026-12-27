# Security policy

## Reporting a vulnerability

Do not open a public issue for a security problem. Open the **Security** tab of this repository
and select **Report a vulnerability**. GitHub keeps the report private.

You get an answer within 7 days. A confirmed problem gets a fix in a patch version. The advisory
follows the release.

Only the latest release receives security fixes.

## Scope

In scope:

- the farm protocol between machines: TLS sessions, join codes, PINs and membership
- what a machine can make another machine run or write: compile jobs, toolchain installs and
  upgrades
- the local daemon socket and its access control
- the store: the integrity of cached outputs, and encryption at rest when it is on
- the rustc wrapper, the build-script trampoline and the shims that setup installs

Out of scope:

- a machine that an attacker already controls as your user
- build scripts and proc macros of crates that you choose to build, because they run as you with
  or without mmrc

## Threat model

### On this machine

The daemon runs as you. It listens on a socket in its state dir, `daemon.sock`, with mode 0600 in a
folder with mode 0700. On Windows, an access list admits only you. If the state dir belongs to
another user, or other users can write to it, mmrc refuses it and builds run plain rustc.

A program that can connect to that socket can make the daemon read and write files as you.

The machine key is an ed25519 key in a 0600 file in the state dir. Anyone who can read your files
can act as this machine. `mmrc uninstall --purge` deletes the key.

### On the network

The daemon listens on the farm port, TCP 47811. If another program has that port, it uses a free
one. It also listens on one port for each Thunderbolt or USB4 interface.

Every connection uses TLS 1.3, and both machines prove their member keys inside it. A machine that is
not a member gets only the join, token and network-question exchanges, which are rate limited. They
show it this machine's public key.

The daemon announces itself over Bonjour (`_mmrc._tcp`) with a random name that changes at each
start. The announcement does not name the machine, its user or its farm.

### What a member can do

**A member can run code as you.** It sends compiles with proc macros to this machine, compiles your
sources, and can serve you cached outputs. mmrc uses a fetched result only when its key matches the
key that this machine computed from its own files and toolchain.

- **Commands.** A member's `cargo test --target <this platform>` runs here, on a copy of its
  checkout. Its checks and tests also run here while it is full and this machine is idle.
  `accept_commands = false` turns this off.
- **Toolchains.** A member can have the daemon add an exact toolchain, component or target with
  rustup. It cannot change your default toolchain. `accept_toolchain_installs = false` turns this
  off.
- **`cargo-nextest`.** The daemon installs it from crates.io when a member's command needs it.
  `auto_install = false` turns this off.
- **Information.** A member can read this machine's jobs and problems. mmrc removes user names and
  cuts each path to its last part. Crate names and folder names stay visible.
- **Environment.** Only some variables leave your machine: those that the cache key covers, those in
  `remote_env_allow`, and a fixed list of build settings for a command that runs elsewhere.
- **Limits.** A message can have 32 MiB, and 128 MiB after decoding. One member can have 256 sessions
  at a time, and all members together 1024.

### What an admin can do

An admin can do more, unless `remote_admin = false` on this machine:

- turn serving and sending on or off, change slots and cancel jobs
- reload the config, tidy or clear the cache, and restart the daemon
- upgrade mmrc, but never to an older version
- install missing tools that need no root, and libraries from a fixed list with the package manager,
  but not when the system asks for a password
- read the end of the daemon's log and the `mmrc doctor` report

The target machine logs each action with the name of the machine that asked.

### How a machine joins

A join needs the consent of an admin, in one of three ways:

- **A join code** works one time, for 10 minutes and for 5 tries. SPAKE2 checks it, so the code never
  crosses the network and nobody can guess it offline. A person on your network can use up the
  tries. You then need a new code, but that person does not get in.
- **A token**, which an admin creates and can revoke.
- **A private network**, which an admin marks. A machine that joins this way is a worker. Admins see it
  until one of them accepts it.

When a member is removed or leaves, the network secret of the farm changes.

**A PIN** (`mmrc farm pin set`) makes this machine serve nothing to a member until that member enters
the PIN. Five wrong tries in a minute lock that member out for a minute, and the time doubles up to an
hour. A member on a direct cable does not need the PIN.

### What setup runs

`mmrc setup` runs rustup and Homebrew on this machine only, after you approve the plan. If you let it
install missing tools, it sets `auto_install = true`. mmrc then installs tools that need no root
without a question. `mmrc install --no-auto` turns this off.

### Encryption at rest

`encrypt_cache` is off by default. It protects the store on a disk that somebody takes from a machine
that is off. [The manual](docs/manual.md#encryption-at-rest) says what it covers.
