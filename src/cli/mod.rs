//! `mmrc <subcommand>`: the daemon and the commands that operate it. (Without a subcommand
//! the binary is the rustc wrapper; see `wrapper`.)

mod agents;
pub mod cargo;
mod choice;
pub(crate) mod clean;
mod config;
mod daemon;
pub(crate) use daemon::lock_holder_pid;
mod doctor;
pub mod elsewhere;
mod farm;
mod install;
mod menubar;
mod priority;
pub mod run;
pub mod rustdoc;
mod send;
mod status;
mod top;
mod tray;

pub use crate::protocol::VersionMismatch;
use crate::protocol::{Control, ControlReply};
use crate::sys::net::UnixStream;
use crate::{pool, service};
use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

/// First arguments that select a subcommand instead of wrapper mode.
pub const SUBCOMMANDS: &[&str] = &[
    "daemon",
    "stop",
    "status",
    "stats",
    "doctor",
    "clean",
    "service",
    "config",
    "cargo",
    // Removed; still subcommands so `mmrc serve` and `mmrc remote` get usage, not wrapper
    // mode.
    "serve",
    "remote",
    "setup",
    "uninstall",
    // cargo's target runner, and a build script's trampoline.
    "run",
    "build-script",
    // The guide for coding agents.
    "agents",
    // The farm monitor.
    "top",
    // The menu bar item (macOS).
    "menubar",
    "farm",
    // Where this machine's compiles go.
    "send",
    // Whose builds go first here.
    "priority",
    // The tools it works better with.
    "install",
    // How workspace crates build.
    "incremental",
    "dev",
    // Whole commands on idle machines.
    "offload",
    "metrics",
    "help",
    "--help",
    "-h",
    "--version",
    "-V",
];

/// Whether `a`, as the first argument, selects a subcommand rather than wrapper mode: one of
/// [`SUBCOMMANDS`], or (test builds only) the hidden `__test-launchctl`.
pub fn is_subcommand(a: &str) -> bool {
    #[cfg(feature = "test-hooks")]
    if a == "__test-launchctl" {
        return true;
    }
    SUBCOMMANDS.contains(&a)
}

/// mmrc run under another name (`argv[0]`'s file name): `mmrc-rustdoc` is
/// rustdoc, `cargo` the cargo shim. `None`: the name selects nothing. `args` exclude `argv[0]`.
pub fn by_name(argv0: &std::ffi::OsStr, args: &[OsString]) -> Option<i32> {
    let name = crate::sys::fs::program_name(argv0)?;
    if name.ends_with(rustdoc::RUSTDOC_LINK) {
        return Some(rustdoc::main(args));
    }
    if name == crate::activation::CARGO_LINK {
        return Some(cargo::shim(args));
    }
    None
}

/// How long a control query may take (the daemon answers from memory, but may be busy).
const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
/// How long `stop` waits for the socket to go away.
const SETTLE: Duration = Duration::from_secs(10);

const USAGE: &str = "\
mmrc: Multi-Machine Rust Compiling, a compile cache for every checkout and machine

Coding agents: `mmrc agents` is the guide (is it set up, building, where outputs go, planning
builds, `mmrc:` notices, rules, troubleshooting). `mmrc help <command>` gives one command's
usage.

