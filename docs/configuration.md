# Configuration

mmrc needs no configuration. This page lists every key, variable and command.

- [The config file](#the-config-file)
- [Environment variables](#environment-variables)
- [Commands](#commands)

## The config file

`mmrc config` prints the path of the config file and every value in use, defaults included. The
paths for each operating system are in [Where things live](installation.md#where-things-live).

The daemon reads the file again within two seconds of an edit. Four keys wait for the next start
of the daemon: `farm_port`, `storage`, `jobserver_epoch_minutes` and `hash_cache_entries`.

An unknown key is an error. The daemon then continues with the last good config. `mmrc status`,
`mmrc doctor`, `mmrc config` and the menu show the error with its line.

Every key is optional. Paths are absolute or start with `~/`.

```toml
# Compiles
cores = 16                  # compile slots (default: the CPU count)
local_only = ["my_crate"]   # crates that mmrc never caches
env_extra = ["MY_FLAG"]     # extra environment variables in the cache key, also sent to peers
incremental = "off"         # workspace crates: "off" (all cached) or "cache-first"
incremental_populate = false  # cache-first: compile a crate's first miss cached and store it
cache_build_scripts = true  # restore the build-script runs of registry and git packages
memory_reserve_mb = 2048    # memory that no compile may use (default: 12.5% of RAM, at most 4096)
swapout_warn_pages_per_s = 256  # swap traffic, in 16 KiB pages, that holds new compiles
notices = "auto"            # "off": no `mmrc:` lines on cargo's stderr
log = "info"                # log filter of the daemon

# Storage
storage = "/mnt/big-disk"   # store, pools and scratch in <storage>/mmrc (default: the state dir)
storage_share = 50          # largest part of the drive for the storage folder, 5 to 95 percent
cache_size_gb = 100         # store budget (default: 10% of the volume or 50 GiB, at most 25%)
min_free_bytes = 10737418240  # free space that the store always leaves (default: 10 GiB)
per_volume_stores = false   # one store for each volume that has target dirs
encrypt_cache = false       # encrypt the store on disk
janitor = true              # reclaim idle target dirs
tidy = true                 # run the daily tidy pass
tidy_unit_days = 1          # keep replaced units in target dirs this long (default: delete at once)
gone_idle_days = 1          # keep target dirs of deleted worktrees this long
stale_idle_days = 30        # keep any idle target dir this long
hash_cache_entries = 1000000  # files whose content hash the daemon remembers
jobserver_epoch_minutes = 10  # start a new jobserver this often

# Target-dir pools of `mmrc cargo`
pool_size = 8               # target dirs for each checkout (up to four times as many when all are busy)
pool_root = "/fast/mmrc-pools"  # default: <storage>/mmrc/pools, else <state dir>/pools
pool_max_gb = 200           # all pools together (default: 20% of the volume, at most 200 GiB)
pool_idle_days = 7          # delete a pool slot after this long without use

# The farm
farm_port = 47811           # TCP port of the farm (if another program has it, a free port)
serve_peers = true          # take compiles from other machines
serve_slots = 14            # most compiles for others at once (default: CPU count - 2)
local_compiles = "all"      # compiles here for units that a chosen peer can take: "all", N or 0
send_to = ["desktop"]       # peers that get this machine's compiles, by name or label (default: all)
labels = ["ci", "desk"]     # groups of this machine
remote_admin = true         # false: other machines can only view this one
accept_toolchain_installs = true  # members may add an exact toolchain here with rustup
auto_install = true         # install missing tools without a question (default: off, setup offers it)
skip_tools = ["qemu"]       # tools that mmrc never offers here
accept_commands = true      # run whole cargo commands of members here
remote_env_allow = ["DATABASE_URL"]  # extra variables sent to peers, not in the cache key
remote_max_ship_mb = 2048   # largest input set of a unit that goes to or comes from a peer
metered = "auto"            # "yes": the connection costs money, so send less
metered_cost_ms = 500       # placement time added for each MB on a metered connection
developer_dir = "/Applications/Xcode.app/Contents/Developer"  # macOS: tools that this machine links with

[cargo]
pool = false                # plain `cargo` builds in the pool too
when_busy = true            # use a free pool slot while another cargo has the checkout

[[store]]                   # the store for target dirs on one volume
mount = "/mnt/data"
root = "/mnt/data/.mmrc-store"
```

`when_busy` applies to `check`, `clippy`, `test`, `bench`, `run` and `nextest run`.

## Environment variables

A variable applies to the build that has it, and it wins over the config.

| Variable | Function |
|---|---|
| `MMRC_DISABLE=1` | Run plain rustc, without the cache and without the slot limit. This is the one way to bypass mmrc. |
| `MMRC_SEND_TO`, `MMRC_LOCAL_COMPILES` | Choose where the compiles of this build go. |
| `MMRC_INCREMENTAL=cache-first\|off` | Set the mode for workspace crates. |
| `MMRC_INCREMENTAL_POPULATE=1` | Same as `incremental_populate`. |
| `MMRC_DEV="fast [<setting>=<value>…]"\|off` | Set how the development profile compiles, as `mmrc dev` does. |
| `MMRC_OFFLOAD=off` | Run this command on this machine. |
| `MMRC_METERED=auto\|yes\|no` | Same as `metered`. |
| `MMRC_NOTICES=0` | Print no `mmrc:` lines. |
| `MMRC_JOIN_TOKEN` | Give `mmrc setup` a farm token. |
| `MMRC_AUTOSTART=0` | Never ask the service manager to start a daemon. |
| `MMRC_LOG` | Set the log filter of the daemon. |
| `MMRC_DIR`, `MMRC_CONFIG`, `MMRC_SOCKET` | Use another state dir, config file or socket. |

## Commands

`mmrc help <command>` prints the usage of one command. `mmrc farm help` lists the farm commands.
[The manual](manual.md#commands) shows the output of each command.

| Command | Function |
|---|---|
| `mmrc setup` | Set up this machine. |
| `mmrc uninstall` | Undo setup. |
| `mmrc install [<name>...]` | Install missing tools that builds need. |
| `mmrc doctor` | Check the setup, the project and the peers. Print a fix for each problem. |
| `mmrc status [--here] [--json]` | Show this machine, or the builds of this checkout. |
| `mmrc top [--json]` | Watch and manage the farm. |
| `mmrc farm <command>` | Add, remove and control machines. |
| `mmrc send` | Set where the compiles of this machine go. |
| `mmrc priority` | Set the folder whose builds go first. |
| `mmrc dev` | Set how fast development builds compile. |
| `mmrc incremental` | Set how workspace crates build. |
| `mmrc offload` | Set which whole commands run on idle machines. |
| `mmrc menubar [--login on\|off]` | Start the menu bar item or tray icon. |
| `mmrc cargo <args>` | Run cargo in a target dir from the pool. |
| `mmrc clean [<store>…]` | Empty the cache. |
| `mmrc config [--json]` | Print paths, settings and config errors. |
| `mmrc stats` | Print counters as JSON. |
| `mmrc metrics` | Print farm metrics as Prometheus text. |
| `mmrc service install\|uninstall\|print\|check\|refresh` | Manage the login service. |
| `mmrc daemon`, `mmrc stop` | Run the daemon in the foreground, or stop it. |
| `mmrc agents` | Print the guide for coding agents. |