As a rustc wrapper, always named by its absolute path (a bare `mmrc` resolves through each
build's PATH, to whichever mmrc comes first there):
  mmrc setup                 names this binary as cargo's build.rustc-wrapper
  RUSTC_WRAPPER=<absolute path of mmrc> cargo build    for one command

Looking (changes nothing):
  mmrc agents                the guide for coding agents: setup checks, building, planning
                                 builds, what `mmrc:` lines mean, rules, troubleshooting
  mmrc doctor                check the setup, this project and the peers; says what to fix
                                 (exit 1 on a FAIL line)
  mmrc status [--json]       compile slots, queue, builds, store, peers
  mmrc status --here [--json]  this checkout's builds now, its fallbacks today, what to do
  mmrc stats                 counters as JSON (the last saved ones, <dir>/stats.json, when
                                 no daemon runs)
  mmrc config [--json]       paths (state dir, socket, config file), the effective
                                 configuration and the config file's error
  mmrc farm status [--json]  every machine of the farm once; `mmrc farm help`: every farm
                                 command
  mmrc top [--json]          watch and manage the farm (`?` lists the keys); --json: one
                                 snapshot a second
  mmrc menubar [--login on|off]  the menu bar item (macOS) or tray icon (Windows, Linux): the
                                 farm's figures and problems, where compiles go (Compile On),
                                 top, doctor, serving on/off, restart; --login: start it at
                                 login or not (setup turns it on)
  mmrc metrics               the farm as Prometheus text (node_exporter's textfile collector)
  mmrc help <command>        that command's usage
  mmrc --version             this binary's version and build

Building:
  mmrc cargo <args>          cargo in a warm target dir leased from this checkout's pool

The farm (the user's call; `mmrc farm help` lists every farm command):
  mmrc farm invite           a one-use join code for another machine, open 10 minutes
  mmrc farm join <code> [--at <host:port>]  join the farm of the machine that printed the code
  mmrc farm members [--json] the farm's machines, their roles and how each joined

Choosing where compiles go (the user's call; a build waiting on a chosen machine is that
choice: report it, never override it):
  mmrc send [--json]         where this machine's compiles go: the rule in force here and for
                                 this directory, until when, what waits and why
  mmrc send <machine>[,<machine>...] [--here] [--for 2h|--until 18:00|--until tomorrow]
                                 [--dir <path>] [--keep-serving]  compile only on these
                                 machines (and here too with --here); without --here this
                                 machine also takes no work from others meanwhile, unless
                                 --keep-serving (the menu's Keep This Mac Free names every
                                 other machine)
  mmrc send here [--for ...|--until ...] [--dir <path>]  this machine only: nothing is sent
                                 (the menu's This Mac Only)
  mmrc send auto [--dir <path>|--all]  remove the rule (this machine's, a directory's, all)
  mmrc send release          let the waiting units and the rest of their builds compile here; the rule stays
                                 and later units wait again

Whose builds go first here (the user's call):
  mmrc priority [--json]     the folder whose builds go first, and until when
  mmrc priority <folder> [--for 2h|--until 18:00|--until tomorrow]  builds in it take three of
                                 every four compile slots that free up, until done or changed
  mmrc priority off          builds take turns again

What builds here need and this machine lacks:
  mmrc install [<name>...] [--yes]  show the missing tools (cargo-nextest, what builds for other
                                 platforms, emulators), ask once, install them
  mmrc install ffmpeg        (or cmake, openssl, ...) a tool or library a build needs, by name
  mmrc install --dry-run     only show them
  mmrc install --auto|--no-auto  and from now on mmrc installs what a command needs before it
                                 runs, and the rest in the background, or it does not
  mmrc install --skip <name>...  this machine goes without them: never offered again

How workspace crates build (the user's call):
  mmrc incremental [--json]  the mode here and why, and every choice
  mmrc incremental cache-first|off [--dir <path>]  this machine's mode, or a directory's:
                                 cache-first looks each workspace unit up in the cache and
                                 uses it on a hit. A miss compiles here with incremental on
                                 (edits rebuild several times faster) and is not stored; off
                                 (the default) builds without incremental and caches every
                                 unit
  mmrc incremental default [--dir <path>|--all]  remove the choice (this machine's, a
                                 directory's, all)
  mmrc dev [--json]          how fast development builds are here and why, and every choice
  mmrc dev fast [<setting>=<value>...] [--dir <path>]  this machine's development builds, or a
                                 directory's, compiled for the shortest wait: rustc's front end
                                 on several threads while cores are free, the workspace's
                                 crates at opt-level 0 (or 1, where that is measured to be
                                 faster with their tests), debug info for backtraces. Settings:
                                 opt-level=<0-3|s|z|keep>, opt-level.<crate>=<the same>,
                                 debug=<0|line-tables-only|limited|full|keep>, threads=on|off,
                                 features=workspace|keep (one feature set for all of a
                                 workspace's builds, or as each command picks them).
                                 Release builds are never touched
  mmrc dev off [--dir <path>]  as cargo asks (the default)
  mmrc dev default [--dir <path>|--all]  remove the choice

Whole commands on idle machines (the user's call):
  mmrc offload [--json]      which commands go to an idle machine while compiles wait for a
                                 slot here, and why, and every choice
  mmrc offload tests|checks|off [--dir <path>]  this machine's choice, or a directory's:
                                 checks (the default) sends cargo check and clippy; tests sends
                                 cargo test and nextest run too, for tests that need nothing of
                                 this machine (a database, a device, files outside the
                                 checkout); off keeps every command here. What fails there runs
                                 here too
  mmrc offload default [--dir <path>|--all]  remove the choice

Changing this machine (the user's call):
  mmrc setup [--yes|--ask-each|--dry-run] [--storage <dir> [--build-dir]] [--join-token <token>]
                                 set up this machine: the service, cargo's config, the cargo
                                 shim, the farm; shows the plan and asks first (`mmrc setup
                                 --help`: every option)
  mmrc uninstall [--yes|--ask-each|--dry-run] [--purge]
                                 undo setup here: cargo config, cargo shim, service, menu bar
                                 item or tray icon at login, kernel limits, firewall rules,
                                 agent pointers; --purge also deletes the state dir and the
                                 cache
  mmrc clean [<store>...]    empty every store (and the store dirs given) and remove the
                                 pools of deleted checkouts
  mmrc daemon                run the daemon in the foreground
  mmrc stop                  stop the daemon (its counters are saved first); an installed
                                 service starts it again on the next build
  mmrc service install       run the daemon at login (launchd, systemd --user, Task Scheduler)
  mmrc service uninstall     remove the service
  mmrc service print         show the service definition without installing it
  mmrc service check         exit 0 if the service is installed from this binary, unchanged
                                 and loaded, else 1
  mmrc service refresh       reinstall an installed service that is not up to date (after
                                 an upgrade); installs none

Run by cargo, not by hand:
  mmrc run <binary> [args]   cargo's test runner (added by the cargo shim and mmrc cargo):
                                 a test binary waits for a slot; other binaries run at once
  mmrc build-script <script> [args]  a build script, run when a slot is free

Environment: MMRC_DISABLE=1 (plain rustc: nothing cached or limited; the one way to bypass
mmrc, never an empty RUSTC_WRAPPER or RUSTC), MMRC_NOTICES=0 (no `mmrc:` lines), MMRC_SEND_TO /
MMRC_LOCAL_COMPILES (where this build compiles), MMRC_INCREMENTAL=cache-first|off (this build's
mode for workspace crates), MMRC_DEV='fast [<setting>=<value>...]'|off (this build's
`mmrc dev`), MMRC_OFFLOAD=tests|checks|off (this command's `mmrc offload`),
MMRC_INCREMENTAL_POPULATE=1 (cache-first: a crate's first miss is stored),
MMRC_METERED=auto|yes|no (whether links to peers cost money), MMRC_LOG (the daemon's log
level), MMRC_DIR (state dir), MMRC_CONFIG, MMRC_SOCKET, MMRC_AUTOSTART=0 (a build never asks
launchd, systemd or Task Scheduler for a daemon), MMRC_JOIN_TOKEN (the token `mmrc setup` joins
a farm with).
";

/// `mmrc cargo --help` and `mmrc help cargo`: what `mmrc cargo` adds to cargo.
const CARGO_HELP: &str = "\
mmrc cargo <args>: cargo in a warm target dir leased from this checkout's pool

  Each run leases a free one of `pool_size` (8) target dirs for the checkout, one more when all
  are held for 3 s (up to twice `pool_size`, none while the drive is low), so parallel cargo runs in one checkout never
  wait on cargo's target-dir lock. Outputs are in the leased dir, not ./target: use
  `mmrc cargo run` or `mmrc cargo test`, or read paths from --message-format=json.
  Test binaries run through `mmrc run` and rustdoc through mmrc, as under the cargo shim.
  Outside a cargo project or with --target-dir, cargo runs without the pool. With a target dir
  configured elsewhere than ./target (CARGO_TARGET_DIR, build.target-dir), it builds there;
  check, clippy, test, bench, run and nextest run lease one while another cargo holds it.

  mmrc cargo --pool-status   this checkout's pooled target dirs, busy or free

";

/// Subcommand entry point. `argv` excludes the program name; `argv[0]` is the subcommand.
pub fn main(argv: Vec<OsString>) -> i32 {
    quiet_on_closed_pipe();
    let Some(cmd) = argv.first().and_then(|a| a.to_str()).map(str::to_owned) else {
        eprint!("{USAGE}");
        return 2;
    };
    if cmd == "cargo" {
        // `mmrc cargo --help`: what mmrc adds, then cargo's own help.
        if argv.len() == 2 && matches!(argv[1].to_str(), Some("--help" | "-h")) {
            print!("{CARGO_HELP}");
        }
        cargo::have_cargo_on_path();
        crate::log::init_cli();
        // Arguments go to cargo untouched (they need not be UTF-8).
        return match elsewhere::elsewhere(argv[1..].to_vec()) {
            elsewhere::Left::Cargo(args) => pool::main(args),
            elsewhere::Left::Exit(code) => code,
        };
    }
    // The binary's and the build script's arguments are passed on untouched.
    if cmd == "run" {
        if argv.len() == 2 && matches!(argv[1].to_str(), Some("--help" | "-h")) {
            print!("{}", usage_of("run"));
            return 0;
        }
        return run::main(&argv[1..]);
    }
    if cmd == "build-script" {
        if argv.len() == 2 && matches!(argv[1].to_str(), Some("--help" | "-h")) {
            print!("{}", usage_of("build-script"));
            return 0;
        }
        return crate::trampoline::main(&argv[1..]);
    }
    let Some(rest) = argv[1..]
        .iter()
        .map(|a| a.to_str().map(str::to_owned))
        .collect::<Option<Vec<String>>>()
    else {
        eprintln!("mmrc: arguments must be UTF-8");
        return 2;
    };
    // `<cmd> --help` prints the usage and never runs the command. `setup` and `uninstall`
    // answer it themselves.
    if asks_help(&cmd, &rest) {
        print!("{}", usage_of(&cmd));
        return 0;
    }
    let res = match cmd.as_str() {
        "daemon" => match rest.as_slice() {
            [] => daemon::run_daemon(),
            // Windows: as the Task Scheduler task runs it (`service::windows`).
            [flag, file] if cfg!(windows) && flag == crate::service::windows::ENV_FILE_ARG => {
                daemon::run_task_daemon(std::path::Path::new(file))
            }
            _ => usage_error(&usage_of("daemon")),
        },
        // `stats` prints JSON anyway: `--json` is accepted (and changes nothing).
        "stats" if rest.iter().any(|a| a != "--json") => usage_error(&usage_of(&cmd)),
        "stop" | "doctor" | "agents" if !rest.is_empty() => usage_error(&usage_of(&cmd)),
        "stop" => daemon::stop(),
        "status" => match rest.as_slice() {
            [] => status::status(false),
            [j] if j == "--json" => status::status(true),
            [h] if h == "--here" => status::here(false),
            [a, b] if [a, b].iter().all(|x| *x == "--here" || *x == "--json") && a != b => {
                status::here(true)
            }
            _ => usage_error("usage: mmrc status [--here] [--json]"),
        },
        "stats" => status::stats(),
        "doctor" => {
            crate::log::init_cli();
            doctor::doctor()
        }
        "clean" => match clean_args(&rest) {
            Ok(()) => clean::clean(&rest),
            Err(e) => usage_error(&format!("mmrc clean: {e}\n{}", usage_of("clean"))),
        },
        "config" => return config::main(&rest),
        // One action, nothing after it (`service install --force` must not install).
        "service" if rest.len() > 1 => return service::main(&[]),
        "service" => return service::main(&rest),
        #[cfg(feature = "test-hooks")]
        "__test-launchctl" => return crate::service::fake_launchctl_main(&rest),
        "setup" => {
            crate::log::init_cli();
            return crate::setup::main(&rest);
        }
        "uninstall" => {
            crate::log::init_cli();
            return crate::uninstall::main(&rest);
        }
        "agents" => agents::agents(),
        "top" => top::main(&rest),
        "menubar" => menubar::main(&rest),
        "farm" => match rest.as_slice() {
            [] => usage_error(farm::USAGE),
            [h] if h == "help" || h == "--help" => {
                println!("{}", farm::USAGE);
                Ok(0)
            }
            _ => farm::main(&rest),
        },
        "metrics" => farm::metrics(&rest),
        "send" => send::main(&rest),
        "priority" => priority::main(&rest),
        "install" => install::main(&rest),
        "incremental" => choice::main::<crate::incremental::Mode>(&rest, |c| c.incremental),
        "dev" => choice::main::<crate::dev::Mode>(&rest, |_| None),
        "offload" => choice::main::<crate::offload::Mode>(&rest, |_| None),
        "help" | "--help" | "-h" => match rest.as_slice() {
            [] => {
                print!("{USAGE}");
                Ok(0)
            }
            [c, ..] if c == "--help" || c == "-h" => {
                print!("{USAGE}");
                Ok(0)
            }
            [c, ..] if c == "farm" => {
                println!("{}", farm::USAGE);
                Ok(0)
            }
            [c, ..] if c == "cargo" => {
                print!("{CARGO_HELP}");
                Ok(0)
            }
            [c, ..] if c == "setup" || c == "uninstall" => {
                let help = vec!["--help".to_string()];
                return if c == "setup" {
                    crate::setup::main(&help)
                } else {
                    crate::uninstall::main(&help)
                };
            }
            [c, ..] if is_subcommand(c) && usage_of(c).lines().count() > 1 => {
                print!("{}", usage_of(c));
                Ok(0)
            }
            [c, ..] => usage_error(&format!("mmrc help: unknown command {c:?}\n\n{USAGE}")),
        },
        "--version" | "-V" => {
            println!("mmrc {} ({})", env!("CARGO_PKG_VERSION"), crate::build());
            // What a daemon checks before it ships this binary to a peer.
            if rest.first().is_some_and(|a| a == "--protocols") {
                println!("wrapper protocol {}", crate::protocol::PROTOCOL_VERSION);
                let peer = crate::remote::proto::PEER_PROTOCOL;
                // The binary of a test's older or newer machine says what its daemon does.
                #[cfg(feature = "test-hooks")]
                let peer = (std::env::var("MMRC_TEST_PEER_PROTOCOL").ok())
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(peer);
                println!("peer protocol {peer}");
                println!("wire {}", crate::WIRE);
                println!("built {}", crate::build_time());
            }
            Ok(0)
        }
        other => {
            eprint!("mmrc: unknown command {other:?}\n\n{USAGE}");
            Ok(2)
        }
    };
    match res {
        Ok(code) => code,
        Err(e) => {
            eprintln!("mmrc {cmd}: {e:#}");
            1
        }
    }
}

/// Subcommands whose `--help` / `-h` (anywhere in their arguments) prints their lines of
/// [`USAGE`] instead of running them.
const HELPED: &[&str] = &[
    "daemon",
    "stop",
    "status",
    "stats",
    "doctor",
    "clean",
    "config",
    "service",
    "agents",
    "top",
    "metrics",
    "menubar",
    "send",
    "priority",
    "incremental",
    "dev",
    "offload",
    "install",
];

/// Whether `mmrc <cmd> <rest>` asks for help ([`HELPED`]).
fn asks_help(cmd: &str, rest: &[String]) -> bool {
    HELPED.contains(&cmd) && rest.iter().any(|a| a == "--help" || a == "-h")
}

/// The lines of [`USAGE`] for subcommand `cmd`, under `usage:`.
fn usage_of(cmd: &str) -> String {
    let name = format!("mmrc {cmd}");
    let mut out = String::from("usage:\n");
    let mut it = USAGE.lines().peekable();
    while let Some(l) = it.next() {
        let t = l.trim_start();
        if t == name || t.strip_prefix(&name).is_some_and(|r| r.starts_with(' ')) {
            out.push_str(l);
            out.push('\n');
            // A description continued on the next line (deeper indent, no command).
            while it
                .peek()
                .is_some_and(|n| n.starts_with("    ") && !n.trim_start().starts_with("mmrc"))
            {
                out.push_str(it.next().unwrap_or_default());
                out.push('\n');
            }
        }
    }
    out
}

/// `mmrc clean`'s arguments are extra store roots: never an option (`--dry-run` is not one),
/// and each must exist, so a mistyped one is never taken for a store while the configured
/// ones are emptied.
fn clean_args(roots: &[String]) -> Result<(), String> {
    for r in roots {
        if r.starts_with('-') {
            return Err(format!("unknown option {r:?} (it takes store roots only)"));
        }
        if !Path::new(r).is_dir() {
            return Err(format!("{r}: no such directory"));
        }
    }
    Ok(())
}

/// A reader of this command's output that goes away (`mmrc doctor | head -1`) ends it as
/// SIGPIPE ends other programs, not in a panic. (SIGPIPE itself stays ignored: a peer or a
/// child that closes its end must not end mmrc.)
fn quiet_on_closed_pipe() {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let gone: &[&str] = if cfg!(windows) {
            &["(os error 109)", "(os error 232)"]
        } else {
            &["(os error 32)"]
        };
        if info.payload().downcast_ref::<String>().is_some_and(|m| {
            m.starts_with("failed printing to stdout") && gone.iter().any(|e| m.contains(e))
        }) {
            std::process::exit(141);
        }
        hook(info);
    }));
}

fn usage_error(msg: &str) -> anyhow::Result<i32> {
    eprintln!("{}", msg.trim_end());
    Ok(2)
}

/// Send one control query to the daemon at `socket`.
pub fn control(socket: &Path, what: Control) -> io::Result<ControlReply> {
    control_within(socket, what, CONTROL_TIMEOUT)
}

/// The version mismatch `e` reports, if it reports one.
pub fn version_mismatch(e: &io::Error) -> Option<&VersionMismatch> {
    e.get_ref()?.downcast_ref::<VersionMismatch>()
}

/// Text from other machines, safe for a terminal (control characters become `?`).
pub(crate) fn farm_printable(s: &str) -> String {
    farm::printable(s)
}

pub(crate) fn control_within(
    socket: &Path,
    what: Control,
    timeout: Duration,
) -> io::Result<ControlReply> {
    crate::protocol::control(socket, what, timeout)
}

/// Why asking the daemon on `socket` failed with `e`, in words; a refusal of this mmrc's version
/// stays as it is, for [`crate::reexec::refused_by`].
fn unanswered(socket: &Path, e: io::Error) -> anyhow::Error {
    if version_mismatch(&e).is_some() {
        return e.into();
    }
    status::not_running(socket, &e)
}

/// Wait (up to [`SETTLE`]) until nothing accepts connections on `socket`.
pub fn wait_until_gone(socket: &Path) -> bool {
    wait_until_gone_within(socket, SETTLE)
}

/// Wait (up to `settle`) until nothing accepts connections on `socket`.
pub fn wait_until_gone_within(socket: &Path, settle: Duration) -> bool {
    let deadline = Instant::now() + settle;
    while UnixStream::connect(socket).is_ok() {
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// Nothing listens on the socket (missing, or a stale file): there is no daemon.
pub fn no_daemon(e: &io::Error) -> bool {
    crate::sys::net::nobody_listens(e)
}

fn human_bytes(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

/// A scripted daemon for tests of the control commands.
#[cfg(test)]
pub(crate) mod fake {
    use crate::protocol::{ClientMsg, ServerMsg, read_frame, server_hello, write_frame};
    use crate::sys::net::UnixListener;
    use std::path::Path;

    /// Listen on `socket` until the test process exits, answering the hello, then the first
    /// frame of every connection with `reply` (`None`: never answer, keep the connection open).
    pub fn daemon(socket: &Path, reply: Option<ServerMsg>) {
        let listener = UnixListener::bind(socket).unwrap();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for conn in listener.incoming() {
                let Ok(mut s) = conn else { continue };
                if !matches!(server_hello(&mut s), Ok(None)) {
                    continue;
                }
                if read_frame::<_, ClientMsg>(&mut s).is_err() {
                    continue;
                }
                if let Some(r) = &reply {
                    let _ = write_frame(&mut s, r);
                }
                held.push(s);
            }
        });
    }

    /// Listen on `socket` until the test process exits as a daemon of protocol 99, build
    /// `b99`: every hello is answered with a mismatch, then the connection is closed.
    pub fn mismatched(socket: &Path) {
        use crate::protocol::{Channel, Hello, read_hello, write_hello_reply};
        let listener = UnixListener::bind(socket).unwrap();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut s) = conn else { continue };
                let Ok(theirs) = read_hello(&mut s) else {
                    continue;
                };
                let ours = Hello {
                    channel: Channel::Local,
                    protocol: 99,
                    build: "b99".into(),
                    wire: 0,
                    time: 0,
                };
                assert_ne!(theirs.protocol, ours.protocol);
                let _ = write_hello_reply(&mut s, false, &ours);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_sizes() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(3 << 30), "3.0 GiB");
    }

    /// The help never advises a bare `mmrc` as the rustc wrapper, which
    /// resolves through each build's `PATH`; it points at `mmrc setup`, which names this
    /// binary by its absolute path.
    #[test]
    fn usage_never_advises_a_bare_wrapper() {
        assert!(!USAGE.contains("RUSTC_WRAPPER=mmrc"), "{USAGE}");
        assert!(!USAGE.contains("rustc-wrapper = \"mmrc\""), "{USAGE}");
        assert!(USAGE.contains("mmrc setup"), "{USAGE}");
    }

    /// Every subcommand a user can run has its own lines in [`USAGE`], so `mmrc help <cmd>`
    /// and `mmrc <cmd> --help` answer for each; a description that goes on to a second line
    /// comes with it.
    #[test]
    fn every_command_has_usage() {
        for cmd in SUBCOMMANDS {
            if matches!(*cmd, "serve" | "remote" | "-h" | "-V" | "--help") {
                continue;
            }
            let u = usage_of(cmd);
            assert!(u.lines().count() > 1, "no usage for {cmd}");
        }
        let doctor = usage_of("doctor");
        assert!(doctor.contains("exit 1 on a FAIL line"), "{doctor}");
        let top = usage_of("top");
        assert!(top.contains("snapshot a second"), "{top}");
        assert!(usage_of("build-script").contains("mmrc build-script <script>"));
        for var in [
            "MMRC_DISABLE",
            "MMRC_NOTICES",
            "MMRC_SEND_TO",
            "MMRC_LOCAL_COMPILES",
            "MMRC_INCREMENTAL",
            "MMRC_DEV",
            "MMRC_OFFLOAD",
            "MMRC_LOG",
            "MMRC_DIR",
            "MMRC_CONFIG",
            "MMRC_SOCKET",
            "MMRC_AUTOSTART",
        ] {
            assert!(USAGE.contains(var), "{var}");
        }
        assert!(usage_of("setup").contains("shows the plan and asks first"));
    }

    /// `--help` or `-h` anywhere after a command `main` runs itself is a request
    /// for its usage, never the command; `clean` takes existing store dirs only.
    #[test]
    fn help_is_never_the_command() {
        let s = |v: &[&str]| v.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        for cmd in [
            "clean", "stop", "service", "daemon", "stats", "doctor", "agents", "top", "metrics",
        ] {
            assert!(asks_help(cmd, &s(&["--help"])), "{cmd}");
            assert!(asks_help(cmd, &s(&["-h"])), "{cmd}");
        }
        assert!(asks_help("service", &s(&["install", "--help"])));
        assert!(asks_help("status", &s(&["--here", "-h"])));
        // Passed through: cargo's, the runner's and clap's own.
        assert!(!asks_help("cargo", &s(&["--help"])));
        assert!(!asks_help("run", &s(&["bin", "--help"])));
        assert!(!asks_help("setup", &s(&["--help"])));
        assert_eq!(
            usage_of("clean"),
            "usage:\n  mmrc clean [<store>...]    empty every store (and the store dirs given) \
             and remove the\n                                 pools of deleted checkouts\n"
        );
        let service = usage_of("service");
        let actions = crate::service::USAGE
            .split(['<', '>'])
            .nth(1)
            .unwrap()
            .split('|');
        for action in actions {
            assert!(
                service.contains(&format!("mmrc service {action} ")),
                "{action}: {service}"
            );
        }
        assert!(usage_of("agents").contains("lines mean, rules, troubleshooting"));
        assert_eq!(usage_of("status").lines().count(), 3);
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().display().to_string();
        assert_eq!(clean_args(&s(&[&dir])), Ok(()));
        for bad in ["--help", "--dry-run", "-n"] {
            assert!(clean_args(&s(&[bad])).is_err(), "{bad}");
        }
        assert!(clean_args(&s(&[&format!("{dir}/missing")])).is_err());
    }
}
