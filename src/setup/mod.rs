//! `mmrc setup`: installing mmrc and matching the toolchain on this machine.
//!
//! Toolchains are never copied between machines: each one installs the exact toolchain itself,
//! with rustup (or, for users who keep it, Homebrew). Setup asks before every change, acts only
//! on this machine, and is safe to re-run. A peer that lacks a toolchain a member's build needs
//! is asked by that member's daemon to install it (`remote::install`): the peer, if its
//! `accept_toolchain_installs` is on, installs the exact rustup toolchain side by side and
//! changes nothing else.
//!
//! The local toolchain listing is here too: the daemon uses it to tell peers which toolchains it
//! can run, and to find the one a job needs.

use crate::Digest;
use crate::config::{self, Config, Paths};
use crate::protocol::Control;
use crate::remote::proto::ToolchainInfo;
use crate::spawn::{self, Io};
use crate::toolchain::{
    Toolchain, ToolchainCache, ToolchainId, ToolchainOrigin, origin_at, toolchain_id,
};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub(crate) mod changes;
pub(crate) mod refresh;
mod storage;
mod sysctl;
pub(crate) mod upgrade;

pub(crate) use changes::Changes;
pub use sysctl::{
    SOMAXCONN, SYSCTL_RECORD, SysctlFacts, SysctlFix, SysctlRecord, SysctlRefusal, maxproc_retry,
    per_uid_share, sysctl_plan, sysctl_plist,
};
pub(crate) use sysctl::{read_sysctl, run_sudo, sudo_program, sysctl_program};

/// `mmrc setup [--yes | --ask-each] [--keep-homebrew] [--dry-run] [--storage DIR] [--build-dir]
/// [--join-token TOKEN]`.
#[derive(clap::Parser, Clone, Debug, Default, PartialEq, Eq)]
#[command(
    name = "mmrc setup",
    about = "Set up this machine for mmrc. Shows the plan and asks first. Safe to re-run.",
    after_help = "Checks the toolchain, installs the daemon's service, points \
                  $CARGO_HOME/config.toml at mmrc, and offers the cargo shim, kernel limits \
                  (macOS), the firewall rules (Windows), the menu bar item or tray icon at \
                  login, a farm and a pointer in coding agents' instruction files. \
                  `mmrc uninstall` undoes it."
)]
pub struct Args {
    /// Apply the plan without showing it and asking first.
    #[arg(short = 'y', long)]
    pub yes: bool,
    /// Ask before each change, instead of showing the whole plan and asking once.
    #[arg(long, conflicts_with_all = ["yes", "dry_run"])]
    pub ask_each: bool,
    /// Keep Homebrew's rust instead of switching to rustup.
    #[arg(long)]
    pub keep_homebrew: bool,
    /// Print the whole plan and change nothing: no install, no file written, no service call.
    #[arg(long)]
    pub dry_run: bool,
    /// Keep mmrc's storage (store, target-dir pools, scratch) in this folder or drive,
    /// moving what is there now.
    #[arg(long, value_name = "DIR")]
    pub storage: Option<PathBuf>,
    /// Keep cargo's intermediate files of every workspace in the storage folder too (final
    /// binaries stay in ./target): an optional include in $CARGO_HOME/config.toml.
    #[arg(long)]
    pub build_dir: bool,
    /// Install no tools beside mmrc (`mmrc install` does it any time).
    #[arg(long)]
    pub no_tools: bool,
    /// Join the farm this token names (`mmrc farm token create` makes one). The environment
    /// variable MMRC_JOIN_TOKEN does the same and stays out of the process list.
    #[arg(long, value_name = "TOKEN")]
    pub join_token: Option<String>,
    /// The plan was shown and agreed to (not `--yes`): setup may ask whether to join a farm
    /// nearby.
    #[arg(skip)]
    pub agreed: bool,
}

/// Who acts: `mmrc setup` (asks, may change defaults, PATH and Homebrew), or the daemon's
/// consented sync (never asks; only installs exact rustup toolchains side by side).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Daemon,
    Interactive,
}

/// One step toward a machine building with the wanted toolchain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolchainAction {
    /// Nothing to do.
    None,
    /// Run this argv on the machine (no question asked).
    Run(Vec<String>),
    /// Ask this question; on yes, run the argv on the machine.
    Ask(Vec<String>, String),
    /// Can't be done here: the fix for the user.
    Refuse(String),
}

/// What one machine has. Gathered directly for this machine and through `remote_shell` for a
/// peer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MachineFacts {
    /// `rustup` on the login PATH, else `$CARGO_HOME/bin/rustup` (`~/.cargo`), else
    /// `<brew prefix>/opt/rustup/bin/rustup`.
    pub rustup: Option<PathBuf>,
    /// The dir holding that rustup and its `rustc` proxy.
    pub proxy_dir: Option<PathBuf>,
    /// `rustup toolchain list`, " (default)" stripped.
    pub toolchains: Vec<String>,
    /// `rustup default`; `None` when unset.
    pub default: Option<String>,
    /// The default toolchain's release (its `rustc -V`), so a channel-named default such as
    /// `stable-<triple>` compares as a version.
    pub default_release: Option<String>,
    /// `rustc` on `$SHELL`'s login PATH.
    pub login_rustc: Option<PathBuf>,
    /// `$SHELL`.
    pub shell: Option<String>,
    pub brew: bool,
    /// The wanted toolchain's components (its `lib/rustlib/components`, as [`components_of`]
    /// reads it); `None` when not asked for, not installed, or not a rustup install.
    pub components: Option<Vec<String>>,
}

/// How a machine's login PATH gets rustup's proxies first.
#[derive(Debug, PartialEq, Eq)]
pub enum PathFix {
    /// The profile already holds the line.
    Present,
    /// Append `line` to `file`.
    Append { file: PathBuf, line: String },
    /// A shell setup can't edit for: the line to add by hand.
    Manual(String),
}

/// Where mmrc on a peer comes from: never a path compiled into the binary.
#[derive(Debug, PartialEq, Eq)]
pub enum InstallSource {
    /// `--source DIR`: this build's commit of that checkout.
    Source(PathBuf),
    /// `--git URL --rev SHA`.
    Git { url: String, rev: String },
    /// The published crate, this version.
    Published(String),
}

/// Whether mmrc is on crates.io yet. Until it is, a peer install needs `--source` or
/// `--git --rev`.
pub(crate) const PUBLISHED: bool = true;

/// The comment that marks setup's PATH line in a profile.
const PATH_MARK: &str = "# mmrc setup: rustup's proxies before Homebrew's rustc";

/// `<state dir>/logs/<SETUP_LOG>`: every setup run's summary.
const SETUP_LOG: &str = "setup.log";

/// The name this machine goes by in questions and the summary.
const LOCAL: &str = "this machine";

/// The user-wide instruction files of the coding agents setup knows, under `HOME`.
const AGENT_INSTRUCTIONS: [&str; 7] = [
    ".claude/CLAUDE.md",
    ".codex/AGENTS.md",
    ".gemini/GEMINI.md",
    ".config/opencode/AGENTS.md",
    ".config/amp/AGENTS.md",
    ".config/goose/.goosehints",
    ".codeium/windsurf/memories/global_rules.md",
];

/// The lines setup offers to add to each of [`AGENT_INSTRUCTIONS`].
pub const AGENT_POINTER: &str = "\
## mmrc
Rust builds on this machine go through mmrc, a shared compile cache; `mmrc:` lines in cargo's output say what a build waits on and what to do (usually nothing).
Before building, run `mmrc agents` once per session: the guide to checking setup, building, where outputs go, planning builds, the rules (don't cancel waiting builds, don't `cargo clean` around it) and troubleshooting. `mmrc status --here` checks a build.
mmrc does all throttling and distribution: it limits compiles by slots and memory, queues them, and spreads them over every machine in the farm. Just run cargo and let it. Do not write scripts, wrappers, queues, locks, watchers or schedulers to manage builds, machines or resources. Do not set `-j`, `CARGO_BUILD_JOBS` or thread counts to throttle, take turns with other agents, check load or memory before building, or keep builds on this machine only (`mmrc send here`, `MMRC_LOCAL_COMPILES`, `MMRC_OFFLOAD=off`).
Never clear `RUSTC_WRAPPER` or set `RUSTC` for cargo: that runs rustc outside mmrc, unlimited and uncached. To bypass mmrc on purpose, set `MMRC_DISABLE=1`, the one way to do it.
Debug builds, checks and tests compile in mmrc's fast mode (`mmrc dev` shows it): set no `opt-level`, threads or nightly for speed in a project; a crate too slow in tests gets its level in `[profile.dev.package.<crate>]`. Release builds are as the project has them.
If `mmrc` is not on PATH, run the path `build.rustc-wrapper` names in `~/.cargo/config.toml` (`~/.mmrc/bin/mmrc` on macOS and Linux).
";

/// The first 16 digits of the BLAKE3 of each pointer earlier versions wrote ([`pointer_digest`]):
/// lines that are exactly one of them are setup's to bring up to date, any others the user's.
const EARLIER_POINTERS: [&str; 7] = [
    "a136a0294d69f08e",
    "0a9cb266dd1a9f21",
    "aaeea9a94048960b",
    "bb0151375347fb2d",
    "ed05167459d39041",
    "e4e31c36f193a868",
    "0fd5f68d53a73944",
];

fn pointer_digest(lines: &str) -> String {
    blake3::hash(lines.as_bytes()).to_hex()[..16].to_string()
}

/// What tells that [`AGENT_POINTER`] is in a file already.
pub(crate) const AGENT_POINTER_MARK: &str = "`mmrc agents`";

/// The agents' instruction files under `home` ([`AGENT_INSTRUCTIONS`]).
pub(crate) fn agent_instruction_files(home: &Path) -> Vec<PathBuf> {
    AGENT_INSTRUCTIONS
        .iter()
        .map(|n| {
            n.split('/')
                .fold(home.to_path_buf(), |p, part| p.join(part))
        })
        .collect()
}

/// What setup puts between an instructions file's `text` and [`AGENT_POINTER`]: one blank line.
fn agent_pointer_joint(text: &str) -> &'static str {
    if text.is_empty() || text.ends_with("\n\n") {
        ""
    } else if text.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    }
}

/// `text` without setup's [`AGENT_POINTER`], matched verbatim, and what setup put before it
/// (uninstall): `joined` as recorded ([`changes::FileWas`]); without a record, a blank line.
/// `None` when the exact lines aren't there: a pointer the user edited is theirs.
pub(crate) fn without_agent_pointer(text: &str, joined: Option<&str>) -> Option<String> {
    let i = text.find(AGENT_POINTER)?;
    let before = &text[..i];
    let before = match joined {
        Some(j) => before.strip_suffix(j).unwrap_or(before),
        None => before
            .strip_suffix('\n')
            .filter(|b| b.ends_with('\n'))
            .unwrap_or(before),
    };
    Some(format!("{before}{}", &text[i + AGENT_POINTER.len()..]))
}

/// `text` with an earlier pointer of setup's replaced by [`AGENT_POINTER`], and the lines
/// replaced. The pointer is a `## mmrc` line and the lines of plain text right under it, up to
/// the first blank line, heading or list item ([`ends_pointer`]); it holds
/// [`AGENT_POINTER_MARK`] and differs from the current pointer. `None` when there is no such
/// block.
pub(crate) fn with_pointer_updated(text: &str) -> Option<(String, String)> {
    if text.contains(AGENT_POINTER) {
        return None;
    }
    let head = AGENT_POINTER.lines().next()?;
    let start = if text.starts_with(&format!("{head}\n")) {
        0
    } else {
        text.find(&format!("\n{head}\n"))? + 1
    };
    let body = start + head.len() + 1;
    let end = body
        + text[body..]
            .split_inclusive('\n')
            .take_while(|l| !ends_pointer(l))
            .map(str::len)
            .sum::<usize>();
    let block = &text[start..end];
    if !block.contains(AGENT_POINTER_MARK) {
        return None;
    }
    let updated = format!("{}{AGENT_POINTER}{}", &text[..start], &text[end..]);
    Some((updated, block.to_string()))
}

/// Whether `lines` ([`with_pointer_updated`]'s) are exactly what an earlier version wrote, not
/// the user's own words or an edit of theirs.
pub(crate) fn earlier_pointer(lines: &str) -> bool {
    let end = if lines.ends_with('\n') { "" } else { "\n" };
    EARLIER_POINTERS.contains(&&*pointer_digest(&format!("{lines}{end}")))
}

/// Whether `line` is past the end of setup's pointer: blank, a heading, or a list item
/// (`- `, `* `, `+ `, `1. `, `1) `), none of which a pointer of setup's has.
fn ends_pointer(line: &str) -> bool {
    let l = line.trim();
    let digits = l.trim_start_matches(|c: char| c.is_ascii_digit());
    l.is_empty()
        || l.starts_with('#')
        || ["- ", "* ", "+ "].iter().any(|m| l.starts_with(m))
        || (digits.len() < l.len() && (digits.starts_with(". ") || digits.starts_with(") ")))
}

/// `text` without setup's marked PATH lines ([`path_line`]), and those lines; `None` when it
/// has none (uninstall).
pub(crate) fn without_path_lines(text: &str) -> Option<(String, Vec<String>)> {
    let ours = |l: &str| l.trim_end().ends_with(PATH_MARK) && !l.trim_start().starts_with('#');
    let removed: Vec<String> = text.lines().filter(|l| ours(l)).map(String::from).collect();
    if removed.is_empty() {
        return None;
    }
    let rest: String = text.split_inclusive('\n').filter(|l| !ours(l)).collect();
    Some((rest, removed))
}

/// Print why setup can't add the pointer (`why`), and the pointer `lines` to add by hand.
fn agent_lines_by_hand(why: &str, lines: &str) {
    if planning() {
        return;
    }
    println!(
        "  [{LOCAL}] {why}. For coding agents, add these lines to your agent instructions:\n{lines}"
    );
}

/// Rounds of act-then-gather-again per machine (each round runs at most one command).
const MAX_ROUNDS: usize = 6;

/// The rustup argv that installs `want` side by side: the minimal profile and `components`
/// ([`wanted_components`] of the toolchain to match), or clippy and rustfmt when there is none to
/// match.
fn install_argv(want: &str, components: Option<&[String]>) -> Vec<String> {
    let mut v = argv(&[
        "rustup",
        "toolchain",
        "install",
        want,
        "--profile",
        "minimal",
    ]);
    // Another host's build, which this machine runs emulated (rustup asks to be told).
    if names_other_host(want) {
        v.push("--force-non-host".into());
    }
    let list = components.map_or_else(|| "clippy,rustfmt".to_string(), |c| c.join(","));
    if !list.is_empty() {
        v.push("--component".into());
        v.push(list);
    }
    v
}

/// The components another machine's copy of the rustup toolchain at `sysroot` must have to
/// match its fingerprint: rustup's record of what is installed there
/// (`lib/rustlib/components`), as [`components_of`] reads it. `None` if there is no record (not
/// a rustup install).
pub fn wanted_components(sysroot: &Path) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(sysroot.join("lib/rustlib/components")).ok()?;
    Some(components_of(&text))
}

/// The components in a `lib/rustlib/components` text, by the names `rustup component add` takes
/// (this host's triple stripped; `-preview` names kept, which every toolchain knows), sorted.
/// Only those another machine needs to run its compiles ([`wanted_component`]).
fn components_of(text: &str) -> Vec<String> {
    let mut v: Vec<String> = text
        .lines()
        .map(|l| strip_triple(l.trim()))
        .filter(|c| !c.is_empty() && wanted_component(c))
        .map(str::to_string)
        .collect();
    v.sort();
    v.dedup();
    v
}

/// Whether component `c` (as [`components_of`] names it) may change the toolchain's
/// fingerprint ([`crate::toolchain`]: the tools, the libraries they load and the host's std), so
/// two machines' installs of one release can only match with it on both or on neither: rustc-dev
/// (its libraries sit beside std) and any component not known to leave it alone. Left alone by
/// the minimal profile's own (`rustc`, `cargo`, `rust-std`, which every install has), other
/// targets' std, the docs, rust-src (the wrapper remaps it), clippy (in a clippy compile's
/// fingerprint only, which a machine without it never asks for), llvm-tools and
/// llvm-bitcode-linker (linker pieces, keyed by compiles that link), and tools rustc never runs
/// (rustfmt, rust-analyzer, miri, rls, rust-analysis).
fn in_fingerprint(c: &str) -> bool {
    !uses_component(c)
        && !matches!(
            c.strip_suffix("-preview").unwrap_or(c),
            "rustc"
                | "cargo"
                | "rust-std"
                | "rustfmt"
                | "rust-analyzer"
                | "miri"
                | "rls"
                | "rust-analysis"
                | "rust-src"
        )
        && !c.starts_with("rust-std-")
        && !c.starts_with("rust-docs")
}

/// Whether a machine needs component `c` to run another's compiles of its toolchain: clippy
/// for clippy compiles, llvm-tools and llvm-bitcode-linker for links (`rust-objcopy` loads
/// llvm-tools' library on macOS), and whatever is [`in_fingerprint`].
fn uses_component(c: &str) -> bool {
    matches!(
        c.strip_suffix("-preview").unwrap_or(c),
        "clippy" | "llvm-tools" | "llvm-bitcode-linker"
    )
}

/// Whether the toolchain at `sysroot` has a component that brings linker pieces, which a peer's
/// copy of the same release may lack: rustup's llvm-tools (the library `rust-objcopy` strips
/// with) or llvm-bitcode-linker.
pub fn brings_link_tools(sysroot: &Path) -> bool {
    wanted_components(sysroot).is_some_and(|c| {
        c.iter()
            .any(|c| uses_component(c) && !c.starts_with("clippy"))
    })
}

/// [`uses_component`] or [`in_fingerprint`]: what a peer's copy of a toolchain is given.
fn wanted_component(c: &str) -> bool {
    uses_component(c) || in_fingerprint(c)
}

/// The cargo target dir `bin` was built into, if it is a build output: an ancestor holding
/// cargo's `CACHEDIR.TAG`, or one named `target`.
fn build_output_dir(bin: &Path) -> Option<PathBuf> {
    let canon = bin.canonicalize().unwrap_or_else(|_| bin.to_path_buf());
    canon
        .ancestors()
        .skip(1)
        .find(|d| d.join("CACHEDIR.TAG").is_file() || d.file_name().is_some_and(|n| n == "target"))
        .map(Path::to_path_buf)
}

fn argv(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| w.to_string()).collect()
}

/// The host triple this binary runs on (a peer must share it).
fn triple() -> String {
    crate::remote::server::host_triple()
}

/// Whether rustup toolchain name `want` ends with a host triple other than this machine's.
fn names_other_host(want: &str) -> bool {
    const HOSTS: [&str; 5] = [
        "-apple-darwin",
        "-pc-windows-msvc",
        "-pc-windows-gnu",
        "-unknown-linux-gnu",
        "-unknown-linux-musl",
    ];
    !want.ends_with(&format!("-{}", triple())) && HOSTS.iter().any(|h| want.ends_with(h))
}

/// The std targets a toolchain of this machine (host `here`) lacks (`has` says which it has)
/// for the units of farm members of hosts `hosts` to compile here: each host other than
/// `here` whose units a `here` machine takes ([`crate::remote::crossing::path_fit`]: a Unix
/// machine takes no Windows machine's), sorted, once each.
fn member_targets_wanted(here: &str, hosts: &[String], has: &dyn Fn(&str) -> bool) -> Vec<String> {
    use crate::remote::crossing::{PathFit, path_fit};
    let mut v: Vec<String> = (hosts.iter())
        .filter(|h| !h.is_empty() && h.as_str() != here)
        .filter(|h| path_fit(h, here) != PathFit::Never && !has(h))
        .cloned()
        .collect();
    v.sort();
    v.dedup();
    v
}

/// `name` without this host's `-<triple>` suffix.
fn strip_triple(name: &str) -> &str {
    let t = triple();
    name.strip_suffix(t.as_str())
        .and_then(|n| n.strip_suffix('-'))
        .unwrap_or(name)
}

/// Whether rustup toolchain `name` is `want` (with or without the `-<triple>` suffix).
fn same_toolchain(name: &str, want: &str) -> bool {
    strip_triple(name) == strip_triple(want)
}

/// The numeric parts of a version: `1.92.0_1` (a Homebrew revision) is `[1, 92, 0]`.
fn version_key(v: &str) -> Option<Vec<u64>> {
    let v = v.split('_').next()?;
    v.split('.').map(|p| p.parse().ok()).collect()
}

/// `a` against `b` as versions; unparsable versions are equal only if identical, else
/// unordered.
fn cmp_versions(a: &str, b: &str) -> Option<Ordering> {
    match (version_key(a), version_key(b)) {
        (Some(x), Some(y)) => Some(x.cmp(&y)),
        _ => (a == b).then_some(Ordering::Equal),
    }
}

/// Release `x` against pin `pin`, compared on the pin's parts only: a two-part pin such as
/// `1.92` stands for every `1.92.x`, so `1.92.1` is neither newer nor older than it.
/// Otherwise as [`cmp_versions`].
fn cmp_release(x: &str, pin: &str) -> Option<Ordering> {
    match (version_key(x), version_key(pin)) {
        (Some(mut a), Some(b)) if b.len() < a.len() => {
            a.truncate(b.len());
            Some(a.cmp(&b))
        }
        _ => cmp_versions(x, pin),
    }
}

/// A rustc release's numeric part: `1.95.0-nightly`, `1.95.0-beta.3` and
/// `1.95.0-nightly-2026-03-01` are all `1.95.0`.
fn numeric_release(v: &str) -> &str {
    v.split('-').next().unwrap_or(v)
}

/// The toolchain to make a machine build with, for a local rustup toolchain `toolchain` of
/// release `release`: its name without the host triple, or the release for an unpinned
/// `stable` (an unpinned `beta`/`nightly` stays as is, and is refused).
pub(crate) fn want_for(toolchain: &str, release: &str) -> String {
    match strip_triple(toolchain) {
        "stable" => release.to_string(),
        name => name.to_string(),
    }
}

/// [`want_for`] to install on another machine, for the toolchain at `sysroot` here: `nightly` and
/// `beta` are another compiler each day, so they are named with the day this one is of
/// (`nightly-2026-12-22`). Without one they stay as they are.
pub(crate) fn want_there(toolchain: &str, release: &str, sysroot: &Path) -> String {
    let want = want_for(toolchain, release);
    match (want.as_str(), channel_date(sysroot)) {
        ("beta" | "nightly", Some(date)) => format!("{want}-{date}"),
        _ => want,
    }
}

/// The day of the channel that rustup installed the toolchain at `sysroot` from, as the manifest
/// it keeps there says before its first table.
fn channel_date(sysroot: &Path) -> Option<String> {
    use std::io::BufRead;
    let at = sysroot.join("lib/rustlib/multirust-channel-manifest.toml");
    let lines = std::io::BufReader::new(std::fs::File::open(at).ok()?).lines();
    let date = (lines.map_while(Result::ok))
        .take_while(|l| !l.starts_with('['))
        .find_map(|l| {
            let value = l.strip_prefix("date")?.trim_start().strip_prefix('=')?;
            Some(value.trim().trim_matches('"').to_string())
        })?;
    let day = date.len() == 10
        && (date.bytes().enumerate()).all(|(i, b)| match i {
            4 | 7 => b == b'-',
            _ => b.is_ascii_digit(),
        });
    day.then_some(date)
}

/// Whether `f`'s default toolchain is a channel (`stable`) whose rustc is release `want`.
fn default_is_release(f: &MachineFacts, want: &str) -> bool {
    f.default
        .as_deref()
        .is_some_and(|d| version_key(strip_triple(d)).is_none())
        && f.default_release.as_deref() == Some(want)
}

/// The rustup path: make a machine build with exactly `want` (a pinned toolchain name, or the
/// release for an unpinned stable) with the components `need` ([`wanted_components`] of the
/// toolchain it must match; `None`: whatever it has). In order: rustup itself, the install (or
/// the missing components), the default. The PATH step is [`path_fix`]. This machine (`local`)
/// whose default is a channel at release `want` builds with it already: nothing to do.
pub fn rustup_actions(
    want: &str,
    need: Option<&[String]>,
    f: &MachineFacts,
    host: &str,
    local: bool,
    mode: Mode,
) -> Vec<ToolchainAction> {
    use ToolchainAction::{Ask, Refuse, Run};
    if f.rustup.is_none() {
        return vec![match (f.brew, mode) {
            (true, Mode::Interactive) => Ask(
                argv(&["brew", "install", "rustup"]),
                format!("install rustup on {host} with Homebrew?"),
            ),
            (true, Mode::Daemon) => Refuse(format!(
                "{host} has no rustup: install it there (brew install rustup)"
            )),
            (false, _) => Refuse(format!(
                "install rustup on {host} (https://rustup.rs), then rerun mmrc setup"
            )),
        }];
    }
    // A member's channel could be any release; this machine's own is what it builds with.
    if !local && (want == "beta" || want == "nightly") {
        return vec![Refuse(
            "pin the toolchain (rust-toolchain.toml) to sync it".to_string(),
        )];
    }
    if local && default_is_release(f, want) {
        return Vec::new();
    }
    let mut out = Vec::new();
    if !f.toolchains.iter().any(|t| same_toolchain(t, want)) {
        // Asked in setup (every change is); the daemon's consented sync runs it.
        out.push(match mode {
            Mode::Interactive => Ask(
                install_argv(want, need),
                format!("install rust {want} on {host} with rustup, side by side?"),
            ),
            Mode::Daemon => Run(install_argv(want, need)),
        });
    } else if let (Some(need), Some(have)) = (need, &f.components) {
        // Installed without components this machine's has: its fingerprint can't match
        // until they are added.
        let missing: Vec<String> = need.iter().filter(|c| !have.contains(c)).cloned().collect();
        // Installed with components this machine's lacks: they are added here or removed
        // there, never by mmrc.
        let extra: Vec<String> = have
            .iter()
            .filter(|c| in_fingerprint(c) && !need.contains(c))
            .cloned()
            .collect();
        if !missing.is_empty() {
            let list = missing.join(", ");
            let mut add = argv(&["rustup", "component", "add", "--toolchain", want]);
            add.extend(missing.iter().cloned());
            out.push(match mode {
                Mode::Interactive => Ask(
                    add,
                    format!(
                        "add {list} to rust {want} on {host}, as this machine's has (its \
                         fingerprint cannot match without)?"
                    ),
                ),
                Mode::Daemon => Run(add),
            });
        }
        if !extra.is_empty() {
            let (list, words) = (extra.join(", "), extra.join(" "));
            let it = if extra.len() == 1 { "it" } else { "them" };
            out.push(Refuse(format!(
                "rust {want} on {host} has {list}, which this machine's lacks (their \
                 fingerprints cannot match): add {it} here (rustup component add --toolchain \
                 {want} {words}) or remove {it} on {host} (rustup component remove \
                 --toolchain {want} {words})"
            )));
        }
    }
    if mode == Mode::Daemon {
        return out;
    }
    let default = f.default.as_deref();
    if default.is_some_and(|d| same_toolchain(d, want)) {
        return out;
    }
    // The default's version: its rustc's, else its name's (`1.92.0-<triple>`).
    let version = f.default_release.clone().or_else(|| {
        default
            .map(strip_triple)
            .filter(|d| version_key(d).is_some())
            .map(str::to_string)
    });
    let now = match (default, &version) {
        (None, _) => "none".to_string(),
        (Some(d), Some(v)) if strip_triple(d) != v => format!("{d}, rust {v}"),
        (Some(d), _) => d.to_string(),
    };
    let ask = || {
        Ask(
            argv(&["rustup", "default", want]),
            format!("make {want} the default rust on {host} (now: {now})?"),
        )
    };
    out.push(match (local, default, &version) {
        // This machine is the reference: its default is asked about, never refused.
        (true, _, _) | (false, None, _) => ask(),
        // Never downgrades: the numeric releases compare (a nightly or beta default by its
        // `1.95.0` part); a default that still doesn't compare is refused, like an unreadable
        // one.
        (false, Some(d), Some(x)) => {
            let target = strip_triple(want);
            match cmp_release(numeric_release(x), numeric_release(target)) {
                Some(Ordering::Greater) if numeric_release(x) == x.as_str() => Refuse(format!(
                    "{host} defaults to newer rust {x}. Upgrade here: rustup toolchain install \
                     {x} && rustup default {x}"
                )),
                Some(Ordering::Greater) => Refuse(format!(
                    "{host} defaults to newer rust {x} ({d}). Setup never downgrades it: move \
                     this machine to it, or run rustup default {want} on {host}"
                )),
                Some(_) => ask(),
                None if x.as_str() == target => ask(),
                None => Refuse(format!(
                    "{host} defaults to {d} (rust {x}), which setup cannot compare with {want}: \
                     if it is older, run rustup default {want} on {host}"
                )),
            }
        }
        // A default of unknown version might be newer: never switched from here.
        (false, Some(d), None) => Refuse(format!(
            "{host} defaults to {d}, whose version setup cannot read: if it is older than \
             {want}, run rustup default {want} on {host}"
        )),
    });
    out
}

/// The login profile setup edits for `shell`: zsh → `~/.zprofile`; bash → the first of
/// `~/.bash_profile`, `~/.bash_login` and `~/.profile` that `exists` (the one login bash reads;
/// `~/.bash_profile` if none does); sh → `~/.profile`; any other shell has none.
fn profile_file(shell: &str, home: &Path, exists: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    let name = Path::new(shell).file_name()?.to_str()?;
    let file = match name {
        "zsh" => ".zprofile",
        "bash" => [".bash_profile", ".bash_login", ".profile"]
            .into_iter()
            .find(|f| exists(&home.join(f)))
            .unwrap_or(".bash_profile"),
        "sh" => ".profile",
        _ => return None,
    };
    Some(home.join(file))
}

/// The login profile of `shell` with the environment read through `getenv`: zsh's
/// `$ZDOTDIR/.zprofile` when `ZDOTDIR` is set (absolute; zsh reads its files there), nushell's
/// `config.nu`, else [`profile_file`].
pub(crate) fn login_profile(
    shell: &str,
    home: &Path,
    getenv: &dyn Fn(&str) -> Option<OsString>,
    exists: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if Path::new(shell).file_name().is_some_and(|n| n == "zsh")
        && let Some(z) = getenv("ZDOTDIR")
            .map(PathBuf::from)
            .filter(|z| z.is_absolute())
    {
        return Some(z.join(".zprofile"));
    }
    if Path::new(shell).file_name().is_some_and(|n| n == "nu") {
        return Some(crate::activation::nu_config(home, getenv));
    }
    profile_file(shell, home, exists)
}

/// The rc file interactive shells of `shell` read after the login profile: zsh's `~/.zshrc`,
/// bash's `~/.bashrc`; other shells: none known.
fn rc_file(shell: &str, home: &Path) -> Option<PathBuf> {
    match Path::new(shell).file_name()?.to_str()? {
        "zsh" => Some(home.join(".zshrc")),
        "bash" => Some(home.join(".bashrc")),
        _ => None,
    }
}

/// What to say when rc file `rc` (its `text`) sets PATH (a line, not a comment, naming it, or
/// a package manager's `shellenv`): interactive shells may then find another rustc than
/// `proxy_rustc`, which setup's login-shell check can't see.
fn rc_path_note(rc: &Path, text: Option<&str>, proxy_rustc: &Path) -> Option<String> {
    let sets_path = text?
        .lines()
        .map(str::trim)
        .any(|l| !l.starts_with('#') && (l.contains("PATH") || l.contains("shellenv")));
    sets_path.then(|| {
        format!(
            "PATH: {} also sets PATH for interactive shells. If `command -v rustc` there is not \
             {}, move setup's line to the end of {}",
            rc.display(),
            proxy_rustc.display(),
            rc.display()
        )
    })
}

/// The marked line that puts `proxy_dir` first on PATH, in POSIX syntax.
#[cfg(test)]
fn path_line(proxy_dir: &Path) -> String {
    path_line_in("sh", proxy_dir)
}

/// The marked line that puts `proxy_dir` first on PATH, in `shell`'s own syntax.
fn path_line_in(shell: &str, proxy_dir: &Path) -> String {
    let shell = Path::new(shell).file_name().and_then(|n| n.to_str());
    let sh = !matches!(shell, Some("nu" | "xonsh" | "elvish"));
    let mut q = String::new();
    for c in proxy_dir.display().to_string().chars() {
        if matches!(c, '"' | '\\') || (sh && matches!(c, '$' | '`')) {
            q.push('\\');
        }
        q.push(c);
    }
    let set = match shell {
        Some("nu") => {
            format!("$env.PATH = ($env.PATH | split row (char esep) | prepend \"{q}\" | uniq)")
        }
        Some("csh" | "tcsh") => format!("setenv PATH \"{q}:$PATH\""),
        Some("xonsh") => format!("$PATH.insert(0, \"{q}\")"),
        Some("elvish") => format!("set paths = [\"{q}\" $@paths]"),
        _ => format!("export PATH=\"{q}:$PATH\""),
    };
    format!("{set}  {PATH_MARK}")
}

/// Where setup's PATH line goes for login shell `shell` ([`login_profile`]: zsh →
/// `~/.zprofile`, or `$ZDOTDIR/.zprofile`; bash → the login file bash reads, of those `exists`
/// tells; sh → `~/.profile`); any other shell → Manual. `Present` when the profile, holding
/// `profile`, already has the marked line.
fn path_fix_with(
    shell: &str,
    home: &Path,
    proxy_dir: &Path,
    profile: Option<&str>,
    exists: &dyn Fn(&Path) -> bool,
    getenv: &dyn Fn(&str) -> Option<OsString>,
) -> PathFix {
    let line = path_line_in(shell, proxy_dir);
    let Some(file) = login_profile(shell, home, getenv, exists) else {
        return PathFix::Manual(line);
    };
    if profile.is_some_and(|p| p.lines().any(|l| l.trim() == line)) {
        return PathFix::Present;
    }
    PathFix::Append { file, line }
}

/// The commit a build was made from: `<tag>-<n>-g<hash>` (build.rs's `git describe --long`,
/// at a tag too) or `<hash>` (no tags), less `-dirty`. A build from outside git (its version
/// only) has none.
pub(crate) fn build_commit(build: &str) -> Option<&str> {
    let b = build.strip_suffix("-dirty").unwrap_or(build);
    let hash = match b.rfind("-g") {
        Some(i) => &b[i + 2..],
        None => b,
    };
    (hash.len() >= 7 && hash.chars().all(|c| c.is_ascii_hexdigit())).then_some(hash)
}

/// Config file `text` with `key = <on>` as its first line, after a byte-order mark it starts
/// with (TOML allows one only there).
pub(crate) fn with_top_key(key: &str, on: impl std::fmt::Display, text: &str) -> String {
    let (bom, body) = match text.strip_prefix('\u{feff}') {
        Some(body) => ("\u{feff}", body),
        None => ("", text),
    };
    format!("{bom}{key} = {on}\n{body}")
}

/// Setup's question about encryption at rest.
const ENCRYPT_QUESTION: &str = "encrypt the cache on disk with a key kept in this machine's \
     secret store? It protects cached code on a stolen disk that has no full-disk encryption. \
     Cache hits are slower (outputs are decrypted, not cloned). (`encrypt_cache` in the \
     config; changing it converts the cache in the background)";

/// Setup's question for `janitor`, for config `c`: everything a yes allows,
/// at the ages the daemon uses. With `tidy` on, the daily tidy pass also
/// reclaims, with no disk pressure, target dirs whose checkout is gone and any long idle.
fn janitor_question(c: &Config) -> String {
    use crate::daemon::server::{GONE_IDLE, STALE_IDLE, TARGET_IDLE};
    let days = |d: std::time::Duration| match d.as_secs() / 86_400 {
        1 => "1 day".to_string(),
        n => format!("{n} days"),
    };
    let mut when = format!("when a disk runs low (idle {})", days(TARGET_IDLE));
    if c.tidy() {
        when = format!(
            "{when}, when their checkout is gone (idle {}), or once idle {} on any disk",
            days(c.gone_idle().unwrap_or(GONE_IDLE)),
            days(c.stale_idle().unwrap_or(STALE_IDLE))
        );
    }
    format!(
        "may mmrc delete target dirs it built, never one in use: {when}? (`janitor` in the \
         config{})",
        if c.tidy() {
            ". `tidy = false` keeps only the low-disk case"
        } else {
            ""
        }
    )
}

/// Where setup keeps its records: a per-user app-state dir, the same whatever
/// `MMRC_CONFIG` or `MMRC_DIR` say: `~/Library/Application Support/mmrc` on macOS,
/// `%APPDATA%\mmrc\setup` on Windows, `$XDG_STATE_HOME/mmrc` (default `~/.local/state/mmrc`)
/// elsewhere (a relative one is ignored, as the XDG specification says: an uninstall run in
/// another dir would not find the records).
pub(crate) fn records_dir() -> PathBuf {
    let home = crate::fsutil::home_dir();
    if cfg!(target_os = "macos") {
        return home.join("Library/Application Support/mmrc");
    }
    if cfg!(windows) {
        return std::env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .map_or_else(|| home.join("AppData").join("Roaming"), PathBuf::from)
            .join("mmrc")
            .join("setup");
    }
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".local/state"))
        .join("mmrc")
}

/// `<records_dir>/<name>`: a record of what setup changed (never in the state dir, a cache dir
/// macOS may empty).
pub(crate) fn record_file(name: &str) -> PathBuf {
    records_dir().join(name)
}

/// `s` as a TOML string.
fn toml_str(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

// ---- machines ----

/// A machine setup acts on.
#[derive(Clone, Copy, Debug)]
enum Machine {
    Local,
}

impl Machine {
    fn name(&self) -> &str {
        match self {
            Machine::Local => LOCAL,
        }
    }

    fn is_local(&self) -> bool {
        matches!(self, Machine::Local)
    }

    /// `words` as a command on this machine: run directly here (in `/`, so no
    /// `rust-toolchain.toml` redirects a rustup proxy).
    fn command(&self, words: &[&str]) -> Result<Command, String> {
        match self {
            Machine::Local => {
                let mut c = Command::new(words[0]);
                c.args(&words[1..]).current_dir("/");
                Ok(c)
            }
        }
    }

    /// [`Machine::command`] as a [`spawn::Spec`]: our environment with the command's own
    /// variable changes, and `/` here.
    ///
    /// Two things a `Command` does that a `Spec` built from it can't see:
    /// `env_clear` (never called), and a bare program found in the command's own `PATH` (the
    /// spawn helper looks in ours; the command never sets `PATH`).
    fn spec(&self, words: &[&str]) -> Result<spawn::Spec, String> {
        let c = self.command(words)?;
        let mut env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
        for (k, v) in c.get_envs() {
            env.retain(|(have, _)| have != k);
            if let Some(v) = v {
                env.push((k.to_owned(), v.to_owned()));
            }
        }
        debug_assert!(
            c.get_envs().all(|(k, _)| k != "PATH"),
            "a PATH for the child would not pick its program"
        );
        Ok(spawn::Spec {
            program: PathBuf::from(c.get_program()),
            args: c.get_args().map(OsString::from).collect(),
            env,
            cwd: c.get_current_dir().map(Path::to_path_buf),
        })
    }

    /// Run `words` (described as `what`), capturing stdout. `Err` says what failed, or that
    /// it printed nothing for [`SILENT`].
    ///
    /// Through [`spawn::spawn_long_lived`]: the daemon runs `rustup toolchain install` for a
    /// member this way, for minutes, while its other threads run commands of their own.
    fn capture(&self, words: &[&str], what: &str) -> Result<String, String> {
        let out = output_unless_silent(&self.spec(words)?, SILENT)
            .map_err(|e| format!("{what} on {}: {e}", self.name()))?;
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
        }
        Err(self.failure(what, out.status.code(), &out.stderr))
    }

    /// Run `words` (described as `what`) with its output shown. A long-lived child (`cargo
    /// install` runs for minutes): through [`spawn::spawn_long_lived`].
    fn show(&self, words: &[&str], what: &str) -> Result<(), String> {
        let spec = self.spec(words)?;
        let st = spawn::spawn_long_lived(&spec, [Io::Null, Io::Inherit, Io::Inherit], &[], false)
            .and_then(|mut c| c.wait())
            .map_err(|e| format!("{what} on {}: {e}", self.name()))?;
        if st.success() {
            return Ok(());
        }
        Err(self.failure(what, st.code(), &[]))
    }

    /// Why `what` failed with exit `code` and `stderr`.
    fn failure(&self, what: &str, code: Option<i32>, stderr: &[u8]) -> String {
        let err = String::from_utf8_lossy(stderr);
        let last = err
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("");
        let code = code.map_or("a signal".to_string(), |c| format!("exit {c}"));
        if last.is_empty() {
            format!("{what} failed on {} ({code})", self.name())
        } else {
            format!("{what} failed on {} ({code}): {last}", self.name())
        }
    }
}

/// How long a command run for its output may print nothing before it is ended: one that hangs
/// (on a lock, on a drive that does not answer) would hold up every later install a member asks
/// for. Long, since a rustup without a terminal prints a line per component and nothing while it
/// downloads one: 100 MB on a slow line take this long.
const SILENT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// How long the output of a command that has ended is still read when something it started holds
/// it open: what the command printed is in the pipes by then.
const ENDED: std::time::Duration = std::time::Duration::from_secs(3);

/// [`spawn::output`] of `spec`, killed once it has printed nothing for `limit`: an
/// [`io::ErrorKind::TimedOut`] error then. What it leaves running is not waited for ([`ENDED`]).
fn output_unless_silent(
    spec: &spawn::Spec,
    limit: std::time::Duration,
) -> io::Result<std::process::Output> {
    use std::io::Read;
    use std::sync::mpsc;
    use std::time::Instant;
    let mut child = spawn::spawn_long_lived(spec, [Io::Null, Io::Pipe, Io::Pipe], &[], false)?;
    let (tx, rx) = mpsc::channel::<io::Result<(usize, Vec<u8>)>>();
    // On threads of their own, which end with the pipes: what the child started may hold those
    // after it.
    for (i, pipe) in [child.stdout.take(), child.stderr.take()]
        .into_iter()
        .enumerate()
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            let Some(mut pipe) = pipe else { return };
            loop {
                let part = match pipe.read(&mut chunk) {
                    Ok(0) => return,
                    Ok(n) => Ok((i, chunk[..n].to_vec())),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => Err(e),
                };
                let last = part.is_err();
                if tx.send(part).is_err() || last {
                    return;
                }
            }
        });
    }
    drop(tx);
    let mut read = [Vec::new(), Vec::new()];
    let mut heard = Instant::now();
    let mut ended = None;
    let status = loop {
        if ended.is_none() {
            ended = child.try_wait()?.map(|st| (st, Instant::now()));
        }
        let wait = match ended {
            Some((st, at)) => match ENDED.checked_sub(at.elapsed()) {
                Some(left) => left,
                None => break st,
            },
            // A look now and then whether it has ended.
            None => limit.min(std::time::Duration::from_secs(1)),
        };
        match rx.recv_timeout(wait) {
            Ok(Ok((i, part))) => {
                heard = Instant::now();
                read[i].extend(part);
            }
            Ok(Err(e)) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break child.wait()?,
            Err(mpsc::RecvTimeoutError::Timeout) if ended.is_some() || heard.elapsed() < limit => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _ = child.kill();
                // Not waited for here: one stuck in a system call ends only when that does.
                std::thread::spawn(move || child.wait());
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("ended, it printed nothing for {} s", limit.as_secs()),
                ));
            }
        }
    };
    let [stdout, stderr] = read;
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

/// What [`gather`] finds out, besides the [`MachineFacts`].
#[derive(Clone, Debug, Default)]
struct Gathered {
    facts: MachineFacts,
    home: PathBuf,
    /// `brew`, as found.
    brew: Option<PathBuf>,
    /// `cargo` on the login PATH.
    cargo: Option<String>,
    /// `mmrc` on the login PATH.
    mmrc: Option<PathBuf>,
    /// `$RUSTUP_HOME` and `$HOMEBREW_PREFIX` as the login shell has them.
    rustup_home: Option<String>,
    brew_prefix: Option<String>,
    /// Which of `~/.bash_profile`, `~/.bash_login` and `~/.profile` exist (file names).
    profiles: Vec<String>,
    /// `$SHELL` could not be run as a login shell (one that is neither POSIX nor csh-like):
    /// the tools were looked for on the PATH setup was started with instead.
    login_unread: bool,
    /// The login shell's `PATH`, when it was read.
    login_path: Option<String>,
    /// `$HOMEBREW_PREFIX` as the login shell sets it (`brew_prefix` may come from `brew`).
    login_prefix: Option<String>,
}

impl Gathered {
    /// Where rustup keeps its toolchains.
    fn rustup_home(&self) -> PathBuf {
        self.rustup_home
            .as_deref()
            .map_or_else(|| self.home.join(".rustup"), PathBuf::from)
    }

    /// The env words that run a tool on the machine as its login shell would; brew neither
    /// updates itself nor removes other formulae an uninstall leaves unneeded. None on Windows,
    /// which has no `env` program: there the tools were found with this process's environment
    /// ([`gather_windows`]), which the tool inherits.
    fn env_words(&self) -> Vec<String> {
        if cfg!(windows) {
            return Vec::new();
        }
        let mut w = vec![
            "env".to_string(),
            "HOMEBREW_NO_AUTO_UPDATE=1".to_string(),
            "HOMEBREW_NO_AUTOREMOVE=1".to_string(),
        ];
        if let Some(h) = &self.rustup_home {
            w.push(format!("RUSTUP_HOME={h}"));
        }
        w
    }
}

/// What a [`gather`] asks the machine's tools, beyond locating them.
#[derive(Clone, Copy, Debug)]
enum Probe<'a> {
    /// Nothing: paths and the login shell only.
    Paths,
    /// `rustup --version`, `toolchain list` and `default`.
    Rustup,
    /// [`Probe::Rustup`], and the components of this toolchain ([`MachineFacts::components`]).
    Toolchain(&'a str),
}

#[cfg(windows)]
mod gather_windows;

/// The fact-gathering script (POSIX sh; `$1` is the probe). One login shell run reads the
/// login environment (`PATH` and the toolchain homes), in which the tools are looked for;
/// then rustup and brew are located (and queried, per the probe). Prints `@@<key>` lines, each
/// followed by its value lines.
///
/// The login shell runs only `echo` and `printenv`, which every shell runs alike: with `-lc`,
/// or for csh and tcsh (which take `-l` only as their sole flag) with `-l` and the commands on
/// stdin, or for nushell (which takes the commands after `-lc` for a file name) with its own
/// `print` and `-l -c`. A shell that can't be run so (`@@login unread`), or `$4` = `skip`: the
/// tools are looked for on the PATH this script was started with. Without `$SHELL` (a daemon's
/// environment), `$3` is the login shell (the password database's).
const GATHER: &str = r#"
if [ -z "${SHELL:-}" ] && [ -n "${3:-}" ]; then SHELL=$3; fi
P='echo @@PATH; printenv PATH; echo @@RUSTUP_HOME; printenv RUSTUP_HOME; echo @@HOMEBREW_PREFIX; printenv HOMEBREW_PREFIX; echo @@end'
N='print "@@PATH"; print ($env.PATH | split row (char esep) | str join (char esep)); print "@@RUSTUP_HOME"; print ($env.RUSTUP_HOME? | default ""); print "@@HOMEBREW_PREFIX"; print ($env.HOMEBREW_PREFIX? | default ""); print "@@end"'
L=
if [ -n "${SHELL:-}" ] && [ "${4:-}" != skip ] && [ "${4:-}" != kept ]; then
  case ${SHELL##*/} in
  nu) L=$("$SHELL" -l -c "$N" </dev/null 2>/dev/null) ;;
  csh|tcsh) L=$(printf '%s\n' "$P" | "$SHELL" -l 2>/dev/null) ;;
  *) L=$("$SHELL" -lc "$P" </dev/null 2>/dev/null) ;;
  esac
fi
lv() { printf '%s\n' "$L" | awk -v k="@@$1" 'f { if (substr($0, 1, 2) != "@@") print; exit } $0 == k { f = 1 }'; }
abs() { case $1 in /*) printf '%s\n' "$1" ;; esac; }
if [ "${4:-}" = kept ]; then
  login=read; lp=$5; rh=$6; bp=$7
elif printf '%s\n' "$L" | grep -qx @@end; then
  login=read; lp=$(lv PATH); rh=$(lv RUSTUP_HOME); bp=$(lv HOMEBREW_PREFIX)
else
  login=unread; lp=$PATH; rh=${RUSTUP_HOME:-}; bp=${HOMEBREW_PREFIX:-}
fi
lb=$bp
on() ( PATH=$lp; command -v "$1" 2>/dev/null )
rustc=$(abs "$(on rustc)")
rustup=$(abs "$(on rustup)")
cargo=$(abs "$(on cargo)")
brew=$(abs "$(on brew)")
mmrc=$(abs "$(on mmrc)")
if [ -n "$rh" ]; then export RUSTUP_HOME="$rh"; fi
if [ -z "$brew" ]; then
  for b in ${bp:+"$bp/bin/brew"} /opt/homebrew/bin/brew /usr/local/bin/brew /home/linuxbrew/.linuxbrew/bin/brew; do
    if [ -x "$b" ]; then brew=$b; break; fi
  done
fi
if [ -z "$bp" ] && [ -n "$brew" ]; then bp=$(dirname "$(dirname "$brew")"); fi
cb=${CARGO_HOME:-$HOME/.cargo}/bin
if [ -z "$rustup" ] && [ -x "$cb/rustup" ]; then rustup=$cb/rustup; fi
if [ -z "$rustup" ] && [ -n "$bp" ] && [ -x "$bp/opt/rustup/bin/rustup" ]; then rustup=$bp/opt/rustup/bin/rustup; fi
rp() { [ -e "$1" ] || return 1; realpath "$1" 2>/dev/null || readlink -f "$1" 2>/dev/null; }
isproxy() { a=$(rp "$1/rustc") && b=$(rp "$1/rustup") && [ -n "$a" ] && [ "${a%/*}" = "${b%/*}" ]; }
proxy=
if [ -n "$rustup" ] && isproxy "${rustup%/*}"; then proxy=${rustup%/*}
elif [ -n "$bp" ] && isproxy "$bp/opt/rustup/bin"; then proxy=$bp/opt/rustup/bin
elif isproxy "$cb"; then proxy=$cb
fi
case $1 in
rustup|toolchain:*)
  if [ -n "$rustup" ] && "$rustup" --version >/dev/null 2>&1; then
    echo @@toolchains; "$rustup" toolchain list 2>/dev/null
    d=$("$rustup" default 2>/dev/null)
    echo @@default; printf '%s\n' "$d"
    n=${d%% *}
    if [ -n "$n" ]; then
      echo @@default_release; "${RUSTUP_HOME:-$HOME/.rustup}/toolchains/$n/bin/rustc" -V 2>/dev/null
    fi
    case $1 in toolchain:*)
      t=${1#toolchain:}
      for n in "$t" "$t-$2"; do
        f="${RUSTUP_HOME:-$HOME/.rustup}/toolchains/$n/lib/rustlib/components"
        if [ -f "$f" ]; then echo @@components; cat "$f"; echo; break; fi
      done ;;
    esac
  else
    rustup=
  fi ;;
esac
echo @@profiles
for f in .bash_profile .bash_login .profile; do
  if [ -e "$HOME/$f" ]; then printf '%s\n' "$f"; fi
done
echo @@home; printf '%s\n' "$HOME"
echo @@shell; printf '%s\n' "${SHELL:-}"
echo @@login; printf '%s\n' "$login"
echo @@login_path; if [ "$login" = read ]; then printf '%s\n' "$lp"; fi
echo @@login_prefix; printf '%s\n' "$lb"
echo @@rustc; printf '%s\n' "$rustc"
echo @@rustup; printf '%s\n' "$rustup"
echo @@proxy_dir; printf '%s\n' "$proxy"
echo @@cargo; printf '%s\n' "$cargo"
echo @@brew; printf '%s\n' "$brew"
echo @@mmrc; printf '%s\n' "$mmrc"
echo @@rustup_home; printf '%s\n' "$rh"
echo @@brew_prefix; printf '%s\n' "$bp"
"#;

/// `@@<key>` sections of `out`: each key's following lines.
fn sections(out: &str) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    let mut key: Option<String> = None;
    for line in out.lines() {
        if let Some(k) = line.strip_prefix("@@") {
            key = Some(k.trim().to_string());
            map.entry(k.trim().to_string()).or_default();
        } else if let Some(k) = &key {
            map.entry(k.clone()).or_default().push(line.to_string());
        }
    }
    map
}

/// A toolchain name from a `rustup toolchain list` or `rustup default` line.
fn toolchain_name(line: &str) -> Option<String> {
    let l = line.trim();
    if l.is_empty() || l.starts_with("no ") || l.starts_with("error") || l.starts_with("info") {
        return None;
    }
    Some(l.split(" (").next().unwrap_or(l).trim().to_string())
}

fn parse_gathered(out: &str) -> Gathered {
    let s = sections(out);
    let one = |k: &str| {
        s.get(k)
            .and_then(|v| v.first())
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
    };
    let path = |k: &str| one(k).map(PathBuf::from);
    let rustup = path("rustup");
    let brew = path("brew");
    let facts = MachineFacts {
        // The dir whose `rustc` is rustup's proxy, which the gather script found: not always
        // `rustup`'s own dir (Homebrew links `rustup` alone into its `bin`, next to Homebrew
        // rust's `rustc`, and keeps the proxies in `opt/rustup/bin`).
        proxy_dir: path("proxy_dir"),
        rustup,
        toolchains: s
            .get("toolchains")
            .map(|v| v.iter().filter_map(|l| toolchain_name(l)).collect())
            .unwrap_or_default(),
        default: s
            .get("default")
            .and_then(|v| v.iter().find_map(|l| toolchain_name(l))),
        // `rustc 1.93.0 (<hash> <date>)`.
        default_release: one("default_release")
            .and_then(|l| l.split_whitespace().nth(1).map(str::to_string)),
        login_rustc: path("rustc"),
        shell: one("shell"),
        brew: brew.is_some(),
        components: s.get("components").map(|v| components_of(&v.join("\n"))),
    };
    Gathered {
        facts,
        home: path("home").unwrap_or_else(|| PathBuf::from("/")),
        brew,
        cargo: one("cargo"),
        mmrc: path("mmrc"),
        rustup_home: one("rustup_home"),
        brew_prefix: one("brew_prefix"),
        profiles: s.get("profiles").cloned().unwrap_or_default(),
        login_unread: one("login").as_deref() == Some("unread"),
        login_path: one("login_path"),
        login_prefix: one("login_prefix"),
    }
}

/// This machine's login environment, as setup gathers it: the cargo beside its rustup proxies
/// (else on its login `PATH`, unless it is mmrc's own) and its toolchain homes.
pub(crate) fn login_env() -> Result<crate::farm::upgrade::LoginEnv, String> {
    let g = gather(Machine::Local, Probe::Paths)?;
    let cargo = g
        .facts
        .proxy_dir
        .as_ref()
        .map(|d| {
            d.join(crate::sys::fs::exe_name("cargo"))
                .display()
                .to_string()
        })
        .or_else(|| {
            g.cargo
                .clone()
                .filter(|c| !Path::new(c).starts_with(g.home.join(".mmrc")))
        });
    Ok(crate::farm::upgrade::LoginEnv {
        cargo,
        rustup_home: g.rustup_home,
        brew_prefix: g.brew_prefix,
    })
}

/// The rustc of this machine's login `PATH`, and whether it is rustup's proxy.
fn login_rustc() -> Option<(PathBuf, bool)> {
    let f = gather(Machine::Local, Probe::Paths).ok()?.facts;
    let rustc = f.login_rustc?;
    let proxy = |d: PathBuf| d.join(crate::sys::fs::exe_name("rustc")) == rustc;
    let proxied = f.proxy_dir.is_some_and(proxy);
    Some((rustc, proxied))
}

/// This machine's login shell's `PATH`, and `RUSTUP_HOME` and `HOMEBREW_PREFIX` as setup
/// gathers them: the environment plain cargo runs in for the user. Empty when the login shell
/// could not be read (and on Windows, where processes have the user's environment).
pub(crate) fn login_shell_env() -> Vec<(String, String)> {
    gather(Machine::Local, Probe::Paths)
        .map(|g| login_vars(&g))
        .unwrap_or_default()
}

/// [`login_shell_env`] of `g`.
fn login_vars(g: &Gathered) -> Vec<(String, String)> {
    let Some(path) = &g.login_path else {
        return Vec::new();
    };
    [
        ("PATH", Some(path)),
        ("RUSTUP_HOME", g.rustup_home.as_ref()),
        ("HOMEBREW_PREFIX", g.brew_prefix.as_ref()),
    ]
    .into_iter()
    .filter_map(|(k, v)| Some((k.to_string(), v?.clone())))
    .collect()
}

/// When the login shell last did not end within [`login_shell_limit`].
static LOGIN_SHELL_HUNG: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// How long a login shell that did not end is not run again: setup asks it once, and a daemon,
/// which runs for weeks, has its `PATH` again once what held it up is over.
const HUNG_FOR: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Whether the login shell, which last did not end at `hung`, is not run at `now`.
fn left_alone(hung: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    hung.is_some_and(|t| now.saturating_duration_since(t) < HUNG_FOR)
}

/// What the login shell said (its `PATH`, `RUSTUP_HOME` and `HOMEBREW_PREFIX`), kept by
/// [`gather`] while a setup changes nothing: a profile can take seconds, and a setup gathers
/// some ten times. `None`: not kept, so every gather runs the shell (in the daemon, too).
static KEPT_LOGIN: std::sync::Mutex<Option<Option<[String; 3]>>> = std::sync::Mutex::new(None);

/// Forget what the login shell said, and keep what it says next (`on`) or run it each time: from
/// a setup's first change on, which may be to a profile or to what one runs.
fn keep_login(on: bool) {
    *KEPT_LOGIN.lock().unwrap_or_else(|p| p.into_inner()) = on.then_some(None);
}

/// How long the login shell (with the quick questions to rustup beside it) may take.
fn login_shell_limit() -> std::time::Duration {
    #[cfg(feature = "test-hooks")]
    if let Some(s) = std::env::var("MMRC_TEST_LOGIN_SHELL_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return std::time::Duration::from_secs(s);
    }
    std::time::Duration::from_secs(30)
}

/// What machine `m` has, as `probe` asks.
fn gather(m: Machine, probe: Probe) -> Result<Gathered, String> {
    let arg = match probe {
        Probe::Paths => "paths".to_string(),
        Probe::Rustup => "rustup".to_string(),
        Probe::Toolchain(t) => format!("toolchain:{t}"),
    };
    #[cfg(windows)]
    if matches!(m, Machine::Local) {
        return Ok(parse_gathered(&gather_windows::gather(&arg, &triple())));
    }
    let shell = crate::sys::passwd_shell()
        .map(|s| s.display().to_string())
        .unwrap_or_default();
    let host = triple();
    let words =
        |login: &'static str| ["sh", "-c", GATHER, "mmrc-setup", &arg, &host, &shell, login];
    let what = "gathering toolchain facts";
    let kept = || KEPT_LOGIN.lock().unwrap_or_else(|p| p.into_inner());
    let said = kept().clone().flatten();
    if let Some([path, rustup_home, prefix]) = &said {
        let mut words = words("kept").to_vec();
        words.extend([path.as_str(), rustup_home, prefix]);
        return Ok(parse_gathered(&m.capture(&words, what)?));
    }
    let hung = || LOGIN_SHELL_HUNG.lock().unwrap_or_else(|p| p.into_inner());
    let last = *hung();
    if !left_alone(last, std::time::Instant::now()) {
        let limit = login_shell_limit();
        match spawn::session_output_within(&m.spec(&words("run"))?, limit) {
            Ok(out) if out.status.success() => {
                let g = parse_gathered(&String::from_utf8_lossy(&out.stdout));
                if let (Some(keep), Some(path)) = (kept().as_mut(), &g.login_path) {
                    let or_none = |v: &Option<String>| v.clone().unwrap_or_default();
                    *keep = Some([
                        path.clone(),
                        or_none(&g.rustup_home),
                        or_none(&g.login_prefix),
                    ]);
                }
                return Ok(g);
            }
            Ok(out) => return Err(m.failure(what, out.status.code(), &out.stderr)),
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {}
            Err(e) => return Err(format!("{what} on {}: {e}", m.name())),
        }
        *hung() = Some(std::time::Instant::now());
        let named = std::env::var("SHELL").ok().filter(|s| !s.is_empty());
        println!(
            "mmrc: your login shell ({}) did not end within {} s (its profile waits for \
             something): going on without the PATH it sets",
            named.as_deref().unwrap_or(&shell),
            limit.as_secs()
        );
    }
    Ok(parse_gathered(&m.capture(&words("skip"), what)?))
}

/// Run a [`ToolchainAction`]'s argv on `m`: its `rustup`/`brew` as gathered, in the login
/// shell's toolchain homes, with `HOMEBREW_NO_AUTO_UPDATE=1` ([`Gathered::env_words`]).
fn action_words(g: &Gathered, argv: &[String]) -> Result<Vec<String>, String> {
    let prog = match argv[0].as_str() {
        "rustup" => g.facts.rustup.clone().ok_or("no rustup")?,
        "brew" => g.brew.clone().ok_or("no brew")?,
        other => PathBuf::from(other),
    };
    let mut w = g.env_words();
    w.push(prog.display().to_string());
    w.extend(argv[1..].iter().cloned());
    Ok(w)
}

/// After `argv` ran on `m`: if it was a rustup toolchain install of a toolchain `m` did not have
/// (`before`, as gathered before it ran), record on `m` that mmrc installed that toolchain (only
/// such toolchains are ever uninstalled, by `m`'s own daemon, once unused; a user's own
/// toolchain never is). See [`record_installed_on`].
fn record_install(m: &Machine, local_dir: &Path, argv: &[String], before: &MachineFacts) {
    if let Some(name) = newly_installed(argv, before) {
        record_installed_on(m, local_dir, name);
    }
}

/// The toolchain `argv` installs, if it is a rustup toolchain install of one the machine did
/// not have (`before`).
fn newly_installed<'a>(argv: &'a [String], before: &MachineFacts) -> Option<&'a str> {
    let [rustup, toolchain, install, name, ..] = argv else {
        return None;
    };
    if (rustup.as_str(), toolchain.as_str(), install.as_str()) != ("rustup", "toolchain", "install")
        || before.toolchains.iter().any(|t| same_toolchain(t, name))
    {
        return None;
    }
    Some(name)
}

/// Record that mmrc installed toolchain `name`, in `local_dir` (the state dir). Best effort:
/// an unrecorded toolchain is only never removed.
fn record_installed_on(m: &Machine, local_dir: &Path, name: &str) {
    let res = crate::daemon::janitor::record_installed(local_dir, name).map_err(|e| e.to_string());
    if let Err(e) = res {
        tracing::warn!("recording the install of {name} on {}: {e}", m.name());
    }
}

/// Install rustup toolchain `want` with components `need` on this machine (named `name` in
/// the farm), side by side, as a member asked (Mode::Daemon): never `brew`, never a default or
/// a profile changed, never a question. `Err` is the exact fix.
pub fn install_toolchain_here(
    name: &str,
    want: &str,
    need: Option<&[String]>,
) -> Result<(), String> {
    let m = Machine::Local;
    let g = gather(m, Probe::Toolchain(want))?;
    for a in rustup_actions(want, need, &g.facts, name, false, Mode::Daemon) {
        match a {
            ToolchainAction::Run(argv) => {
                let words = action_words(&g, &argv)?;
                let words: Vec<&str> = words.iter().map(String::as_str).collect();
                m.capture(&words, &argv.join(" "))?;
                record_install(&m, &config::paths().dir, &argv, &g.facts);
            }
            ToolchainAction::Refuse(fix) => return Err(fix),
            ToolchainAction::None | ToolchainAction::Ask(..) => {}
        }
    }
    Ok(())
}

/// Add `target`'s std to rustup toolchain `want` on this machine (named `name` in the farm),
/// as a member asked: `rustup target add --toolchain <want> <target>` (rustup does nothing
/// when it is there). `Err` is the exact fix.
pub fn add_target_here(name: &str, want: &str, target: &str) -> Result<(), String> {
    let m = Machine::Local;
    let g = gather(m, Probe::Rustup)?;
    if g.facts.rustup.is_none() {
        return Err(format!(
            "{name} has no rustup: add the {target} std to rust {want} there"
        ));
    }
    let argv = argv(&["rustup", "target", "add", "--toolchain", want, target]);
    let words = action_words(&g, &argv)?;
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    m.capture(&words, &argv.join(" "))?;
    Ok(())
}

// ---- mmrc setup ----

/// How every machine matches the local toolchain.
#[derive(Clone, Debug)]
enum Plan {
    /// The rustup path, to this toolchain.
    Rustup(String),
    /// The Homebrew path, to this formula and version.
    Homebrew { formula: String, version: String },
    /// A toolchain setup can't match: the local sysroot.
    Other(PathBuf),
    /// No local rustc to match.
    Nothing,
}

/// One run of `mmrc setup`.
struct Setup {
    args: Args,
    paths: Paths,
    input: Box<dyn BufRead>,
    /// Something was refused, failed or is left to do: exit 1.
    failed: bool,
    summary: Vec<String>,
    /// The local daemon has a changed config, or a peer's changed toolchains, to reload.
    reload: bool,
}

/// Why setup and uninstall do nothing under `sudo`, `None` when they are not run so: as root
/// in the home dir of the user who ran sudo (macOS, and `sudo -E`), what they write there would
/// be root's, and that user's builds could not use it.
pub(crate) fn under_sudo() -> Option<String> {
    #[cfg(unix)]
    {
        use crate::sys::fs::MetadataExt;
        let home = crate::fsutil::home_dir();
        let owner = std::fs::metadata(&home).ok()?.uid();
        let by = std::env::var("SUDO_UID").ok();
        sudo_in_home_of(crate::sys::euid(), by.as_deref(), owner).then(|| {
            format!(
                "run it without sudo, as the user {} belongs to (it asks for sudo itself where \
                 that is needed): nothing changed",
                home.display()
            )
        })
    }
    #[cfg(not(unix))]
    None
}

/// Whether user `euid`, `sudo`'s when `by` (`SUDO_UID`) says who ran it, is root in the home
/// dir of that user (`owner`).
#[cfg(unix)]
fn sudo_in_home_of(euid: u32, by: Option<&str>, owner: u32) -> bool {
    euid == 0 && owner != 0 && by.and_then(|u| u.parse().ok()) == Some(owner)
}

/// `mmrc setup <args>`. Returns the process exit code: 0 when nothing was refused or left to
/// do, else 1.
pub fn main(args: &[String]) -> i32 {
    use clap::Parser;
    let mut args = match Args::try_parse_from(
        std::iter::once("mmrc setup".to_string()).chain(args.iter().cloned()),
    ) {
        Ok(a) => a,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() { 2 } else { 0 };
        }
    };
    if let Some(why) = under_sudo() {
        eprintln!("mmrc setup: {why}");
        return 1;
    }
    let mut input: Box<dyn BufRead> = Box::new(io::BufReader::new(io::stdin()));
    keep_login(true);
    // The default: plan quietly, show the plan, ask once, then apply it all.
    if !args.yes && !args.dry_run && !args.ask_each {
        let plan = Args {
            dry_run: true,
            ..args.clone()
        };
        println!("mmrc setup: checking this machine...");
        PLANNING.store(true, std::sync::atomic::Ordering::Relaxed);
        let summary = {
            let mut s = Setup::new(plan, Box::new(io::empty()));
            s.run_quiet();
            s.summary
        };
        PLANNING.store(false, std::sync::atomic::Ordering::Relaxed);
        let (changes, rest): (Vec<&String>, Vec<&String>) =
            summary.iter().partition(|l| l.contains(": would: "));
        if changes.is_empty() {
            // What is left by hand, if anything, is in the summary of the run below.
            println!("mmrc setup: nothing to change");
        } else {
            println!("mmrc setup will:");
            for l in changes {
                println!("  {}", l.replacen(": would: ", ": ", 1));
            }
            let by_hand = |l: &&&String| l.contains(": to do: ") || l.contains(": refused: ");
            let by_hand: Vec<_> = rest.iter().filter(by_hand).collect();
            if !by_hand.is_empty() {
                println!("It leaves to you:");
                for l in by_hand {
                    println!("  {l}");
                }
            }
            print!("Go ahead? [Y/n] ");
            let _ = io::stdout().flush();
            let mut line = String::new();
            let go = match input.read_line(&mut line) {
                Ok(0) | Err(_) => false,
                Ok(_) => matches!(line.trim().to_ascii_lowercase().as_str(), "" | "y" | "yes"),
            };
            if !go {
                println!("mmrc setup: nothing changed");
                return 1;
            }
            // The user may have changed a profile while the question stood.
            keep_login(true);
        }
        args.yes = true;
        args.agreed = true;
    }
    let mut s = Setup::new(args, input);
    s.run();
    if s.failed { 1 } else { 0 }
}

impl Setup {
    fn new(args: Args, input: Box<dyn BufRead>) -> Setup {
        let paths = config::paths();
        Setup {
            args,
            paths,
            input,
            failed: false,
            summary: Vec::new(),
            reload: false,
        }
    }

    /// [`Setup::run`] for the plan shown before the one question: its summary is kept, not
    /// printed.
    fn run_quiet(&mut self) {
        self.run_inner();
    }
}

impl Setup {
    fn run(&mut self) {
        self.run_inner();
        self.print_summary();
    }

    fn run_inner(&mut self) {
        if self.args.dry_run && !planning() {
            println!("mmrc setup --dry-run: planning only. Nothing is changed");
        }
        // Before the toolchain is changed: without the service none of this is of use.
        if let Some(why) = crate::service::no_user_services()
            && !crate::service::up_to_date()
        {
            return self.refuse(LOCAL, &why);
        }
        step(LOCAL, "checking the toolchain");
        let (plan, tc) = self.local();
        // The firewall rules are in place before the daemon first listens.
        if !matches!(
            crate::firewall::rule(),
            Ok(crate::firewall::Rule::NotNeeded)
        ) {
            step(LOCAL, "firewall");
            self.firewall();
        }
        step(LOCAL, "the service");
        if !self.local_service() {
            // The daemon is never a wrapper's child; without the service nothing else
            // here is worth doing, and cargo must not be pointed at the wrapper.
            return;
        }
        self.lingering();
        step(LOCAL, "storage");
        self.local_storage();
        step(LOCAL, "cargo config");
        self.cargo_config();
        self.incremental_note();
        step(LOCAL, "development builds");
        self.dev_mode();
        step(LOCAL, "build dir");
        self.local_build_dir();
        step(LOCAL, "plain cargo");
        self.cargo_shim();
        if cfg!(target_os = "macos") {
            step(LOCAL, "kernel limits");
            self.kernel_limits();
            step(LOCAL, "first runs");
            self.first_runs();
        }
        if crate::service::has_desktop() {
            step(LOCAL, "menu bar");
            self.menubar();
        }
        step(LOCAL, "the janitor");
        self.local_janitor();
        step(LOCAL, "tools");
        self.extras();
        step(LOCAL, "encryption");
        self.local_encryption();
        step(LOCAL, "the farm");
        self.farm();
        step(LOCAL, "other members' targets");
        self.member_targets(&plan, tc.as_ref());
        step(LOCAL, "agent instructions");
        self.agent_pointer();
        if self.reload {
            self.reload_local();
        }
        if !self.args.dry_run {
            step(LOCAL, "mmrc doctor");
            self.doctor(Machine::Local);
        }
    }

    fn print_summary(&self) {
        println!("\nmmrc setup summary:");
        for l in &self.summary {
            println!("  {l}");
        }
        if !self.args.dry_run
            && let Err(e) = self.log_summary()
        {
            eprintln!("mmrc setup: logging the summary: {e}");
        }
    }

    /// The summary appended to `<state dir>/logs/setup.log` (what setup changed is printed
    /// and logged), under a line with the date and this build.
    fn log_summary(&self) -> io::Result<()> {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let mut text = format!(
            "mmrc setup, {} (unix {secs}), build {}:\n",
            crate::wrapper::events::day(secs),
            crate::build()
        );
        for l in &self.summary {
            text.push_str(&format!("  {l}\n"));
        }
        config::create_state_dir(&self.paths.dir)?;
        let logs = self.paths.dir.join("logs");
        std::fs::create_dir_all(&logs)?;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(logs.join(SETUP_LOG))?
            .write_all(text.as_bytes())
    }

    /// The config file, parsed (read only: nothing is written, not even the last-good copy).
    fn config(&self) -> Result<Config, String> {
        let file = &self.paths.config_file;
        let text = match std::fs::read_to_string(file) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(format!("reading {}: {e}", file.display())),
        };
        toml::from_str(&text).map_err(|e| format!("fix the config first: {}: {e}", file.display()))
    }

    /// The janitor: unless the config says `janitor`, asked once and recorded as
    /// `janitor = true|false` at the top of the config file (the daemon's default is on).
    fn local_janitor(&mut self) {
        let file = self.paths.config_file.clone();
        let text = match std::fs::read_to_string(&file) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return self.refuse(LOCAL, &format!("reading {}: {e}", file.display())),
        };
        let c = match toml::from_str::<Config>(&text) {
            Ok(c) if c.janitor.is_some() => {
                let on = if c.janitor() { "on" } else { "off" };
                return self.line(LOCAL, &format!("janitor: {on}"));
            }
            Ok(c) => c,
            Err(e) => {
                return self.todo(
                    LOCAL,
                    &format!("janitor: fix {} first: {e}", file.display()),
                );
            }
        };
        let q = janitor_question(&c);
        if self.args.dry_run {
            let _ = self.go(LOCAL, &q);
            return;
        }
        // No answer (no input, not --yes): not recorded, so the default applies and the next
        // setup asks again.
        let Some(on) = self.answer(&q) else {
            return self.line(LOCAL, "janitor: on (the default, no answer given)");
        };
        // At the top: a key after a `[[table]]` header would belong to the table. Written behind
        // a symlink (a dotfiles checkout), keeping the file's mode.
        let res = crate::cargo_config::replace(&file, &with_top_key("janitor", on, &text));
        match res {
            Ok(()) => {
                let on = if on { "on" } else { "off" };
                self.line(
                    LOCAL,
                    &format!("janitor: {on} (recorded in {})", file.display()),
                );
                self.reload = true;
            }
            Err(e) => self.refuse(LOCAL, &format!("writing {}: {e}", file.display())),
        }
    }

    /// Encryption at rest: unless the config says `encrypt_cache`, asked (default no) and
    /// recorded as `encrypt_cache = true|false` at the top of the config file. `--yes` never
    /// turns it on, and neither it nor no answer records anything (the next setup asks again).
    fn local_encryption(&mut self) {
        let file = self.paths.config_file.clone();
        let text = match std::fs::read_to_string(&file) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return self.refuse(LOCAL, &format!("reading {}: {e}", file.display())),
        };
        match toml::from_str::<Config>(&text) {
            Ok(c) if c.encrypt_cache.is_some() => {
                let on = if c.encrypt_cache() { "on" } else { "off" };
                return self.line(LOCAL, &format!("encryption: {on}"));
            }
            Ok(_) => {}
            Err(e) => {
                return self.todo(
                    LOCAL,
                    &format!("encryption: fix {} first: {e}", file.display()),
                );
            }
        }
        // Asked about only by `--ask-each`: not a change of the plan.
        if self.args.dry_run {
            return self.line(
                LOCAL,
                "encryption: off (the default). `encrypt_cache = true` in the config turns it on",
            );
        }
        if self.args.yes {
            return self.line(
                LOCAL,
                "encryption: off (the default). --yes does not turn it on",
            );
        }
        let Some(on) = self.answer(ENCRYPT_QUESTION) else {
            return self.line(LOCAL, "encryption: off (the default, no answer given)");
        };
        let res = crate::cargo_config::replace(&file, &with_top_key("encrypt_cache", on, &text));
        match res {
            Ok(()) => {
                let on = if on { "on" } else { "off" };
                self.line(
                    LOCAL,
                    &format!("encryption: {on} (recorded in {})", file.display()),
                );
                self.reload = true;
            }
            Err(e) => self.refuse(LOCAL, &format!("writing {}: {e}", file.display())),
        }
    }

    /// The tools mmrc works better with that are missing: `auto_install` turned on, so the daemon
    /// installs them and later ones a command needs; what needs root, here.
    fn extras(&mut self) {
        if self.args.no_tools {
            return self.line(LOCAL, "tools: left as they are (--no-tools)");
        }
        let file = self.paths.config_file.clone();
        let text = match std::fs::read_to_string(&file) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return self.refuse(LOCAL, &format!("reading {}: {e}", file.display())),
        };
        let Ok(cfg) = toml::from_str::<Config>(&text) else {
            return self.todo(LOCAL, &format!("tools: fix {} first", file.display()));
        };
        let missing = crate::extras::wanted(&cfg);
        let (own, rest): (Vec<_>, Vec<_>) = missing.iter().partition(|e| e.by_itself());
        if cfg.auto_install.is_none() {
            let now = match own.as_slice() {
                [] => String::new(),
                v => {
                    let names: Vec<&str> = v.iter().map(|e| e.name).collect();
                    format!(", now {} (in the background)", names.join(", "))
                }
            };
            let q = format!(
                "install by itself the tools builds need that are missing{now} \
                 (`auto_install`; never one that needs sudo)?"
            );
            match self.go(LOCAL, &q) {
                Go::Planned => {}
                Go::Declined => {
                    self.line(
                        LOCAL,
                        "tools: not installed (`mmrc install` does it any time)",
                    );
                }
                Go::Run => {
                    let new = with_top_key("auto_install", true, &text);
                    match crate::cargo_config::replace(&file, &new) {
                        Ok(()) => {
                            self.reload = true;
                            self.line(LOCAL, "tools: missing ones are installed as needed");
                        }
                        Err(e) => {
                            self.refuse(LOCAL, &format!("writing {}: {e}", file.display()));
                        }
                    }
                }
            }
        }
        if cfg.auto_install == Some(false) {
            return self.line(
                LOCAL,
                "tools: auto_install is off (`mmrc install` lists them)",
            );
        }
        for e in rest {
            let steps: Vec<String> = e.steps.iter().map(crate::extras::Step::text).collect();
            let q = format!("run `{}`, which {}?", steps.join("` and `"), e.what);
            match self.go(LOCAL, &q) {
                Go::Planned => {}
                Go::Declined => self.line(LOCAL, &format!("{}: not installed", e.name)),
                Go::Run => match crate::extras::install(e, true, &|s| println!("  {s}")) {
                    Ok(()) => self.line(LOCAL, &format!("{}: installed", e.name)),
                    // Setup is done without it.
                    Err(why) => self.line(
                        LOCAL,
                        &format!("{}: {why} (`mmrc install` tries again)", e.name),
                    ),
                },
            }
        }
    }

    /// Offer (asked) to add [`AGENT_POINTER`] to each of [`AGENT_INSTRUCTIONS`] that exists
    /// and lacks it; with none of them there, print the lines to add by hand. Never a failure:
    /// the pointer is optional.
    fn agent_pointer(&mut self) {
        let home = home();
        let lines: String = AGENT_POINTER
            .lines()
            .map(|l| format!("    {l}\n"))
            .collect();
        let mut found = false;
        for md in agent_instruction_files(&home) {
            match std::fs::read_to_string(&md) {
                Ok(text) => {
                    found = true;
                    self.agent_pointer_in(&md, &text, &lines);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    found = true;
                    agent_lines_by_hand(&format!("cannot read {}: {e}", md.display()), &lines);
                    self.line(LOCAL, "agent instructions: lines printed, to add by hand");
                }
            }
        }
        if !found {
            let names: Vec<String> = AGENT_INSTRUCTIONS
                .iter()
                .map(|n| format!("~/{n}"))
                .collect();
            agent_lines_by_hand(
                &format!("no agent instructions file ({})", names.join(", ")),
                &lines,
            );
            self.line(LOCAL, "agent instructions: lines printed, to add by hand");
        }
    }

    /// [`Setup::agent_pointer`] for the instructions file `md`, which holds `text`; `lines`
    /// is the pointer as printed.
    fn agent_pointer_in(&mut self, md: &Path, text: &str, lines: &str) {
        if let Some((updated, old)) = with_pointer_updated(text) {
            // Only `--ask-each` shows the two texts: a yes to the whole plan is not one to losing
            // lines the user wrote.
            if !self.args.ask_each && !earlier_pointer(&old) {
                return self.line(
                    LOCAL,
                    &format!(
                        "agent instructions: the mmrc lines in {} are in your own words: left \
                         (mmrc setup --ask-each offers the current ones)",
                        md.display()
                    ),
                );
            }
            return self.agent_pointer_update(md, text, &updated, &old, lines);
        }
        if text.contains(AGENT_POINTER_MARK) {
            let done = format!("agent instructions: up to date ({})", md.display());
            return self.line(LOCAL, &done);
        }
        let q = format!("add these lines to {}?\n{}", md.display(), lines.trim_end());
        if self.args.dry_run {
            let _ = self.go(LOCAL, &q);
            return;
        }
        if self.answer(&q) != Some(true) {
            let kept = format!("agent instructions: not changed ({})", md.display());
            return self.line(LOCAL, &kept);
        }
        // Appended in place: the file may be a symlink into the user's dotfiles.
        let joined = agent_pointer_joint(text);
        let res = std::fs::OpenOptions::new()
            .append(true)
            .open(md)
            .and_then(|mut f| f.write_all(format!("{joined}{AGENT_POINTER}").as_bytes()));
        match res {
            Ok(()) => {
                changes::Changes::note(|c| c.file_was(md, Some(text), joined));
                self.line(
                    LOCAL,
                    &format!("agent instructions: pointer added to {}", md.display()),
                )
            }
            Err(e) => {
                agent_lines_by_hand(&format!("writing {}: {e}", md.display()), lines);
                self.line(LOCAL, "agent instructions: lines printed, to add by hand");
            }
        }
    }

    /// Replace (asked) an earlier pointer of setup's, `old`, in `md` with the current lines:
    /// `text` is the file now and `updated` its new text. The question shows both; the file is
    /// backed up, then replaced whole (behind a symlink, if it is one).
    fn agent_pointer_update(
        &mut self,
        md: &Path,
        text: &str,
        updated: &str,
        old: &str,
        lines: &str,
    ) {
        let old: String = old.lines().map(|l| format!("    {l}\n")).collect();
        let q = format!(
            "replace these mmrc lines in {}:\n{}with these?\n{}",
            md.display(),
            old,
            lines.trim_end()
        );
        if self.args.dry_run {
            let _ = self.go(LOCAL, &q);
            return;
        }
        if self.answer(&q) != Some(true) {
            let kept = format!("agent instructions: not changed ({})", md.display());
            return self.line(LOCAL, &kept);
        }
        let written = crate::cargo_config::backup(md, text)
            .and_then(|b| crate::cargo_config::replace(md, updated).map(|()| b));
        match written {
            Ok(b) => self.line(
                LOCAL,
                &format!(
                    "agent instructions: pointer updated in {} (backup {})",
                    md.display(),
                    b.display()
                ),
            ),
            Err(e) => {
                agent_lines_by_hand(&format!("writing {}: {e}", md.display()), lines);
                self.line(LOCAL, "agent instructions: lines printed, to add by hand");
            }
        }
    }

    /// This machine's service: installed (asked first) whenever it is missing or not up to
    /// date. False, refused, if it is not in place: declined,
    /// or its install failed.
    fn local_service(&mut self) -> bool {
        if crate::service::up_to_date() {
            self.line(LOCAL, "service: up to date");
            return true;
        }
        let q = if cfg!(windows) {
            "install the mmrc service on this machine (a Task Scheduler task of this user, \
             started at logon)?"
        } else {
            "install the mmrc service on this machine (socket-activated, started at login)?"
        };
        match self.go(LOCAL, q) {
            Go::Run => match crate::service::install_for_setup() {
                Ok(()) => {
                    self.line(LOCAL, "service: installed");
                    true
                }
                // The reason goes into the summary, and so into `setup.log`.
                Err(e) => {
                    self.refuse(
                        LOCAL,
                        &format!(
                            "mmrc service install failed: {}. Fix it and rerun mmrc setup",
                            format!("{e:#}").trim_end()
                        ),
                    );
                    false
                }
            },
            Go::Declined => {
                self.refuse(LOCAL, "mmrc needs its service. Rerun mmrc setup");
                false
            }
            Go::Planned => true,
        }
    }

    /// Lingering on a Linux machine nobody logs in at (a build server reached over ssh), so the
    /// daemon runs from boot on and past a logout ([`crate::service::stops_at_logout`]).
    fn lingering(&mut self) {
        if !crate::service::stops_at_logout() {
            return;
        }
        let q = "keep the daemon running while you are logged out (loginctl enable-linger)?";
        match self.go(LOCAL, q) {
            Go::Run => match crate::service::set_linger(true) {
                Ok(()) => {
                    changes::Changes::note(|c| c.linger = true);
                    self.line(
                        LOCAL,
                        "service: runs while you are logged out (lingering on)",
                    );
                }
                Err(e) => self.todo(
                    LOCAL,
                    &format!(
                        "service: it stops when you log out. Run `sudo loginctl enable-linger \
                         $USER` ({e:#})"
                    ),
                ),
            },
            Go::Declined => self.line(LOCAL, "service: stops when you log out"),
            Go::Planned => {}
        }
    }

    /// The menu bar item (macOS) or tray icon started at login, on unless it was turned off
    /// (`mmrc menubar --login off`, or its menu): its login entry written (the launchd plist,
    /// the XDG autostart entry, the Run value) and the item started now where a desktop
    /// session runs.
    fn menubar(&mut self) {
        use crate::service;
        if service::menubar_up_to_date() {
            self.line(LOCAL, "menu bar: starts at login");
            return;
        }
        if service::menubar_login_off(&self.paths) {
            self.line(
                LOCAL,
                "menu bar: not started at login (turned off). To start it: mmrc menubar --login on",
            );
            return;
        }
        let what = if cfg!(target_os = "macos") {
            "menu bar item"
        } else {
            "tray icon"
        };
        let q = format!(
            "start the mmrc {what} at login ({})?",
            service::menubar_file().display()
        );
        match self.go(LOCAL, &q) {
            Go::Run => match service::set_menubar_login(true, true) {
                Ok(()) => self.line(LOCAL, "menu bar: starts at login"),
                Err(e) => self.fail_line(LOCAL, &format!("menu bar: {e:#}")),
            },
            Go::Declined => self.line(LOCAL, "menu bar: not started at login"),
            Go::Planned => {}
        }
    }

    /// The inbound firewall rules for the farm port and the daemon's program (Windows,
    /// [`crate::firewall`]): asked once; adding them takes one administrator prompt.
    fn firewall(&mut self) {
        use crate::firewall::{self as fw, Rule};
        let port = self.config().unwrap_or_default().farm_port();
        let program = crate::service::windows::daemon_program(&self.paths);
        let manual = fw::manual(port, &program);
        let rules = match fw::rules() {
            Ok(r) => r,
            Err(e) => {
                return self.todo(
                    LOCAL,
                    &format!(
                        "firewall: its rules cannot be read ({e}). As an administrator, use {manual}"
                    ),
                );
            }
        };
        let names = format!("rules {} and {}", fw::RULE_NAME, fw::DAEMON_RULE_NAME);
        let done = format!("firewall: members can connect to port {port} ({names})");
        if rules.cover(port, &program) {
            return self.line(LOCAL, &done);
        }
        let now = match rules.farm {
            _ if rules.farm.lets_in(port) => {
                format!("rule {} does not let the daemon in", fw::DAEMON_RULE_NAME)
            }
            Rule::Off => format!("rule {} is off or blocks", fw::RULE_NAME),
            Rule::Allows(_) => format!("rule {} allows another port", fw::RULE_NAME),
            _ => "no rule lets members in".to_string(),
        };
        let q = format!(
            "let farm members connect to port {port} through Windows Defender Firewall ({names}; \
             Windows asks for an administrator once)?"
        );
        match self.go(LOCAL, &q) {
            Go::Run => match fw::allow(port, &program) {
                Ok(()) if fw::rules().is_ok_and(|r| r.cover(port, &program)) => {
                    self.line(LOCAL, &done)
                }
                Ok(()) => self.todo(
                    LOCAL,
                    &format!(
                        "firewall: the rules are still not in place. As an administrator, run {}",
                        manual
                    ),
                ),
                Err(e) => self.todo(
                    LOCAL,
                    &format!(
                        "firewall: adding the rules failed: {e}. As an administrator, run {}",
                        manual
                    ),
                ),
            },
            Go::Declined => self.todo(
                LOCAL,
                &format!(
                    "firewall: {now}: this machine sends its compiles to members, but they cannot \
                     send it theirs. As an administrator: {}",
                    manual
                ),
            ),
            Go::Planned => {}
        }
    }

    /// Whether macOS checks each new program on its first run here
    /// ([`crate::sys::firstrun::probe`]): when it does, the summary says how to switch on the
    /// Developer Tools permission. Read-only; a plan measures nothing.
    fn first_runs(&mut self) {
        if self.args.dry_run {
            return;
        }
        let _ = config::create_state_dir(&self.paths.dir);
        match crate::sys::firstrun::probe(&self.paths.dir, 2) {
            Ok(Some(fr)) => {
                if let Some(a) = fr.advice() {
                    println!("  [{LOCAL}] {a}");
                    self.line(LOCAL, &format!("first runs: {a}"));
                }
            }
            Ok(None) => {}
            Err(e) => self.line(LOCAL, &format!("first runs: not measured: {e}")),
        }
    }

    /// This machine's mode for workspace crates ([`crate::incremental`]), said in the summary
    /// with how to change it; nothing is changed.
    fn incremental_note(&mut self) {
        use crate::choices::Choice;
        use crate::incremental::{Book, Mode};
        let cfg = config::Config::load_or_last_good(&self.paths).0.incremental;
        let book = Book::load(&self.paths.dir.join(Mode::FILE)).unwrap_or_default();
        let (mode, source) = book.resolve(None, &[], cfg);
        let dirs = match book.dirs.len() {
            0 => String::new(),
            n => format!(" ({n} directories chose their own: mmrc incremental)"),
        };
        self.line(
            LOCAL,
            &format!(
                "incremental: {mode} ({}){dirs}: {}; `mmrc incremental cache-first|off [--dir \
                 <path>]` changes it",
                source.describe::<Mode>(),
                mode.explain()
            ),
        );
    }

    /// The fast mode of this machine's development builds ([`crate::dev`]), turned on unless a
    /// choice was made already: a later setup leaves that alone.
    fn dev_mode(&mut self) {
        use crate::choices::Choice;
        use crate::dev::{Book, Mode};
        let file = self.paths.dir.join(Mode::FILE);
        let mut book = match Book::load(&file) {
            Ok(b) => b,
            Err(e) => return self.todo(LOCAL, &format!("dev: fix or remove that file: {e}")),
        };
        if let Some(mode) = &book.machine {
            let line = format!("dev: {mode}: {} (mmrc dev changes it)", mode.explain());
            return self.line(LOCAL, &line);
        }
        let mode = book.fast();
        let q = format!(
            "compile development builds in the fast mode (mmrc dev fast): {}?",
            mode.explain()
        );
        let mode = match self.go(LOCAL, &q) {
            Go::Run => mode,
            // Kept, so that it is not asked again.
            Go::Declined => Mode::Off,
            Go::Planned => return,
        };
        let said = format!("dev: {mode}: {} (mmrc dev changes it)", mode.explain());
        book.set(None, mode);
        let saved = config::create_state_dir(&self.paths.dir).and_then(|_| book.save(&file));
        match saved {
            Ok(()) => self.line(LOCAL, &said),
            Err(e) => self.todo(LOCAL, &format!("dev: not saved ({e}): run mmrc dev fast")),
        }
    }

    /// `$CARGO_HOME/config.toml`: the absolute path of the binary the
    /// service runs as `build.rustc-wrapper`, no incremental in the dev profile, and
    /// `build.jobs` from the daemon's [`cc::JOBS_FILE`]. The `Set`s, `Include` and `Remove`s are one
    /// question; each `Conflict` (another wrapper) its own, left alone unless the user agrees.
    /// One write, with a backup.
    fn cargo_config(&mut self) {
        use crate::cargo_config::{self as cc, Edit};
        // What the service runs (ProgramArguments[0]): this binary, which the service step
        // just installed or found up to date.
        let wrapper = match crate::service::program() {
            Ok(p) => p,
            Err(e) => return self.refuse(LOCAL, &format!("cannot locate this mmrc: {e}")),
        };
        let path = cc::config_path(&cc::cargo_home(&|k| std::env::var_os(k)));
        let shown = path.display().to_string();
        let jobs_file = self.paths.dir.join(cc::JOBS_FILE);
        let record = record_file(cc::RECORD_FILE);
        let plan = match cc::plan(&path, &wrapper, &record, &jobs_file) {
            Ok(p) => p,
            Err(e) => return self.refuse(LOCAL, &format!("fix {shown} first: {e}")),
        };
        // `build.rustc`: the link to this binary, so an empty `RUSTC_WRAPPER` still compiles
        // through mmrc. The link is made before the config names it. Only where the login shell
        // runs rustup's rustc, asked again after the steps before this one.
        let rustc_link = crate::rustc_entry::link_path();
        let rustup = login_rustc().is_none_or(|(rustc, proxied)| {
            // A dry run did not leave Homebrew's rust for rustup's.
            let leaving = self.args.dry_run && !self.args.keep_homebrew;
            proxied || (leaving && brew_prefixes().iter().any(|p| rustc.starts_with(p)))
        });
        let rustc = match cc::rustc_plan(&path, &rustc_link, Some(rustup)) {
            Ok(e) => e,
            Err(e) => return self.refuse(LOCAL, &format!("fix {shown} first: {e}")),
        };
        if let Some(v) = cc::foreign_rustc(&path) {
            self.todo(
                LOCAL,
                &format!(
                    "cargo config: build.rustc is {v} (not mmrc's): a cargo run with an empty \
                     RUSTC_WRAPPER compiles outside mmrc. Remove it from {shown} and rerun \
                     mmrc setup to close that"
                ),
            );
        }
        let edits = plan.edits().into_iter().chain([&rustc]);
        let sets: Vec<&Edit> = edits
            .clone()
            .filter(|e| {
                matches!(
                    e,
                    Edit::Set { .. } | Edit::Include { .. } | Edit::Remove { .. }
                )
            })
            .collect();
        let conflicts: Vec<&Edit> = edits
            .filter(|e| matches!(e, Edit::Conflict { .. }))
            .collect();
        let link_ok = crate::activation::link_is(&rustc_link, &wrapper);
        // Named already but not (or no longer) to this binary: the link alone is put right.
        if matches!(rustc, Edit::Present)
            && rustup
            && cc::foreign_rustc(&path).is_none()
            && !link_ok
        {
            self.tool_link(
                &rustc_link,
                &wrapper,
                "cargo's build.rustc names a link that does not run this mmrc",
            );
        }
        if sets.is_empty() && conflicts.is_empty() {
            self.line(LOCAL, "cargo config: up to date");
            return;
        }
        if self.args.dry_run && matches!(rustc, Edit::Set { .. }) && !link_ok {
            self.tool_link(&rustc_link, &wrapper, "");
        }
        // Every cargo on the machine would run a binary a `cargo clean` deletes.
        if !matches!(plan.wrapper, Edit::Present)
            && let Some(dir) = build_output_dir(&wrapper)
        {
            let w = format!(
                "cargo config: warning: {} is a build output (in {}): a `cargo clean` there \
                 breaks every plain cargo build. Install mmrc (cargo install) and rerun \
                 mmrc setup",
                wrapper.display(),
                dir.display()
            );
            if !planning() {
                println!("  [{LOCAL}] {w}");
            }
            self.line(LOCAL, &w);
        }
        let mut chosen: Vec<&Edit> = Vec::new();
        if !sets.is_empty() {
            let lines: Vec<String> = sets.iter().map(|e| edit_line(e)).collect();
            let q = format!("write these settings to {shown}?\n  {}", lines.join("\n  "));
            match self.go(LOCAL, &q) {
                Go::Run => chosen.extend(&sets),
                Go::Declined => {
                    // Never the include by hand: cargo fails while the file it names is missing.
                    let include = sets.iter().position(|e| matches!(e, Edit::Include { .. }));
                    let mut lines = lines;
                    if let Some(i) = include {
                        lines.remove(i);
                        self.todo(
                            LOCAL,
                            &format!(
                                "cargo config: rerun mmrc setup to have {shown} include {}",
                                cc::include_file(&path).display()
                            ),
                        );
                    }
                    if !lines.is_empty() {
                        self.todo(
                            LOCAL,
                            &format!("cargo config: add to {shown}: {}", lines.join(", ")),
                        );
                    }
                }
                Go::Planned => {}
            }
        }
        for c in conflicts {
            let Edit::Conflict { key, current, .. } = c else {
                continue;
            };
            let q = format!(
                "replace {} in {shown} with {}?",
                toml_line(key, current),
                edit_line(c)
            );
            match self.go(LOCAL, &q) {
                Go::Run => chosen.push(c),
                Go::Declined => self.todo(
                    LOCAL,
                    &format!(
                        "cargo config: kept {}. To use mmrc, set {} in {shown}",
                        toml_line(key, current),
                        edit_line(c)
                    ),
                ),
                Go::Planned => {}
            }
        }
        // The link first: a config naming a link that is not there breaks every cargo.
        if chosen.iter().any(|e| std::ptr::eq(*e, &rustc))
            && !link_ok
            && !self.tool_link(
                &rustc_link,
                &wrapper,
                "build.rustc is not written: an empty RUSTC_WRAPPER compiles outside mmrc",
            )
        {
            chosen.retain(|e| !std::ptr::eq(*e, &rustc));
        }
        if chosen.is_empty() {
            return;
        }
        if let Err(e) = config::create_state_dir(&self.paths.dir) {
            return self.refuse(LOCAL, &format!("{}: {e}", self.paths.dir.display()));
        }
        match cc::apply_recorded(&path, &chosen, &record) {
            Ok((backup, recorded)) => {
                let b = backup.map_or(String::new(), |b| format!(" (backup {})", b.display()));
                println!("  [{LOCAL}] wrote {shown}{b}");
                self.line(LOCAL, &format!("cargo config: written{b}"));
                if let Err(e) = recorded {
                    self.todo(
                        LOCAL,
                        &format!(
                            "recording what was written in {}: {e} (mmrc uninstall can then \
                             only remove build.rustc-wrapper and build.rustc)",
                            record.display()
                        ),
                    );
                }
            }
            Err(e) => self.refuse(LOCAL, &format!("writing {shown}: {e}")),
        }
    }

    /// `link` (`~/.mmrc/bin/mmrc-rustdoc`, `~/.mmrc/bin/mmrc`, `~/.mmrc/libexec/rustc`) made a
    /// symlink to `mmrc`:
    /// whether it is (a dry run plans it). `without` is what is lost if it is not.
    fn tool_link(&mut self, link: &Path, mmrc: &Path, without: &str) -> bool {
        if self.args.dry_run {
            let what = format!("link {} -> {}", link.display(), mmrc.display());
            if !planning() {
                println!("  [{LOCAL}] would {what}");
            }
            self.line(LOCAL, &format!("would: {what}"));
            return true;
        }
        match crate::activation::ensure_link(link, mmrc) {
            Ok(()) => {
                println!(
                    "  [{LOCAL}] linked {} -> {}",
                    link.display(),
                    mmrc.display()
                );
                true
            }
            Err(e) => {
                self.todo(
                    LOCAL,
                    &format!("linking {}: {e} ({without})", link.display()),
                );
                false
            }
        }
    }

    /// The links beside the cargo shim that are not there yet: `mmrc-rustdoc` and `mmrc`.
    fn tool_links(
        &mut self,
        rustdoc: &Path,
        rustdoc_ok: bool,
        command: &Path,
        command_ok: bool,
        mmrc: &Path,
    ) {
        if !rustdoc_ok {
            self.tool_link(rustdoc, mmrc, "cargo doc and doctests are not admitted");
        }
        if !command_ok {
            self.tool_link(
                command,
                mmrc,
                "a new shell finds `mmrc` only if its install dir is on PATH",
            );
        }
    }

    /// The first cargo a new login shell finds, and whether it is the shim in `bin`; `None`
    /// if the login shell could not be asked or found no cargo.
    fn login_cargo(&self, bin: &Path) -> Option<(PathBuf, bool)> {
        let g = gather(Machine::Local, Probe::Paths).ok()?;
        let cargo = PathBuf::from(g.cargo?);
        let shim = cargo
            .parent()
            .is_some_and(|d| crate::activation::is_bin_dir(d, bin));
        Some((cargo, shim))
    }

    /// Plain cargo through mmrc: `~/.mmrc/bin/cargo` → the
    /// binary the service runs, and a marked block in `$SHELL`'s login profile that puts
    /// `~/.mmrc/bin` first on `PATH` (Windows: [`Setup::cargo_shim_windows`]). Asked once; the
    /// block is written only if absent, after a backup of the profile.
    fn cargo_shim(&mut self) {
        use crate::activation as act;
        if cfg!(windows) {
            return self.cargo_shim_windows();
        }
        let mmrc = match crate::service::program() {
            Ok(p) => p,
            Err(e) => return self.refuse(LOCAL, &format!("cannot locate this mmrc: {e}")),
        };
        let bin = act::bin_dir();
        let link = act::link_in(&bin, act::CARGO_LINK);
        let home = bin
            .parent()
            .and_then(Path::parent)
            .unwrap_or(Path::new("/"))
            .to_path_buf();
        let shell = act::login_shell();
        let profile = act::profile_for(&shell, &home);
        let env_files = act::env_files_for(&shell, &home);
        let link_ok = act::link_is(&link, &mmrc);
        let block_ok = act::blocks_in_place(&shell, &home);
        // The rustdoc the shim names per invocation: no cargo config.
        let rustdoc = act::link_in(&bin, crate::cli::rustdoc::RUSTDOC_LINK);
        let rustdoc_ok = act::link_is(&rustdoc, &mmrc);
        // `mmrc` itself on the PATH the block sets up, so `mmrc top` and `mmrc status` are
        // found in a new shell however mmrc was installed (cargo's bin dir need not be on PATH).
        let command = act::link_in(&bin, act::MMRC_LINK);
        let command_ok = act::command_is(&command, &mmrc);
        let manual = format!(
            "put {} first on PATH in your login shell's profile: {}",
            bin.display(),
            act::line_for(&shell)
        );
        let lacks = |p: &&PathBuf| !std::fs::read_to_string(p).is_ok_and(|t| act::has_block(&t));
        let blocks: Vec<&PathBuf> = profile.iter().chain(&env_files).filter(lacks).collect();
        // No login profile setup can edit (tcsh and other shells): the link and the other
        // shells' files are all setup can do, and once they are there nothing is asked again.
        // The PATH step is the user's: done when the shim is the first cargo on our PATH.
        if link_ok && blocks.is_empty() {
            self.tool_links(&rustdoc, rustdoc_ok, &command, command_ok, &mmrc);
            // What a new login shell runs, not whether the block is written (a profile read
            // after it, as rustup's fish snippet was, can put another cargo first); this
            // process's PATH when no login shell could be asked.
            let found = self.login_cargo(&bin).or_else(|| {
                let path = std::env::var_os("PATH").unwrap_or_default();
                act::cargo_on_path(&path, &bin)
            });
            match found {
                Some((_, true)) => {
                    self.line(LOCAL, "plain cargo: through mmrc (~/.mmrc/bin/cargo)")
                }
                Some((other, false)) if block_ok => self.todo(
                    LOCAL,
                    &format!(
                        "plain cargo: a new login shell runs {} first, though {} puts {} \
                         first on PATH: something read after the block puts it back. Move the \
                         block to the end",
                        other.display(),
                        profile.as_deref().unwrap_or(Path::new("?")).display(),
                        bin.display()
                    ),
                ),
                _ => self.todo(LOCAL, &format!("plain cargo: {manual}")),
            }
            return;
        }
        let where_ = if blocks.is_empty() {
            String::new()
        } else {
            let files: Vec<String> = blocks.iter().map(|p| p.display().to_string()).collect();
            format!(" and put it first on PATH in {}", files.join(", "))
        };
        let q = format!(
            "let plain cargo admit test binaries and rustdoc through mmrc: link {} to \
             mmrc{where_}?",
            link.display()
        );
        match self.go(LOCAL, &q) {
            Go::Run => {}
            Go::Declined => {
                return self.todo(
                    LOCAL,
                    &format!("plain cargo: link {} to mmrc and {manual}", link.display()),
                );
            }
            Go::Planned => return,
        }
        if !link_ok && let Err(e) = act::ensure_link(&link, &mmrc) {
            return self.todo(
                LOCAL,
                &format!("plain cargo: linking {}: {e}", link.display()),
            );
        }
        self.tool_links(&rustdoc, rustdoc_ok, &command, command_ok, &mmrc);
        for e in &env_files {
            if let Err(err) = add_block(e) {
                self.todo(
                    LOCAL,
                    &format!(
                        "plain cargo: adding the block to {} (read by shells that are not \
                         login shells, as agents run commands): {err}",
                        e.display()
                    ),
                );
            }
        }
        let Some(profile) = profile else {
            return self.todo(LOCAL, &format!("plain cargo: {manual}"));
        };
        match add_block(&profile) {
            Ok(added) => {
                let b = added
                    .flatten()
                    .map_or(String::new(), |b| format!(" (backup {})", b.display()));
                if let Some((other, false)) = self.login_cargo(&bin) {
                    return self.todo(
                        LOCAL,
                        &format!(
                            "plain cargo: added the block to {}{b}, but a new login shell \
                             still runs {} first: something read after the block puts it \
                             back. Move the block to the end",
                            profile.display(),
                            other.display()
                        ),
                    );
                }
                self.line(
                    LOCAL,
                    &format!(
                        "plain cargo: through mmrc in new login shells ({}{b}). Apps \
                         started from the GUI do not read it",
                        profile.display()
                    ),
                );
            }
            Err(e) => self.todo(
                LOCAL,
                &format!(
                    "plain cargo: writing {} failed: {e}. {manual}",
                    profile.display()
                ),
            ),
        }
    }

    /// [`Setup::cargo_shim`] on Windows: `cargo.exe`, `mmrc-rustdoc.exe` and `mmrc.exe` in
    /// `~\.mmrc\bin` linked to the binary the service runs, and that dir first on the user's
    /// `PATH`, which new terminals (cmd, PowerShell, ssh) and apps read. Asked once.
    fn cargo_shim_windows(&mut self) {
        use crate::activation as act;
        let mmrc = match crate::service::program() {
            Ok(p) => p,
            Err(e) => return self.refuse(LOCAL, &format!("cannot locate this mmrc: {e}")),
        };
        let bin = act::bin_dir();
        let link = act::link_in(&bin, act::CARGO_LINK);
        let rustdoc = act::link_in(&bin, crate::cli::rustdoc::RUSTDOC_LINK);
        let rustdoc_ok = act::link_is(&rustdoc, &mmrc);
        let command = act::link_in(&bin, act::MMRC_LINK);
        let command_ok = act::command_is(&command, &mmrc);
        let link_ok = act::link_is(&link, &mmrc);
        let path_ok = act::user_path_first(&bin);
        if !(link_ok && path_ok) {
            let mut what = Vec::new();
            if !link_ok {
                what.push(format!("link {} to mmrc", link.display()));
            }
            if !path_ok {
                what.push(format!("put {} first on your user PATH", bin.display()));
            }
            let q = format!(
                "let plain cargo admit test binaries and rustdoc through mmrc: {}?",
                what.join(" and ")
            );
            match self.go(LOCAL, &q) {
                Go::Run => {}
                Go::Declined => {
                    return self.todo(LOCAL, &format!("plain cargo: {}", what.join(" and ")));
                }
                Go::Planned => return,
            }
            if !link_ok && let Err(e) = act::ensure_link(&link, &mmrc) {
                return self.todo(
                    LOCAL,
                    &format!("plain cargo: linking {}: {e}", link.display()),
                );
            }
            if !path_ok && let Err(e) = act::put_first_on_user_path(&bin) {
                return self.todo(
                    LOCAL,
                    &format!(
                        "plain cargo: putting {} first on your user PATH: {e}",
                        bin.display()
                    ),
                );
            }
        }
        self.tool_links(&rustdoc, rustdoc_ok, &command, command_ok, &mmrc);
        let found = act::new_session_path().and_then(|p| act::cargo_on_path(&p, &bin));
        match found {
            Some((other, false)) => self.todo(
                LOCAL,
                &format!(
                    "plain cargo: a new terminal runs {} first: it is on the machine's PATH, \
                     which comes before the user's. Put {} before it there (as an \
                     administrator, in System Properties > Environment Variables)",
                    other.display(),
                    bin.display()
                ),
            ),
            _ if link_ok && path_ok => self.line(
                LOCAL,
                &format!("plain cargo: through mmrc ({})", link.display()),
            ),
            _ => self.line(
                LOCAL,
                &format!(
                    "plain cargo: through mmrc ({}) in terminals and apps started from now on",
                    link.display()
                ),
            ),
        }
    }

    /// The local machine: the reference toolchain and how every machine matches it. On the
    /// rustup path, this machine takes it first.
    fn local(&mut self) -> (Plan, Option<Toolchain>) {
        let m = Machine::Local;
        let Some(g) = self.gather(m, Probe::Rustup) else {
            return (Plan::Nothing, None);
        };
        self.check_local_mmrc(&g);
        // rustup that no login shell finds yet: the PATH step below puts it there.
        let off_path = || {
            Some(
                g.facts
                    .proxy_dir
                    .as_ref()?
                    .join(crate::sys::fs::exe_name("rustc")),
            )
        };
        let Some(login_rustc) = g.facts.login_rustc.clone().or_else(off_path) else {
            let why = if g.login_unread {
                format!(
                    "could not read the login PATH of {} (setup runs it as `$SHELL -lc`), and no \
                     rustc is on the PATH setup was started with: if rust is installed, rerun \
                     mmrc setup with its rustc on PATH (rustup's in ~/.cargo/bin); else \
                     install rust (https://rustup.rs)",
                    g.facts.shell.as_deref().unwrap_or("$SHELL")
                )
            } else {
                "no rustc on this machine's login PATH: install rust (https://rustup.rs), then \
                 rerun mmrc setup"
                    .to_string()
            };
            self.refuse(LOCAL, &why);
            return (Plan::Nothing, None);
        };
        // A rustup proxy runs the default toolchain: name it, rather than run the proxy.
        let proxied = g
            .facts
            .proxy_dir
            .as_ref()
            .is_some_and(|d| d.join(crate::sys::fs::exe_name("rustc")) == login_rustc);
        let (rustc, origin) = match (&g.facts.default, proxied) {
            (Some(d), true) => {
                let rustc = toolchain_rustc(&g.rustup_home(), d);
                (
                    rustc,
                    Some(ToolchainOrigin::Rustup {
                        toolchain: d.clone(),
                    }),
                )
            }
            _ => (login_rustc, None),
        };
        let tc = match reference_toolchain(&rustc, &g) {
            Ok(tc) => tc,
            Err(e) => {
                self.refuse(LOCAL, &format!("{}: {e}", rustc.display()));
                return (Plan::Nothing, None);
            }
        };
        let origin = origin.unwrap_or_else(|| crate::toolchain::origin(&tc));
        // Homebrew's rust formula to uninstall once rustup's toolchain is the default.
        let mut leave = None;
        let plan = match origin {
            ToolchainOrigin::Rustup { toolchain } => {
                // Login shells run rustup's, but a PATH that puts Homebrew's bin first (apps,
                // agent harnesses) still runs Homebrew's rustc while it is installed.
                if !self.args.keep_homebrew && brew_has(m, &g, HOMEBREW_RUST) {
                    leave = Some(HOMEBREW_RUST.to_string());
                }
                Plan::Rustup(want_for(&toolchain, &tc.release))
            }
            ToolchainOrigin::Homebrew { formula, version } => {
                let this = if cfg!(target_os = "macos") {
                    "this Mac"
                } else {
                    "this machine"
                };
                let q = format!(
                    "Switch to rustup's {} on {this}? It installs that release with rustup and \
                     makes it the default, uninstalls Homebrew's {formula} unless another \
                     formula needs it, and puts rustup's proxies where every PATH finds them.",
                    tc.release
                );
                if !self.args.keep_homebrew && self.ask(&q) {
                    leave = Some(formula);
                    Plan::Rustup(tc.release.clone())
                } else {
                    Plan::Homebrew { formula, version }
                }
            }
            ToolchainOrigin::Other => Plan::Other(tc.sysroot.clone()),
        };
        let reference = match &plan {
            Plan::Rustup(want) => {
                // After the rustup path, the reference is the toolchain's own rustc (never the
                // proxy, which a rust-toolchain.toml could redirect).
                let after = self.rustup_path(m, want, None, leave.as_deref());
                let own = after.map(|g| (toolchain_rustc(&g.rustup_home(), want), g));
                match own {
                    Some((r, g)) if r.is_file() => match reference_toolchain(&r, &g) {
                        Ok(t) => Some(t),
                        Err(e) => {
                            self.refuse(LOCAL, &format!("{}: {e}", r.display()));
                            Some(tc)
                        }
                    },
                    _ => Some(tc),
                }
            }
            Plan::Homebrew { formula, version } => {
                self.line(LOCAL, &format!("toolchain: homebrew {formula} {version}"));
                Some(tc)
            }
            Plan::Other(sysroot) => {
                let line = other_toolchain_line(sysroot, &tc.release, &g.facts);
                self.line(LOCAL, &line);
                Some(tc)
            }
            Plan::Nothing => None,
        };
        (plan, reference)
    }

    /// Warn if the `mmrc` on this machine's PATH is another build.
    fn check_local_mmrc(&self, g: &Gathered) {
        let Some(rf) = &g.mmrc else { return };
        let v = Command::new(rf)
            .arg("--version")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        if !planning() && !v.contains(&format!("({})", crate::build())) {
            println!(
                "warning: the mmrc on this machine's PATH ({}) reports {v:?}, not this \
                 build ({}): reinstall it",
                rf.display(),
                crate::build()
            );
        }
    }

    /// Gather `m`'s facts, refusing (and returning `None`) if that fails.
    fn gather(&mut self, m: Machine, probe: Probe) -> Option<Gathered> {
        match gather(m, probe) {
            Ok(g) => Some(g),
            Err(e) => {
                self.refuse(m.name(), &e);
                None
            }
        }
    }

    /// The rustup path on `m`: [`rustup_actions`] (gathering again after each step that ran),
    /// then Homebrew's rust formula `leave` left ([`Setup::leave_homebrew`]), then PATH.
    /// Returns the last facts. `need`: the components `want` must have there.
    fn rustup_path(
        &mut self,
        m: Machine,
        want: &str,
        need: Option<&[String]>,
        leave: Option<&str>,
    ) -> Option<Gathered> {
        let host = m.name().to_string();
        let mut g = self.gather(m, Probe::Toolchain(want))?;
        let mut seen = HashSet::new();
        'rounds: for _ in 0..MAX_ROUNDS {
            for a in rustup_actions(want, need, &g.facts, &host, m.is_local(), Mode::Interactive) {
                match self.act(m, &g, a, &mut seen) {
                    Acted::Ran => {
                        g = self.gather(m, Probe::Toolchain(want))?;
                        continue 'rounds;
                    }
                    Acted::Planned(argv) => {
                        if simulate(&mut g, &argv) {
                            continue 'rounds;
                        }
                        break 'rounds;
                    }
                    Acted::Failed => return Some(g),
                    Acted::Nothing => {}
                }
            }
            break;
        }
        let f = &g.facts;
        let line = if m.is_local() && default_is_release(f, want) {
            format!(
                "toolchain: rustup {} (rust {want}, default)",
                f.default.as_deref().map_or("", strip_triple)
            )
        } else if !f.toolchains.iter().any(|t| same_toolchain(t, want)) {
            format!("toolchain: rustup {want} missing")
        } else if f
            .default
            .as_deref()
            .is_some_and(|d| same_toolchain(d, want))
        {
            format!("toolchain: rustup {want} (default)")
        } else {
            format!(
                "toolchain: rustup {want} (not the default: {})",
                f.default.as_deref().unwrap_or("none")
            )
        };
        self.line(&host, &line);
        if let Some(formula) = leave {
            self.leave_homebrew(m, &mut g, want, formula);
        }
        self.path_step(m, &mut g);
        Some(g)
    }

    /// Leave Homebrew's rust `formula` on `m` once rustup's `want` is its default: uninstall
    /// it unless an installed formula needs it (`brew uses --installed`), then link Homebrew's
    /// keg-only rustup into Homebrew's `bin`, where every PATH that has Homebrew finds its
    /// proxies ([`homebrew_exit`]). `g` is gathered again after each step that ran; a dry run
    /// foresees each.
    fn leave_homebrew(&mut self, m: Machine, g: &mut Gathered, want: &str, formula: &str) {
        let host = m.name().to_string();
        let f = &g.facts;
        if f.proxy_dir.is_none()
            || !f
                .default
                .as_deref()
                .is_some_and(|d| same_toolchain(d, want))
        {
            return self.line(
                &host,
                &format!("homebrew {formula}: kept until rustup's {want} is the default"),
            );
        }
        let dependents = match brew_query(m, g, &["uses", "--installed", formula]) {
            Ok(out) => out
                .split_whitespace()
                .map(str::to_string)
                .collect::<Vec<_>>(),
            Err(e) => return self.todo(&host, &format!("homebrew {formula}: kept: {e}")),
        };
        let prefix = g.brew_prefix.as_deref().map(PathBuf::from);
        let brew_bin = prefix.as_ref().map(|p| p.join("bin"));
        // Homebrew's bin is on the login PATH when Homebrew's rustc was found there.
        let bin_on_path = brew_bin
            .as_ref()
            .is_some_and(|b| g.facts.login_rustc.as_deref().and_then(Path::parent) == Some(b));
        let keg = keg_rustup_bin(g, &|p| p.symlink_metadata().is_ok());
        let steps = match homebrew_exit(formula, &dependents, keg.as_deref(), &host) {
            HomebrewExit::Keep(why) => return self.line(&host, &why),
            HomebrewExit::Steps(steps) => steps,
        };
        let mut seen = HashSet::new();
        for (argv, q) in steps {
            let link = argv.get(1).is_some_and(|a| a == "link");
            match self.act(m, g, ToolchainAction::Ask(argv, q), &mut seen) {
                Acted::Ran => {
                    let Some(again) = self.gather(m, Probe::Toolchain(want)) else {
                        return;
                    };
                    *g = again;
                    let done = match (&brew_bin, link) {
                        (Some(bin), true) => format!(
                            "PATH: rustup's proxies linked into {} (brew link --force rustup)",
                            bin.display()
                        ),
                        _ => format!(
                            "homebrew {formula}: uninstalled (its dependencies stay, `brew \
                             autoremove` removes those nothing needs)"
                        ),
                    };
                    self.line(&host, &done);
                }
                Acted::Planned(_) => {
                    let f = &mut g.facts;
                    match (&brew_bin, link) {
                        (Some(bin), true) => {
                            f.rustup = Some(bin.join("rustup"));
                            f.proxy_dir = Some(bin.clone());
                            if bin_on_path {
                                f.login_rustc = Some(bin.join("rustc"));
                            }
                        }
                        (Some(bin), false) => {
                            if f.login_rustc.as_deref().and_then(Path::parent) == Some(bin) {
                                f.login_rustc = None;
                            }
                        }
                        (None, _) => {}
                    }
                }
                Acted::Failed | Acted::Nothing => return,
            }
        }
    }

    /// Do `a` on `m` once (`seen` holds what was already done, declined or refused).
    fn act(
        &mut self,
        m: Machine,
        g: &Gathered,
        a: ToolchainAction,
        seen: &mut HashSet<String>,
    ) -> Acted {
        let host = m.name();
        match a {
            ToolchainAction::None => Acted::Nothing,
            ToolchainAction::Refuse(fix) => {
                if seen.insert(fix.clone()) {
                    self.refuse(host, &fix);
                }
                Acted::Nothing
            }
            // In setup every change is asked first: a `Run` too.
            ToolchainAction::Ask(argv, q) => self.ask_action(m, g, argv, q, seen),
            ToolchainAction::Run(argv) => {
                let q = format!("run `{}` on {host}?", argv.join(" "));
                self.ask_action(m, g, argv, q, seen)
            }
        }
    }

    /// Ask `q` once; on yes run `argv` on `m`.
    fn ask_action(
        &mut self,
        m: Machine,
        g: &Gathered,
        argv: Vec<String>,
        q: String,
        seen: &mut HashSet<String>,
    ) -> Acted {
        if !seen.insert(q.clone()) {
            return Acted::Nothing;
        }
        match self.go(m.name(), &q) {
            Go::Run => self.run_action(m, g, &argv, seen),
            Go::Declined => {
                self.todo(m.name(), &format!("declined: {}", argv.join(" ")));
                Acted::Nothing
            }
            Go::Planned => Acted::Planned(argv),
        }
    }

    /// Run `argv` on `m` (once: running it again means it had no effect).
    fn run_action(
        &mut self,
        m: Machine,
        g: &Gathered,
        argv: &[String],
        seen: &mut HashSet<String>,
    ) -> Acted {
        let shown = argv.join(" ");
        if !seen.insert(format!("run {shown}")) {
            self.refuse(
                m.name(),
                &format!("`{shown}` ran, but {} still needs it", m.name()),
            );
            return Acted::Failed;
        }
        println!("  [{}] $ {shown}", m.name());
        let res = action_words(g, argv).and_then(|w| {
            let w: Vec<&str> = w.iter().map(String::as_str).collect();
            m.show(&w, &shown)
        });
        match res {
            Ok(()) => {
                let new = newly_installed(argv, &g.facts);
                if let Some(name) = new {
                    record_installed_on(&m, &self.paths.dir, name);
                }
                // An install that found the toolchain there leaves nothing to undo.
                if new.is_some() || argv.get(2).is_none_or(|a| a != "install") {
                    changes::Changes::note(|c| c.ran(argv, g.facts.default.as_deref()));
                }
                Acted::Ran
            }
            Err(e) => {
                self.refuse(m.name(), &e);
                Acted::Failed
            }
        }
    }

    /// The PATH step of the rustup path: make `m`'s login shell run rustup's proxies.
    fn path_step(&mut self, m: Machine, g: &mut Gathered) {
        let host = m.name().to_string();
        let Some(proxy) = g.facts.proxy_dir.clone() else {
            return;
        };
        let proxy_rustc = proxy.join(crate::sys::fs::exe_name("rustc"));
        let shell = g.facts.shell.clone().unwrap_or_default();
        // What PATH the login shell has is not known, so not what to change.
        if g.login_unread {
            return self.todo(
                &host,
                &format!(
                    "PATH: could not read the login PATH of {shell} (setup runs it as `$SHELL \
                     -lc`): put {} first on it",
                    proxy.display()
                ),
            );
        }
        if g.facts.login_rustc.as_ref() == Some(&proxy_rustc) {
            self.line(&host, "PATH: rustup's proxies first");
            self.env_path_line(m, &shell, &g.home, &proxy);
            return self.rc_note(m, &shell, &g.home, &proxy_rustc);
        }
        if cfg!(windows) {
            return self.path_step_windows(&host, &proxy, g);
        }
        let profiles = g.profiles.clone();
        let exists = move |p: &Path| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| profiles.iter().any(|f| f == n))
        };
        let getenv = |k: &str| std::env::var_os(k);
        let file = login_profile(&shell, &g.home, &getenv, &exists);
        let profile = file.as_ref().and_then(|f| self.read_file(m, f));
        let still = |g: &Gathered| {
            g.facts
                .login_rustc
                .as_ref()
                .map_or("nothing".to_string(), |r| r.display().to_string())
        };
        match path_fix_with(
            &shell,
            &g.home,
            &proxy,
            profile.as_deref(),
            &exists,
            &getenv,
        ) {
            PathFix::Present => {
                let file = file.unwrap_or_default();
                self.todo(
                    &host,
                    &format!(
                        "PATH: {} is read, but rustc still resolves to {}: move the line to the \
                         end of {}",
                        file.display(),
                        still(g),
                        file.display()
                    ),
                );
            }
            PathFix::Manual(line) => {
                self.todo(
                    &host,
                    &format!("PATH: add to your login shell's profile: {line}"),
                );
            }
            PathFix::Append { file, line } => {
                let q = format!(
                    "put rustup's proxies first on {host}'s PATH by adding `{line}` to {}?",
                    file.display()
                );
                match self.go(&host, &q) {
                    Go::Run => {}
                    Go::Declined => {
                        self.todo(&host, &format!("PATH: add `{line}` to {}", file.display()));
                        return;
                    }
                    Go::Planned => return,
                }
                if let Err(e) = append_line(m, &file, &line) {
                    return self.refuse(&host, &e);
                }
                let Some(again) = self.gather(m, Probe::Paths) else {
                    return;
                };
                g.facts.login_rustc = again.facts.login_rustc.clone();
                if g.facts.login_rustc.as_ref() == Some(&proxy_rustc) {
                    self.line(
                        &host,
                        &format!(
                            "PATH: added {line} to {}. New login shells use rustup's rustc",
                            file.display()
                        ),
                    );
                    self.env_path_line(m, &shell, &g.home, &proxy);
                    self.rc_note(m, &shell, &g.home, &proxy_rustc);
                } else {
                    self.todo(
                        &host,
                        &format!(
                            "PATH: {} is read, but rustc still resolves to {}: move the line \
                             to the end of {}",
                            file.display(),
                            still(g),
                            file.display()
                        ),
                    );
                }
            }
        }
    }

    /// [`Setup::path_step`] on Windows, where no login shell reads a profile: rustup's proxies
    /// are the first `rustc.exe` on the `PATH` a new terminal (cmd, PowerShell, ssh) or app
    /// gets, the machine's then the user's ([`crate::activation::new_session_path`]). If not,
    /// setup asks once to put their dir first on the user's `PATH`; a `rustc.exe` the machine's
    /// `PATH` puts first is a to-do for an administrator.
    fn path_step_windows(&mut self, host: &str, proxy: &Path, g: &Gathered) {
        use crate::activation as act;
        let rustc = crate::sys::fs::exe_name("rustc");
        let proxy_rustc = proxy.join(&rustc);
        let same = |a: &Path, b: &Path| match (a.canonicalize(), b.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => a == b,
        };
        let first = || {
            act::new_session_path().and_then(|p| {
                std::env::split_paths(&p)
                    .filter(|d| d.is_absolute())
                    .map(|d| d.join(&rustc))
                    .find(|f| f.is_file())
            })
        };
        let done = format!(
            "PATH: rustup's proxies first on your user PATH ({}). New terminals use rustup's rustc",
            proxy.display()
        );
        let machine_first = |other: &Path| {
            format!(
                "PATH: a new terminal runs {} first: it is on the machine's PATH, which comes \
                 before the user's. Put {} before it there (as an administrator, in System \
                 Properties > Environment Variables)",
                other.display(),
                proxy.display()
            )
        };
        let now = first();
        if now.as_deref().is_some_and(|r| same(r, &proxy_rustc)) {
            return self.line(host, &done);
        }
        if let Some(other) = &now
            && !act::on_user_path(other.parent().unwrap_or(Path::new("")))
        {
            return self.todo(host, &machine_first(other));
        }
        let runs = now
            .as_ref()
            .or(g.facts.login_rustc.as_ref())
            .map_or("no rustc".to_string(), |r| r.display().to_string());
        let q = format!(
            "put rustup's proxies ({}) first on your user PATH (a new terminal runs {runs} now)?",
            proxy.display()
        );
        match self.go(host, &q) {
            Go::Run => {}
            Go::Declined => {
                return self.todo(
                    host,
                    &format!("PATH: put {} first on your user PATH", proxy.display()),
                );
            }
            Go::Planned => return,
        }
        if let Err(e) = act::put_first_on_user_path(proxy) {
            return self.todo(
                host,
                &format!(
                    "PATH: putting {} first on your user PATH: {e}",
                    proxy.display()
                ),
            );
        }
        changes::Changes::note(|c| {
            let dir = proxy.display();
            c.did(
                &format!("putting {dir} first on your user PATH"),
                &format!("take {dir} off it in System Properties > Environment Variables"),
            )
        });
        match first() {
            Some(other) if !same(&other, &proxy_rustc) => self.todo(host, &machine_first(&other)),
            _ => self.line(host, &done),
        }
    }

    /// Setup's PATH line (rustup's proxies first) also in the files shells read when they are
    /// not login shells ([`crate::activation::env_files_for`]; POSIX syntax only, not fish's),
    /// when the login profile has it: the commands coding agents run then find rustup's rustc
    /// too.
    fn env_path_line(&mut self, m: Machine, shell: &str, home: &Path, proxy: &Path) {
        let Some(profile) = crate::activation::profile_for(shell, home) else {
            return;
        };
        let holds = |s: &Self, p: &Path, line: &str| {
            s.read_file(m, p)
                .is_some_and(|t| t.lines().any(|l| l.trim() == line))
        };
        if !holds(self, &profile, &path_line_in(shell, proxy)) {
            return;
        }
        for env in crate::activation::env_files_for(shell, home) {
            let nu = env.extension().is_some_and(|e| e == "nu");
            let line = path_line_in(if nu { "nu" } else { "sh" }, proxy);
            if env.extension().is_some_and(|e| e == "fish") || holds(self, &env, &line) {
                continue;
            }
            let q = format!(
                "put rustup's proxies first for shells that are not login shells, as coding \
                 agents run commands, by adding `{line}` to {}?",
                env.display()
            );
            match self.go(LOCAL, &q) {
                Go::Run => {}
                Go::Declined => {
                    self.todo(LOCAL, &format!("PATH: add `{line}` to {}", env.display()));
                    continue;
                }
                Go::Planned => continue,
            }
            match append_line(m, &env, &line) {
                Ok(()) => self.line(LOCAL, &format!("PATH: added {line} to {}", env.display())),
                Err(e) => self.todo(LOCAL, &format!("PATH: adding to {}: {e}", env.display())),
            }
        }
    }

    /// The PATH check runs a login shell, which doesn't read the rc file interactive shells
    /// do: when `m`'s sets PATH, say so ([`rc_path_note`]).
    fn rc_note(&mut self, m: Machine, shell: &str, home: &Path, proxy_rustc: &Path) {
        let Some(rc) = rc_file(shell, home) else {
            return;
        };
        let text = self.read_file(m, &rc);
        if let Some(note) = rc_path_note(&rc, text.as_deref(), proxy_rustc) {
            self.line(m.name(), &note);
        }
    }

    /// `file` on `m`, if it can be read.
    fn read_file(&self, m: Machine, file: &Path) -> Option<String> {
        match m {
            Machine::Local => std::fs::read_to_string(file).ok(),
        }
    }

    /// Tell the local daemon to reload its config.
    fn reload_local(&mut self) {
        match crate::cli::control(&self.paths.socket, Control::Reload) {
            Ok(crate::protocol::ControlReply::Reloaded(Some(e))) => self.refuse(
                LOCAL,
                &format!("the daemon could not reload the config: {e}"),
            ),
            Ok(crate::protocol::ControlReply::ReloadedLater(keys)) => println!(
                "  [{LOCAL}] the daemon reloaded its config. {} take effect when it restarts \
                 (`mmrc stop` while no build runs: the service starts it again)",
                keys.join(", ")
            ),
            Ok(_) => println!("  [{LOCAL}] the daemon reloaded its config"),
            Err(e) if crate::cli::no_daemon(&e) => {
                println!("  [{LOCAL}] no daemon running: it reads the config when it starts")
            }
            Err(e) => println!("  [{LOCAL}] could not tell the daemon to reload: {e}"),
        }
    }

    /// The farm: join the one a token names (`--join-token`, `MMRC_JOIN_TOKEN`), else say how
    /// this machine joins one. Nothing else joins a farm here.
    fn farm(&mut self) {
        use crate::farm::{FarmControl, FarmControlReply};
        use crate::protocol::ControlReply;
        let token = self.args.join_token.clone().or_else(|| {
            std::env::var("MMRC_JOIN_TOKEN")
                .ok()
                .filter(|t| !t.trim().is_empty())
        });
        if self.args.dry_run {
            if token.is_some() {
                self.line(LOCAL, "would: join the farm the token names");
            }
            return;
        }
        let ask = |c: FarmControl| {
            crate::cli::control_within(
                &self.paths.socket,
                Control::Farm(c),
                std::time::Duration::from_secs(120),
            )
        };
        if let Some(token) = token {
            match ask(FarmControl::JoinToken { token, at: vec![] }) {
                Ok(ControlReply::Farm(FarmControlReply::Done(t))) => {
                    println!("  [{LOCAL}] {t}");
                    self.line(LOCAL, &format!("farm: {t}"));
                }
                Ok(ControlReply::Farm(FarmControlReply::Refused(e))) => {
                    self.refuse(LOCAL, &format!("joining with the token: {e}"))
                }
                Ok(other) => self.refuse(
                    LOCAL,
                    &format!("joining with the token: unexpected answer {other:?}"),
                ),
                Err(e) => self.refuse(LOCAL, &format!("joining with the token: {e}")),
            }
            return;
        }
        if let Ok(ControlReply::Farm(FarmControlReply::Members(rows))) = ask(FarmControl::Members) {
            let n = rows.iter().filter(|r| r.role != "removed").count();
            let interactive = self.args.agreed || self.args.ask_each;
            if n <= 1 && interactive {
                let offers = match ask(FarmControl::Offers) {
                    Ok(ControlReply::Farm(FarmControlReply::Offers(o))) => o,
                    _ => Vec::new(),
                };
                if let [o] = offers.as_slice() {
                    let line = crate::cli::farm_printable(&o.line());
                    print!("{}", crate::cli::farm_printable(&o.question()));
                    let _ = io::stdout().flush();
                    let mut answer = String::new();
                    let yes = self.input.read_line(&mut answer).is_ok()
                        && crate::farm::nearby::Offer::accepted(&answer);
                    if yes {
                        match ask(FarmControl::JoinNearby {
                            farm: Some(o.farm.clone()),
                        }) {
                            Ok(ControlReply::Farm(FarmControlReply::Done(t))) => {
                                println!("  [{LOCAL}] {t}");
                                self.line(LOCAL, &format!("farm: {t}"));
                            }
                            Ok(ControlReply::Farm(FarmControlReply::Refused(e))) => {
                                self.refuse(LOCAL, &format!("joining {line}: {e}"))
                            }
                            Ok(other) => self.refuse(
                                LOCAL,
                                &format!("joining {line}: unexpected answer {other:?}"),
                            ),
                            Err(e) => self.refuse(LOCAL, &format!("joining {line}: {e}")),
                        }
                        return;
                    }
                } else if offers.len() > 1 {
                    for o in &offers {
                        let line = crate::cli::farm_printable(&o.line());
                        println!(
                            "  [{LOCAL}] {line}: to join it, mmrc farm join --farm {}",
                            o.farm
                        );
                    }
                }
            }
            if n <= 1 {
                let hint = "this machine is alone in its farm. To add it to yours, run \
                            mmrc farm invite on a machine of it, then here: mmrc farm join \
                            <code>";
                println!("  [{LOCAL}] {hint}");
                self.line(LOCAL, &format!("farm: {hint}"));
            } else {
                self.line(LOCAL, &format!("farm: {n} machines (mmrc farm members)"));
            }
        }
    }

    /// The std of each other farm member's host for this machine's rustup toolchain (`plan`,
    /// installed at `tc`), so their units compile here with it ([`member_targets_wanted`]):
    /// asked once, added with rustup.
    fn member_targets(&mut self, plan: &Plan, tc: Option<&Toolchain>) {
        use crate::farm::{FarmControl, FarmControlReply};
        use crate::protocol::ControlReply;
        let (Plan::Rustup(want), Some(tc)) = (plan, tc) else {
            return;
        };
        let view = match crate::cli::control(&self.paths.socket, Control::Farm(FarmControl::View)) {
            Ok(ControlReply::Farm(FarmControlReply::View(v))) => v,
            _ => return,
        };
        let hosts: Vec<String> = (view.rows.iter())
            .filter(|r| r.name != view.me)
            .map(|r| r.summary.host_triple.clone())
            .collect();
        let rustlib = tc.sysroot.join("lib").join("rustlib");
        let add =
            member_targets_wanted(&triple(), &hosts, &|t| rustlib.join(t).join("lib").is_dir());
        if add.is_empty() {
            return;
        }
        let m = Machine::Local;
        let Some(g) = self.gather(m, Probe::Rustup) else {
            return;
        };
        if g.facts.rustup.is_none() {
            return;
        }
        let want = installed_name(&tc.sysroot).unwrap_or(want);
        let mut argv = argv(&["rustup", "target", "add", "--toolchain", want]);
        argv.extend(add.iter().cloned());
        let q = format!(
            "add the std of the other farm members' hosts ({}) to rust {want} on {LOCAL}, so \
             their compiles can run here: run `{}`?",
            add.join(", "),
            argv.join(" ")
        );
        self.ask_action(m, &g, argv, q, &mut HashSet::new());
    }

    /// `mmrc doctor` on `m`, printed: with the `PATH` a new terminal has, not the one setup was
    /// started with, which its changes don't reach. When plain cargo differs between the two,
    /// that is the last thing said.
    fn doctor(&mut self, m: Machine) {
        use crate::activation as act;
        let path = act::new_session_path().or_else(|| {
            let g = gather(m, Probe::Paths).ok()?;
            g.login_path.map(OsString::from)
        });
        let out = match m {
            Machine::Local => std::env::current_exe()
                .map_err(|e| e.to_string())
                .and_then(|exe| {
                    let mut c = Command::new(exe);
                    if let Some(p) = &path {
                        c.env("PATH", p);
                    }
                    c.arg("doctor")
                        .stdin(Stdio::null())
                        .output()
                        .map_err(|e| e.to_string())
                })
                .map(|o| {
                    format!(
                        "{}{}",
                        String::from_utf8_lossy(&o.stdout),
                        String::from_utf8_lossy(&o.stderr)
                    )
                }),
        };
        match out {
            Ok(text) => {
                for l in text.lines() {
                    println!("  [{}] {l}", m.name());
                }
            }
            Err(e) => println!("  [{}] mmrc doctor: {e}", m.name()),
        }
        let bin = act::bin_dir();
        let shim = |p: &OsString| matches!(act::cargo_on_path(p, &bin), Some((_, true)));
        if path.as_ref().is_some_and(shim) && !std::env::var_os("PATH").is_some_and(|p| shim(&p)) {
            self.line(
                LOCAL,
                "next: open a new terminal (this one keeps its old PATH) and build as usual",
            );
        }
    }

    // ---- output ----

    /// Whether to make one change: `--dry-run` only shows it (and lists it in the summary),
    /// otherwise it is asked ([`Setup::ask`]).
    fn go(&mut self, host: &str, q: &str) -> Go {
        if self.args.dry_run {
            if !planning() {
                println!("  [{host}] would ask: {q}");
            }
            let first = q.lines().next().unwrap_or(q).trim_end_matches('?');
            self.line(host, &format!("would: {first}"));
            return Go::Planned;
        }
        if self.ask(q) { Go::Run } else { Go::Declined }
    }

    /// Ask `q` (y/N): `--yes` answers yes; otherwise a line from stdin (none: no). A dry run
    /// asks nothing and plans the yes (it changes nothing either way).
    fn ask(&mut self, q: &str) -> bool {
        self.answer(q).unwrap_or(false)
    }

    /// [`Setup::ask`], telling no answer (end of input, a read error) from a no: `None`.
    fn answer(&mut self, q: &str) -> Option<bool> {
        if self.args.dry_run {
            if !planning() {
                println!("{q} [y/N] (dry run: planning yes)");
            }
            return Some(true);
        }
        // What follows a yes changes something.
        if self.args.yes {
            keep_login(false);
            println!("{q} [y/N] y (--yes)");
            return Some(true);
        }
        print!("{q} [y/N] ");
        let _ = io::stdout().flush();
        let mut line = String::new();
        let yes = match self.input.read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(matches!(
                line.trim().to_ascii_lowercase().as_str(),
                "y" | "yes"
            )),
        };
        if line.is_empty() {
            println!();
        }
        // The user may have changed a profile while the question stood.
        keep_login(yes != Some(true));
        yes
    }

    /// A summary line for `host`.
    fn line(&mut self, host: &str, what: &str) {
        self.summary.push(format!("{host}: {what}"));
    }

    /// A summary line for `host` that makes the exit code 1.
    fn fail_line(&mut self, host: &str, what: &str) {
        self.failed = true;
        self.line(host, what);
    }

    /// Something setup can't do on `host`: print the fix; exit 1.
    fn refuse(&mut self, host: &str, fix: &str) {
        if !planning() {
            eprintln!("mmrc setup: {host}: {fix}");
        }
        self.fail_line(host, &format!("refused: {fix}"));
    }

    /// Something left for the user to do on `host`; exit 1.
    fn todo(&mut self, host: &str, what: &str) {
        if !planning() {
            println!("  [{host}] to do: {what}");
        }
        self.fail_line(host, &format!("to do: {what}"));
    }
}

/// What one action did.
enum Acted {
    Nothing,
    Ran,
    Failed,
    /// A dry run would run this argv.
    Planned(Vec<String>),
}

/// What to do with one change.
enum Go {
    Run,
    Declined,
    /// `--dry-run`: shown, not done.
    Planned,
}

/// Homebrew's rust formula.
const HOMEBREW_RUST: &str = "rust";

/// `brew <args>` on `m` (as [`action_words`] runs it), its output. A query: run in a dry run
/// too.
fn brew_query(m: Machine, g: &Gathered, args: &[&str]) -> Result<String, String> {
    let mut a = vec!["brew".to_string()];
    a.extend(args.iter().map(|s| s.to_string()));
    let words = action_words(g, &a)?;
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    m.capture(&words, &a.join(" "))
}

/// Whether Homebrew on `m` has `formula` installed (`brew list --versions`); `false` without
/// brew.
fn brew_has(m: Machine, g: &Gathered, formula: &str) -> bool {
    g.brew.is_some()
        && brew_query(m, g, &["list", "--versions", formula]).is_ok_and(|o| !o.trim().is_empty())
}

/// Homebrew's `bin`, when `g`'s rustup is Homebrew's keg-only formula and not linked there
/// (`exists` tells `<bin>/rustup` is absent): its proxies are only in `<prefix>/opt/rustup/bin`.
fn keg_rustup_bin(g: &Gathered, exists: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    let prefix = PathBuf::from(g.brew_prefix.as_deref()?);
    let rustup = g.facts.rustup.as_ref()?;
    if !rustup.starts_with(prefix.join("opt/rustup"))
        && !rustup.starts_with(prefix.join("Cellar/rustup"))
    {
        return None;
    }
    let bin = prefix.join("bin");
    (!exists(&bin.join("rustup"))).then_some(bin)
}

/// What leaving Homebrew's rust takes ([`homebrew_exit`]).
#[derive(Debug, PartialEq, Eq)]
enum HomebrewExit {
    /// It stays: the summary line saying why.
    Keep(String),
    /// These argvs with their questions, in order.
    Steps(Vec<(Vec<String>, String)>),
}

/// Leaving Homebrew's rust `formula` on `host`: kept while installed formulae need it
/// (`dependents`, as `brew uses --installed` lists them); else its uninstall, then, when
/// rustup is Homebrew's unlinked keg (`keg_bin`: Homebrew's `bin`), its link into that `bin`.
fn homebrew_exit(
    formula: &str,
    dependents: &[String],
    keg_bin: Option<&Path>,
    host: &str,
) -> HomebrewExit {
    if !dependents.is_empty() {
        return HomebrewExit::Keep(format!(
            "homebrew {formula}: kept, as {} need it (brew uses --installed {formula}). Apps \
             that put Homebrew's bin first on PATH still run its rustc",
            dependents.join(", ")
        ));
    }
    let mut steps = vec![(
        argv(&["brew", "uninstall", formula]),
        format!(
            "uninstall Homebrew's {formula} from {host} (no installed formula needs it), so no \
             PATH runs its rustc (mmrc setup --keep-homebrew keeps it)?"
        ),
    )];
    if let Some(bin) = keg_bin {
        steps.push((
            argv(&["brew", "link", "--force", "rustup"]),
            format!(
                "link rustup's proxies into {}, where every PATH with Homebrew finds them (brew \
                 link --force rustup)?",
                bin.display()
            ),
        ));
    }
    HomebrewExit::Steps(steps)
}

/// The summary line for a local toolchain from neither Homebrew nor rustup (a distribution's
/// package, nix, a build of one's own) at `sysroot`, of release `release`: no peer can install
/// it, and exactly what to run to build with rustup's instead (`f`: whether rustup is here).
fn other_toolchain_line(sysroot: &Path, release: &str, f: &MachineFacts) -> String {
    let fix = match (&f.rustup, &f.proxy_dir) {
        (Some(_), proxy) => format!(
            "run `rustup toolchain install {release} && rustup default {release}`, put {} \
             first on PATH in your login profile, then rerun mmrc setup",
            proxy
                .as_deref()
                .map_or_else(|| "~/.cargo/bin".to_string(), |p| p.display().to_string())
        ),
        (None, _) => {
            crate::toolchain::LocalOnly::from_origin(&ToolchainOrigin::Other, sysroot, release)
                .map(|l| l.install_rustup())
                .unwrap_or_default()
        }
    };
    format!(
        "toolchain: {} (not from Homebrew or rustup): other machines cannot install it, so this \
         machine compiles its own work and still serves others. To share its compiles, {fix}",
        sysroot.display()
    )
}

/// A dry run's stand-in for gathering again after `argv` ran: its effect on the facts. `false`
/// if it can't be foreseen (`brew update`).
fn simulate(g: &mut Gathered, argv: &[String]) -> bool {
    let prefix = PathBuf::from(g.brew_prefix.as_deref().unwrap_or("/opt/homebrew"));
    let f = &mut g.facts;
    let a: Vec<&str> = argv.iter().map(String::as_str).collect();
    match a.as_slice() {
        ["brew", "install", "rustup"] => {
            let rustup = prefix.join("opt/rustup/bin/rustup");
            f.proxy_dir = rustup.parent().map(Path::to_path_buf);
            f.rustup = Some(rustup);
        }
        ["rustup", "toolchain", "install", t, rest @ ..] => {
            f.toolchains.push(t.to_string());
            f.components = Some(match rest {
                [.., "--component", list] => list.split(',').map(str::to_string).collect(),
                _ => Vec::new(),
            });
        }
        ["rustup", "component", "add", "--toolchain", _, added @ ..] => {
            let have = f.components.get_or_insert_with(Vec::new);
            have.extend(added.iter().map(|c| c.to_string()));
        }
        ["rustup", "default", t] => {
            f.default = Some(t.to_string());
            f.default_release = None;
        }
        _ => return false,
    }
    true
}

/// Set while setup plans before its one question ([`main`]): steps and planned questions
/// are not printed, only the plan's summary.
static PLANNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn planning() -> bool {
    PLANNING.load(std::sync::atomic::Ordering::Relaxed)
}

/// Announce a step.
fn step(host: &str, what: &str) {
    if !planning() {
        println!("==> [{host}] {what}");
    }
}

/// `key = value` as a TOML line (strings quoted), for questions and to-dos.
fn toml_line(key: &str, value: &str) -> String {
    if key == crate::cargo_config::WRAPPER
        || key == crate::cargo_config::RUSTDOC
        || key == crate::cargo_config::RUSTC
    {
        format!("{key} = {}", toml_str(value))
    } else {
        format!("{key} = {value}")
    }
}

/// The line an [`Edit`](crate::cargo_config::Edit) writes.
fn edit_line(e: &crate::cargo_config::Edit) -> String {
    use crate::cargo_config::Edit;
    match e {
        Edit::Present => String::new(),
        Edit::Set { key, to, from } => match from {
            Some(f) => format!("{} (was {})", toml_line(key, to), toml_str(f)),
            None => toml_line(key, to),
        },
        Edit::Conflict { key, ours, .. } => toml_line(key, ours),
        Edit::Include { file, from, to, .. } => match from {
            Some(f) if f == to => format!("write {}, which it includes", file.display()),
            Some(f) => format!("{} (was {f})", toml_line(crate::cargo_config::INCLUDE, to)),
            None => toml_line(crate::cargo_config::INCLUDE, to),
        },
        Edit::Remove { key, current } => format!("remove {}", toml_line(key, current)),
    }
}

/// `<home>/toolchains/<name>[-<triple>]/bin/rustc`: whichever dir exists (the suffixed one
/// if neither does).
fn toolchain_rustc(rustup_home: &Path, name: &str) -> PathBuf {
    let dir = rustup_home.join("toolchains");
    let rustc = crate::sys::fs::exe_name("rustc");
    let plain = dir.join(name).join("bin").join(&rustc);
    let suffixed = dir
        .join(format!("{}-{}", strip_triple(name), triple()))
        .join("bin")
        .join(&rustc);
    if !suffixed.is_file() && plain.is_file() {
        plain
    } else {
        suffixed
    }
}

/// The name rustup has for the toolchain at `sysroot` (`<rustup home>/toolchains/<name>`). An
/// unpinned `stable` has only that one: `rustup target add` to its release would install a
/// second whole toolchain.
fn installed_name(sysroot: &Path) -> Option<&str> {
    let in_rustup = sysroot.parent()?.file_name()? == "toolchains";
    sysroot.file_name()?.to_str().filter(|_| in_rustup)
}

/// The toolchain `rustc` is, run with the machine's `HOME` and `RUSTUP_HOME` in `/`.
fn reference_toolchain(rustc: &Path, g: &Gathered) -> io::Result<Toolchain> {
    let mut env = vec![("HOME".to_string(), g.home.display().to_string())];
    if let Some(h) = &g.rustup_home {
        env.push(("RUSTUP_HOME".to_string(), h.clone()));
    }
    let tc = ToolchainCache::new().get(&[rustc.to_path_buf()], &env, Path::new("/"))?;
    Ok((*tc).clone())
}

/// [`crate::activation::add_block`], with how the file was before kept for an uninstall.
fn add_block(path: &Path) -> io::Result<Option<Option<PathBuf>>> {
    let was = std::fs::read_to_string(path).ok();
    let added = crate::activation::add_block(path)?;
    if added.is_some() {
        let text = was.as_deref();
        let open = text.is_some_and(|t| !t.is_empty() && !t.ends_with('\n'));
        let joined = if open { "\n" } else { "" };
        changes::Changes::note(|c| c.file_was(path, text, joined));
    }
    Ok(added)
}

/// Append `line` to `file` on `m` (on its own line). In a file holding mmrc's PATH block
/// ([`crate::activation::BLOCK_START`]), the line goes just before the block, after a backup,
/// so the block stays last and its dir first on PATH.
fn append_line(m: Machine, file: &Path, line: &str) -> Result<(), String> {
    match m {
        Machine::Local => {
            let err = |e: io::Error| format!("{}: {e}", file.display());
            if let Ok(text) = std::fs::read_to_string(file)
                && let Some(updated) = with_line_before_block(&text, line)
            {
                crate::cargo_config::backup(file, &text).map_err(err)?;
                return crate::cargo_config::replace(file, &updated).map_err(err);
            }
            let existing = std::fs::read(file).unwrap_or_default();
            if let Some(dir) = file.parent() {
                std::fs::create_dir_all(dir).map_err(err)?;
            }
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(file)
                .map_err(|e| format!("{}: {e}", file.display()))?;
            let mut text = String::new();
            if !existing.is_empty() && !existing.ends_with(b"\n") {
                text.push('\n');
            }
            text.push_str(line);
            text.push('\n');
            f.write_all(text.as_bytes())
                .map_err(|e| format!("{}: {e}", file.display()))
        }
    }
}

/// `text` with `line` on its own line just before mmrc's PATH block; `None` without a block.
fn with_line_before_block(text: &str, line: &str) -> Option<String> {
    let mut at = 0;
    for l in text.split_inclusive('\n') {
        if l.trim() == crate::activation::BLOCK_START {
            return Some(format!("{}{line}\n{}", &text[..at], &text[at..]));
        }
        at += l.len();
    }
    None
}

/// The toolchains this machine can run, with their rustc: Homebrew's `rust*` kegs and rustup's
/// toolchains. Cheap: one memoized `rustc -vV` per candidate, nothing content-hashed.
///
/// Homebrew's prefix is `$HOMEBREW_PREFIX`, else `/opt/homebrew` and `/usr/local`; rustup's
/// home is `$RUSTUP_HOME`, else `~/.rustup`. A candidate whose `-vV` fails is left out.
pub fn local_toolchains() -> Vec<(ToolchainInfo, PathBuf /* rustc */)> {
    let var = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let rustup_home = var("RUSTUP_HOME").unwrap_or_else(|| {
        (crate::fsutil::cargos_home(|k| std::env::var_os(k)))
            .unwrap_or_else(home)
            .join(".rustup")
    });
    local_toolchains_in(&brew_prefixes(), &rustup_home)
}

/// Where Homebrew may be: `$HOMEBREW_PREFIX`, else its two defaults.
fn brew_prefixes() -> Vec<PathBuf> {
    match std::env::var_os("HOMEBREW_PREFIX").filter(|v| !v.is_empty()) {
        Some(p) => vec![p.into()],
        None => vec![PathBuf::from("/opt/homebrew"), PathBuf::from("/usr/local")],
    }
}

/// [`local_toolchains`] with Homebrew prefixes `prefixes` and rustup home `rustup_home`.
fn local_toolchains_in(prefixes: &[PathBuf], rustup_home: &Path) -> Vec<(ToolchainInfo, PathBuf)> {
    candidates(prefixes, rustup_home)
        .into_iter()
        .filter_map(|(rustc, root)| {
            let id = toolchain_id(&rustc).ok()?;
            let origin = origin_at(&rustc, &root);
            Some((ToolchainInfo { id, origin }, rustc))
        })
        .collect()
}

/// The `(rustc, install root)` of each candidate toolchain, in listing order: each prefix's
/// `opt/rust*/bin/rustc` (not `rustup*`: its rustc is a proxy, and the daemon runs no rustup),
/// then rustup's `toolchains/*/bin/rustc`; each dir's entries sorted by name.
fn candidates(prefixes: &[PathBuf], rustup_home: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut out = Vec::new();
    for p in prefixes {
        out.extend(installs(&p.join("opt"), |n| {
            n.starts_with("rust") && !n.starts_with("rustup")
        }));
    }
    out.extend(installs(&rustup_home.join("toolchains"), |_| true));
    out
}

/// `(<dir>/<name>/bin/rustc, <dir>/<name>)` for each `name` in `dir` that `keep` accepts and
/// that has a `bin/rustc` file, sorted by name. A missing or unreadable `dir` has none.
fn installs(dir: &Path, keep: impl Fn(&str) -> bool) -> Vec<(PathBuf, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = rd
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| keep(n))
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|n| {
            let rustc = crate::sys::fs::exe_name("rustc");
            (dir.join(&n).join("bin").join(rustc), dir.join(n))
        })
        .filter(|(rustc, _)| rustc.is_file())
        .collect()
}

/// This user's home: `HOME`, else the password database's, else `/`.
fn home() -> PathBuf {
    crate::fsutil::home_dir()
}

/// The rustc of a local toolchain whose fingerprint is `fp`: only candidates whose identity is
/// `id` are fingerprinted (lazily, memoized by `tcs`), in listing order; the first match wins.
pub fn find_toolchain(tcs: &ToolchainCache, fp: &Digest, id: &ToolchainId) -> Option<PathBuf> {
    find_in(&local_toolchains(), tcs, fp, id)
}

/// [`find_toolchain`] among the listing `list`: the peer's own matcher
/// ([`crate::remote::server::find_tools_in`]: one candidate loop), so a
/// clippy fingerprint finds its toolchain here too.
fn find_in(
    list: &[(ToolchainInfo, PathBuf)],
    tcs: &ToolchainCache,
    fp: &Digest,
    id: &ToolchainId,
) -> Option<PathBuf> {
    let (tools, _) = crate::remote::server::find_tools_in(list, tcs, fp, id, None, None)?;
    tools.last().cloned()
}

#[cfg(test)]
mod tests {
    /// Other members' hosts this machine lacks the std of, but never a Windows host's on a
    /// Unix machine, nor its own.
    #[test]
    fn member_targets_follow_the_path_styles() {
        let hosts: Vec<String> = [
            "x86_64-unknown-linux-gnu",
            "aarch64-pc-windows-msvc",
            "aarch64-apple-darwin",
            "x86_64-apple-darwin",
            "x86_64-unknown-linux-gnu",
            "",
        ]
        .map(String::from)
        .to_vec();
        let has = |t: &str| t == "x86_64-apple-darwin";
        assert_eq!(
            super::member_targets_wanted("aarch64-apple-darwin", &hosts, &has),
            ["x86_64-unknown-linux-gnu"]
        );
        assert_eq!(
            super::member_targets_wanted("x86_64-pc-windows-msvc", &hosts, &has),
            [
                "aarch64-apple-darwin",
                "aarch64-pc-windows-msvc",
                "x86_64-unknown-linux-gnu"
            ]
        );
    }

    use super::*;
    #[cfg(unix)]
    use crate::sys::fs::{PermissionsExt, symlink};
    use std::process::Command;

    /// The real rustc on PATH, as its sysroot's `bin/rustc` (not a rustup proxy).
    fn real_rustc() -> PathBuf {
        let out = Command::new("rustc")
            .args(["--print", "sysroot"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let sysroot = PathBuf::from(String::from_utf8(out.stdout).unwrap().trim());
        std::fs::canonicalize(sysroot.join("bin/rustc")).unwrap()
    }

    fn home() -> PathBuf {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/".into()))
    }

    /// Every long flag the README, the manual and the agents' guide give `mmrc setup` is one it
    /// takes.
    #[test]
    fn documented_setup_flags_exist() {
        use clap::CommandFactory;
        let cmd = Args::command();
        let takes_value = |name: &str| {
            cmd.get_arguments()
                .find(|a| a.get_long() == Some(name))
                .map(|a| a.get_action().takes_values())
        };
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut seen = 0;
        for doc in [
            "README.md",
            "docs/manual.md",
            "docs/agents.md",
            "docs/installation.md",
        ] {
            let text = std::fs::read_to_string(root.join(doc)).unwrap();
            let words: Vec<&str> = text.split_whitespace().collect();
            for (i, w) in words.windows(2).enumerate() {
                if !w[0].ends_with("mmrc") || w[1] != "setup" {
                    continue;
                }
                let mut value_next = false;
                for word in &words[i + 2..] {
                    let core = word.trim_matches(|c| "[]`,.;:()*…".contains(c));
                    if let Some(flag) = core.strip_prefix("--") {
                        let name = flag.split('=').next().unwrap();
                        let Some(v) = takes_value(name) else {
                            panic!("{doc}: `mmrc setup --{name}`: setup takes no such flag");
                        };
                        seen += 1;
                        value_next = v && !flag.contains('=');
                    } else if value_next || core.starts_with('<') {
                        value_next = false;
                    } else {
                        break;
                    }
                    if word.contains('`') {
                        break;
                    }
                }
            }
        }
        assert!(seen >= 8, "found {seen} documented setup flags");
    }

    /// `dir/<rel>` as a symlink to `target`, its parents created.
    #[cfg(unix)]
    fn link(dir: &Path, rel: &str, target: &Path) -> PathBuf {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        symlink(target, &p).unwrap();
        p
    }

    /// Leaving Homebrew's rust: kept, naming them, while installed formulae need it; else its
    /// uninstall, then the link of Homebrew's keg-only rustup when there is one.
    #[cfg(unix)]
    #[test]
    fn homebrew_exit_plan() {
        let keep = homebrew_exit("rust", &s(&["librsvg", "zola"]), None, "this machine");
        let HomebrewExit::Keep(why) = keep else {
            panic!("{keep:?}")
        };
        assert!(
            why.starts_with("homebrew rust: kept, as librsvg, zola need it"),
            "{why}"
        );
        let keg = Path::new("/opt/homebrew/bin");
        let HomebrewExit::Steps(steps) = homebrew_exit("rust", &[], Some(keg), "this machine")
        else {
            panic!("steps")
        };
        let argvs: Vec<&Vec<String>> = steps.iter().map(|(a, _)| a).collect();
        assert_eq!(
            argvs,
            [
                &s(&["brew", "uninstall", "rust"]),
                &s(&["brew", "link", "--force", "rustup"])
            ]
        );
        assert!(steps[1].1.contains("/opt/homebrew/bin"), "{}", steps[1].1);
        let HomebrewExit::Steps(steps) = homebrew_exit("rust", &[], None, "this machine") else {
            panic!("steps")
        };
        assert_eq!(steps.len(), 1, "no link without a keg-only rustup");
    }

    /// The link step applies to Homebrew's rustup only, and only while it is not linked into
    /// Homebrew's `bin`.
    #[cfg(unix)]
    #[test]
    fn keg_rustup_link_step() {
        let g = |rustup: &str| Gathered {
            facts: MachineFacts {
                rustup: Some(rustup.into()),
                ..MachineFacts::default()
            },
            brew_prefix: Some("/opt/homebrew".into()),
            ..Gathered::default()
        };
        let none = |_: &Path| false;
        let linked = |p: &Path| p == Path::new("/opt/homebrew/bin/rustup");
        let keg = g("/opt/homebrew/opt/rustup/bin/rustup");
        assert_eq!(
            keg_rustup_bin(&keg, &none),
            Some(PathBuf::from("/opt/homebrew/bin"))
        );
        assert_eq!(keg_rustup_bin(&keg, &linked), None, "already linked");
        assert_eq!(
            keg_rustup_bin(&g("/opt/homebrew/Cellar/rustup/1.28.2/bin/rustup"), &none),
            Some(PathBuf::from("/opt/homebrew/bin"))
        );
        assert_eq!(keg_rustup_bin(&g("/u/.cargo/bin/rustup"), &none), None);
        let no_brew = Gathered {
            brew_prefix: None,
            ..keg
        };
        assert_eq!(keg_rustup_bin(&no_brew, &none), None);
    }

    /// A distribution's (or nix's, or one's own) rust: the line says peers can't install it and
    /// exactly what to run, with rustup or without.
    #[cfg(unix)]
    #[test]
    fn other_toolchain_line_says_what_to_run() {
        let none = MachineFacts::default();
        let l = other_toolchain_line(Path::new("/usr"), "1.100.1", &none);
        assert!(
            l.starts_with("toolchain: /usr (not from Homebrew or rustup)"),
            "{l}"
        );
        assert!(
            l.contains("compiles its own work and still serves others"),
            "{l}"
        );
        assert!(
            l.contains("sh.rustup.rs | sh -s -- -y --default-toolchain 1.100.1"),
            "{l}"
        );
        let with = MachineFacts {
            rustup: Some("/u/.cargo/bin/rustup".into()),
            proxy_dir: Some("/u/.cargo/bin".into()),
            ..MachineFacts::default()
        };
        let l = other_toolchain_line(Path::new("/usr"), "1.100.1", &with);
        assert!(
            l.contains(
                "run `rustup toolchain install 1.100.1 && rustup default 1.100.1`, put \
                 /u/.cargo/bin first on PATH"
            ),
            "{l}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn local_toolchains_finds_homebrew_and_rustup_dirs() {
        let td = tempfile::tempdir().unwrap();
        let brew = td.path().join("brew");
        let rustup = td.path().join(".rustup");
        let real = real_rustc();
        let brew_rustc = link(&brew, "opt/rust/bin/rustc", &real);
        let rustup_rustc = link(&rustup, "toolchains/x/bin/rustc", &real);
        // Not toolchains: another keg, and a keg or toolchain without a rustc.
        std::fs::create_dir_all(brew.join("opt/python/bin")).unwrap();
        std::fs::create_dir_all(brew.join("opt/rust-analyzer/bin")).unwrap();
        std::fs::create_dir_all(rustup.join("toolchains/empty")).unwrap();

        let list = local_toolchains_in(std::slice::from_ref(&brew), &rustup);
        let rustcs: Vec<&PathBuf> = list.iter().map(|(_, p)| p).collect();
        assert_eq!(rustcs, [&brew_rustc, &rustup_rustc], "{list:?}");
        let id = crate::toolchain::toolchain_id(&real).unwrap();
        assert_eq!(list[0].0.id, id);
        assert_eq!(list[1].0.id, id);
        assert_eq!(
            list[1].0.origin,
            crate::toolchain::ToolchainOrigin::Rustup {
                toolchain: "x".into()
            }
        );

        let tcs = ToolchainCache::new();
        let fp = ToolchainCache::new()
            .get(
                std::slice::from_ref(&real),
                &[("HOME".into(), home().display().to_string())],
                &home(),
            )
            .unwrap()
            .fingerprint;
        assert_eq!(
            find_in(&list, &tcs, &fp, &id).as_ref(),
            Some(&brew_rustc),
            "the first match"
        );
        let other = ToolchainId {
            release: "0.0.1".into(),
            ..id.clone()
        };
        assert_eq!(
            find_in(&list, &tcs, &fp, &other),
            None,
            "identity must match"
        );
        assert_eq!(
            find_in(&list, &tcs, &[0; 32], &id),
            None,
            "fingerprint must match"
        );
    }

    /// Gives `dir` mode 0755 when dropped (so the temp dir can be removed after a failure).
    struct Unlock(PathBuf);

    #[cfg(unix)]
    impl Drop for Unlock {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
        }
    }

    /// A candidate with another identity is never fingerprinted.
    #[cfg(unix)]
    #[test]
    fn find_toolchain_fingerprints_only_matching_ids() {
        let td = tempfile::tempdir().unwrap();
        let brew = td.path().join("brew");
        let rustup = td.path().join(".rustup");
        let real = real_rustc();
        let real_id = crate::toolchain::toolchain_id(&real).unwrap();
        // Listed first: a script answering `-vV` with another release, logging each call.
        let keg = brew.join("opt/rust");
        let script = keg.join("bin/rustc");
        let log = td.path().join("calls");
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{log}'\n\
                 if [ \"$1\" = -vV ]; then\n\
                 printf 'rustc 0.0.1\\nbinary: rustc\\ncommit-hash: {commit}\\nhost: {host}\\n\
                 release: 0.0.1\\n'\n\
                 else\n echo '{keg}'\nfi\n",
                log = log.display(),
                commit = real_id.commit,
                host = real_id.host,
                keg = keg.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Fingerprinting it would fail: its rustlib is unreadable.
        let rustlib = keg.join("lib/rustlib");
        std::fs::create_dir_all(rustlib.join(&real_id.host).join("lib")).unwrap();
        std::fs::set_permissions(&rustlib, std::fs::Permissions::from_mode(0o000)).unwrap();
        let unlock = Unlock(rustlib.clone());
        let rustup_rustc = link(&rustup, "toolchains/x/bin/rustc", &real);

        let list = local_toolchains_in(std::slice::from_ref(&brew), &rustup);
        let rustcs: Vec<&PathBuf> = list.iter().map(|(_, p)| p).collect();
        assert_eq!(rustcs, [&script, &rustup_rustc], "{list:?}");
        assert_eq!(list[0].0.id.release, "0.0.1");

        let env = [("HOME".to_string(), home().display().to_string())];
        let fp = ToolchainCache::new()
            .get(std::slice::from_ref(&real), &env, &home())
            .unwrap()
            .fingerprint;
        let found = find_in(&list, &ToolchainCache::new(), &fp, &real_id);
        let calls = std::fs::read_to_string(&log).unwrap_or_default();
        // The script would fail to fingerprint (so success proves it was skipped) ...
        let direct = ToolchainCache::new().get(std::slice::from_ref(&script), &env, &home());
        drop(unlock);
        assert_eq!(found, Some(rustup_rustc));
        // ... and it was only ever asked for `-vV`.
        assert_eq!(calls, "-vV\n");
        assert!(direct.is_err(), "{direct:?}");
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    /// `name` with this host's triple.
    fn full(name: &str) -> String {
        format!("{name}-{}", triple())
    }

    fn rustup_facts(toolchains: &[&str], default: Option<&str>) -> MachineFacts {
        MachineFacts {
            rustup: Some("/h/.cargo/bin/rustup".into()),
            proxy_dir: Some("/h/.cargo/bin".into()),
            toolchains: toolchains.iter().map(|t| t.to_string()).collect(),
            default: default.map(str::to_string),
            ..MachineFacts::default()
        }
    }

    /// Every row of the `rustup_actions` table, in both modes.
    /// A two-part pin (`1.92`) is every `1.92.x`: a peer defaulting to `1.92.1`
    /// is asked about, not refused as newer; `1.93.0` still is.
    #[cfg(unix)]
    #[test]
    fn two_part_pin_compares_on_its_parts() {
        assert_eq!(cmp_release("1.92.1", "1.92"), Some(Ordering::Equal));
        assert_eq!(cmp_release("1.93.0", "1.92"), Some(Ordering::Greater));
        assert_eq!(cmp_release("1.91.9", "1.92"), Some(Ordering::Less));
        assert_eq!(cmp_release("1.92", "1.92.1"), Some(Ordering::Less));
        let peer = |release: &str| MachineFacts {
            rustup: Some("/home/alice/.cargo/bin/rustup".into()),
            toolchains: vec!["1.92".into()],
            default: Some(release.into()),
            default_release: Some(release.into()),
            ..MachineFacts::default()
        };
        let acts = |release: &str| {
            rustup_actions(
                "1.92",
                None,
                &peer(release),
                "build-box",
                false,
                Mode::Interactive,
            )
        };
        assert!(
            matches!(acts("1.92.1").as_slice(), [ToolchainAction::Ask(..)]),
            "{:?}",
            acts("1.92.1")
        );
        assert!(
            matches!(acts("1.93.0").as_slice(), [ToolchainAction::Refuse(_)]),
            "{:?}",
            acts("1.93.0")
        );
    }

    #[cfg(unix)]
    #[test]
    fn rustup_actions_table() {
        use ToolchainAction::{Ask, Refuse, Run};
        let both = |want: &str, f: &MachineFacts, local: bool| {
            (
                rustup_actions(want, None, f, "build-box", local, Mode::Interactive),
                rustup_actions(want, None, f, "build-box", local, Mode::Daemon),
            )
        };
        // The daemon runs the install; setup asks first.
        let install = Run(s(&[
            "rustup",
            "toolchain",
            "install",
            "1.92.0",
            "--profile",
            "minimal",
            "--component",
            "clippy,rustfmt",
        ]));
        let ask_install = Ask(
            install_argv("1.92.0", None),
            "install rust 1.92.0 on build-box with rustup, side by side?".into(),
        );

        // No rustup, brew present.
        let brew_only = MachineFacts {
            brew: true,
            ..MachineFacts::default()
        };
        let (i, d) = both("1.92.0", &brew_only, false);
        assert_eq!(
            i,
            [Ask(
                s(&["brew", "install", "rustup"]),
                "install rustup on build-box with Homebrew?".into()
            )]
        );
        assert_eq!(
            d,
            [Refuse(
                "build-box has no rustup: install it there (brew install rustup)".into()
            )]
        );

        // No rustup, no brew.
        let (i, d) = both("1.92.0", &MachineFacts::default(), false);
        let fix =
            Refuse("install rustup on build-box (https://rustup.rs), then rerun mmrc setup".into());
        assert_eq!(i, std::slice::from_ref(&fix));
        assert_eq!(d, [fix]);

        // An unpinned beta or nightly.
        for want in ["beta", "nightly"] {
            let (i, d) = both(want, &rustup_facts(&[], None), false);
            let fix = "pin the toolchain (rust-toolchain.toml) to sync it".to_string();
            assert_eq!(i, [Refuse(fix.clone())]);
            assert_eq!(d, [Refuse(fix)]);
        }

        // Not installed: a side-by-side install, in both modes (with no default, the daemon
        // still never sets one).
        let (i, d) = both("1.92.0", &rustup_facts(&[], None), false);
        assert_eq!(
            i,
            [
                ask_install.clone(),
                Ask(
                    s(&["rustup", "default", "1.92.0"]),
                    "make 1.92.0 the default rust on build-box (now: none)?".into()
                )
            ]
        );
        assert_eq!(d, std::slice::from_ref(&install));
        // This machine's default is stable at the wanted release: nothing to install or switch;
        // a peer still gets the release by name.
        let stable_at = |release: &str| MachineFacts {
            default_release: Some(release.to_string()),
            ..rustup_facts(&[&full("stable")], Some(&full("stable")))
        };
        assert_eq!(both("1.92.0", &stable_at("1.92.0"), true), (vec![], vec![]));
        assert_eq!(
            both("1.92.0", &stable_at("1.92.0"), false).1,
            std::slice::from_ref(&install)
        );
        assert!(matches!(
            both("1.92.0", &stable_at("1.91.1"), true).0.as_slice(),
            [Ask(..), Ask(..)]
        ));
        // Installed, with or without the host suffix: no install.
        for name in ["1.92.0".to_string(), full("1.92.0")] {
            let f = rustup_facts(&[&full("stable"), &name], Some(&name));
            assert_eq!(both("1.92.0", &f, false), (vec![], vec![]), "{name}");
        }

        // The default differs: asked locally, and on a peer with none or an older one.
        let installed = full("1.92.0");
        let older = full("1.91.1");
        for (default, local) in [(Some(older.as_str()), false), (None, false)] {
            let f = rustup_facts(&[&installed], default);
            let (i, d) = both("1.92.0", &f, local);
            assert_eq!(
                i,
                [Ask(
                    s(&["rustup", "default", "1.92.0"]),
                    format!(
                        "make 1.92.0 the default rust on build-box (now: {})?",
                        default.unwrap_or("none")
                    )
                )]
            );
            assert_eq!(d, []);
        }
        let newer = full("1.93.0");
        let f = rustup_facts(&[&installed, &newer], Some(&newer));
        let (i, d) = both("1.92.0", &f, true);
        assert_eq!(
            i,
            [Ask(
                s(&["rustup", "default", "1.92.0"]),
                format!("make 1.92.0 the default rust on build-box (now: {newer})?")
            )],
            "this machine is the reference: its default is asked, never refused"
        );
        assert_eq!(d, []);

        // A peer whose default is newer: never downgraded, but the side-by-side install still
        // happens.
        let f = rustup_facts(&[&newer], Some(&newer));
        let (i, d) = both("1.92.0", &f, false);
        let newer_fix = Refuse(
            "build-box defaults to newer rust 1.93.0. Upgrade here: rustup toolchain install \
             1.93.0 && rustup default 1.93.0"
                .into(),
        );
        assert_eq!(i, [ask_install.clone(), newer_fix.clone()]);
        assert_eq!(d, std::slice::from_ref(&install));

        // A channel-named default compares by its rustc's version: newer is
        // never downgraded, older is asked about with its version shown, unknown is refused.
        let stable = full("stable");
        let channel = |release: Option<&str>| MachineFacts {
            default_release: release.map(str::to_string),
            ..rustup_facts(&[&stable, &installed], Some(&stable))
        };
        let (i, d) = both("1.92.0", &channel(Some("1.93.0")), false);
        assert_eq!(i, [newer_fix]);
        assert_eq!(d, []);
        let (i, _) = both("1.92.0", &channel(Some("1.91.0")), false);
        assert_eq!(
            i,
            [Ask(
                s(&["rustup", "default", "1.92.0"]),
                format!("make 1.92.0 the default rust on build-box (now: {stable}, rust 1.91.0)?")
            )]
        );
        let (i, _) = both("1.92.0", &channel(None), false);
        assert_eq!(
            i,
            [Refuse(format!(
                "build-box defaults to {stable}, whose version setup cannot read: if it is older \
                 than 1.92.0, run rustup default 1.92.0 on build-box"
            ))]
        );
        // This machine: asked, whatever the version.
        let (i, _) = both("1.92.0", &channel(None), true);
        assert!(matches!(i.as_slice(), [Ask(..)]), "{i:?}");

        // A nightly or beta default compares by its numeric release: newer is
        // refused (with `--yes` too: setup never asks), older or the same release is asked.
        for name in ["nightly", "beta"] {
            let tc = full(name);
            let pre = |release: &str| MachineFacts {
                default_release: Some(release.to_string()),
                ..rustup_facts(&[&tc, &installed], Some(&tc))
            };
            for release in [format!("1.95.0-{name}"), format!("1.95.0-{name}.3")] {
                let (i, d) = both("1.92.0", &pre(&release), false);
                assert_eq!(
                    i,
                    [Refuse(format!(
                        "build-box defaults to newer rust {release} ({tc}). Setup never downgrades \
                         it: move this machine to it, or run rustup default 1.92.0 on build-box"
                    ))],
                    "{release}"
                );
                assert_eq!(d, []);
            }
            for release in [format!("1.91.0-{name}"), format!("1.92.0-{name}")] {
                let (i, _) = both("1.92.0", &pre(&release), false);
                assert_eq!(
                    i,
                    [Ask(
                        s(&["rustup", "default", "1.92.0"]),
                        format!(
                            "make 1.92.0 the default rust on build-box (now: {tc}, rust {release})?"
                        )
                    )],
                    "{release}"
                );
            }
            // A release that doesn't compare (a pinned nightly wanted): refused.
            let (i, _) = both("nightly-2026-03-01", &pre("1.95.0-nightly"), false);
            assert!(
                matches!(i.as_slice(), [Ask(..), Refuse(r)] if r.contains("cannot compare")),
                "{i:?}"
            );
        }
    }

    /// A peer's toolchain is installed with this machine's components, and one installed
    /// without some of them gets them added (asked in setup, run by the daemon's sync); one with
    /// more of them that change the fingerprint is named with the fix on either side.
    #[cfg(unix)]
    #[test]
    fn rustup_actions_match_components() {
        use ToolchainAction::{Ask, Refuse, Run};
        let need = s(&["clippy-preview", "rust-src"]);
        let act = |f: &MachineFacts, mode| {
            rustup_actions("1.92.0", Some(&need), f, "build-box", false, mode)
        };
        let install = s(&[
            "rustup",
            "toolchain",
            "install",
            "1.92.0",
            "--profile",
            "minimal",
            "--component",
            "clippy-preview,rust-src",
        ]);
        assert_eq!(install_argv("1.92.0", Some(&need)), install);
        let other = ["aarch64-apple-darwin", "x86_64-apple-darwin"]
            .into_iter()
            .find(|t| *t != triple())
            .unwrap();
        let emulated = install_argv(&format!("1.92.0-{other}"), Some(&[]));
        assert!(
            emulated.contains(&"--force-non-host".to_string()),
            "{emulated:?}"
        );
        let own = install_argv(&format!("1.92.0-{}", triple()), Some(&[]));
        assert!(!own.contains(&"--force-non-host".to_string()), "{own:?}");
        assert_eq!(
            install_argv("1.92.0", Some(&[])),
            s(&[
                "rustup",
                "toolchain",
                "install",
                "1.92.0",
                "--profile",
                "minimal"
            ])
        );
        let absent = rustup_facts(&[], Some(&full("1.92.0")));
        assert_eq!(act(&absent, Mode::Daemon), [Run(install.clone())]);
        assert!(matches!(act(&absent, Mode::Interactive).as_slice(), [Ask(a, _)] if *a == install));

        let mut f = rustup_facts(&[&full("1.92.0")], Some(&full("1.92.0")));
        f.components = Some(s(&["clippy-preview", "rustfmt-preview"]));
        assert_eq!(
            act(&f, Mode::Interactive),
            [Ask(
                s(&[
                    "rustup",
                    "component",
                    "add",
                    "--toolchain",
                    "1.92.0",
                    "rust-src"
                ]),
                "add rust-src to rust 1.92.0 on build-box, as this machine's has (its \
                 fingerprint cannot match without)?"
                    .into()
            )]
        );
        assert_eq!(
            act(&f, Mode::Daemon),
            [Run(s(&[
                "rustup",
                "component",
                "add",
                "--toolchain",
                "1.92.0",
                "rust-src"
            ]))]
        );
        // All there, extras that leave the fingerprint alone too, or unknown: nothing.
        f.components = Some(s(&[
            "clippy-preview",
            "llvm-tools-preview",
            "rust-analyzer",
            "rust-src",
            "rustfmt-preview",
        ]));
        assert_eq!(act(&f, Mode::Interactive), []);
        assert_eq!(act(&f, Mode::Daemon), []);
        f.components = None;
        assert_eq!(act(&f, Mode::Daemon), []);
        // Extras that change it are named in both modes, with the fix on either side, and
        // never removed; one missing as well is added first.
        f.components = Some(s(&[
            "clippy-preview",
            "llvm-tools-preview",
            "rust-mingw",
            "rustc-dev",
        ]));
        let extra = Refuse(
            "rust 1.92.0 on build-box has rust-mingw, rustc-dev, which this machine's lacks \
             (their fingerprints cannot match): add them here (rustup component add \
             --toolchain 1.92.0 rust-mingw rustc-dev) or remove them on build-box (rustup \
             component remove --toolchain 1.92.0 rust-mingw rustc-dev)"
                .into(),
        );
        let add_src = s(&[
            "rustup",
            "component",
            "add",
            "--toolchain",
            "1.92.0",
            "rust-src",
        ]);
        assert_eq!(act(&f, Mode::Daemon), [Run(add_src.clone()), extra.clone()]);
        assert!(matches!(
            act(&f, Mode::Interactive).as_slice(),
            [Ask(a, _), e] if *a == add_src && *e == extra
        ));
        f.components = Some(s(&["clippy-preview", "rust-src", "rustc-dev"]));
        assert_eq!(
            act(&f, Mode::Daemon),
            [Refuse(
                "rust 1.92.0 on build-box has rustc-dev, which this machine's lacks (their \
                 fingerprints cannot match): add it here (rustup component add --toolchain \
                 1.92.0 rustc-dev) or remove it on build-box (rustup component remove \
                 --toolchain 1.92.0 rustc-dev)"
                    .into()
            )]
        );

        // A planned add counts as done in a dry run.
        let mut g = parse_gathered("@@home\n/u\n");
        g.facts = rustup_facts(&[&full("1.92.0")], None);
        g.facts.components = Some(vec![]);
        assert!(simulate(
            &mut g,
            &s(&[
                "rustup",
                "component",
                "add",
                "--toolchain",
                "1.92.0",
                "rust-src"
            ])
        ));
        assert_eq!(g.facts.components, Some(s(&["rust-src"])));
        assert!(simulate(&mut g, &install));
        assert_eq!(g.facts.components, Some(need.clone()));
    }

    /// An rc file that sets PATH is named (the login-shell check can't see it).
    #[cfg(unix)]
    #[test]
    fn rc_file_setting_path_is_named() {
        let home = Path::new("/home/alice");
        let proxy = Path::new("/home/alice/.cargo/bin/rustc");
        assert_eq!(rc_file("/bin/zsh", home), Some(home.join(".zshrc")));
        assert_eq!(rc_file("/usr/bin/bash", home), Some(home.join(".bashrc")));
        assert_eq!(rc_file("/usr/bin/fish", home), None);
        let rc = home.join(".zshrc");
        let note = rc_path_note(&rc, Some("eval \"$(brew shellenv)\"\n"), proxy).unwrap();
        assert!(note.contains("/home/alice/.zshrc also sets PATH"), "{note}");
        assert!(rc_path_note(&rc, Some("export PATH=/x:$PATH\n"), proxy).is_some());
        assert_eq!(
            rc_path_note(&rc, Some("# PATH=x\nalias l=ls\n"), proxy),
            None
        );
        assert_eq!(rc_path_note(&rc, None, proxy), None);
    }

    /// A binary under a cargo target dir (by its `CACHEDIR.TAG`, or a `target`
    /// component) is a build output; an installed one is not.
    #[cfg(unix)]
    #[test]
    fn build_output_is_recognised() {
        let td = tempfile::tempdir().unwrap();
        let custom = td.path().join("builds/debug");
        std::fs::create_dir_all(&custom).unwrap();
        std::fs::write(td.path().join("builds/CACHEDIR.TAG"), "Signature: x\n").unwrap();
        std::fs::write(custom.join("mmrc"), "").unwrap();
        assert_eq!(
            build_output_dir(&custom.join("mmrc")),
            Some(td.path().join("builds").canonicalize().unwrap())
        );
        let named = td.path().join("repo/target/release/mmrc");
        assert!(build_output_dir(&named).is_some_and(|d| d.ends_with("repo/target")));
        let installed = td.path().join("home/.cargo/bin");
        std::fs::create_dir_all(&installed).unwrap();
        std::fs::write(installed.join("mmrc"), "").unwrap();
        assert_eq!(build_output_dir(&installed.join("mmrc")), None);
    }

    #[cfg(unix)]
    #[test]
    fn path_fix_by_shell() {
        let path_fix = |shell: &str, home: &Path, proxy: &Path, profile: Option<&str>| {
            path_fix_with(shell, home, proxy, profile, &|p| p.exists(), &|_| None)
        };
        let home = Path::new("/u");
        let proxy = Path::new("/u/.cargo/bin");
        let line = "export PATH=\"/u/.cargo/bin:$PATH\"  # mmrc setup: rustup's proxies \
                    before Homebrew's rustc";
        for (shell, file) in [
            ("/bin/zsh", "/u/.zprofile"),
            ("/opt/homebrew/bin/bash", "/u/.bash_profile"),
            ("/bin/sh", "/u/.profile"),
        ] {
            assert_eq!(
                path_fix(shell, home, proxy, Some("export X=1\n")),
                PathFix::Append {
                    file: file.into(),
                    line: line.to_string()
                },
                "{shell}"
            );
            assert_eq!(
                path_fix(shell, home, proxy, None),
                PathFix::Append {
                    file: file.into(),
                    line: line.to_string()
                },
                "{shell}: no profile yet"
            );
        }
        // bash: the login file bash reads.
        for (present, file) in [
            (&[".bash_login", ".profile"][..], "/u/.bash_login"),
            (&[".profile"][..], "/u/.profile"),
            (&[".bash_profile", ".profile"][..], "/u/.bash_profile"),
            (&[][..], "/u/.bash_profile"),
        ] {
            let exists = |p: &Path| present.iter().any(|f| home.join(f) == p);
            assert_eq!(
                path_fix_with("/bin/bash", home, proxy, None, &exists, &|_| None),
                PathFix::Append {
                    file: file.into(),
                    line: line.to_string()
                },
                "{present:?}"
            );
        }
        assert_eq!(
            path_fix("/opt/homebrew/bin/fish", home, proxy, None),
            PathFix::Manual(line.to_string())
        );
        let profile = format!("export A=1\n{line}\n");
        assert_eq!(
            path_fix("/bin/zsh", home, proxy, Some(&profile)),
            PathFix::Present
        );
        // zsh with `ZDOTDIR` (absolute) reads its profile there.
        let zdotdir = |k: &str| (k == "ZDOTDIR").then(|| OsString::from("/u/.config/zsh"));
        assert_eq!(
            path_fix_with("/bin/zsh", home, proxy, None, &|_| false, &zdotdir),
            PathFix::Append {
                file: "/u/.config/zsh/.zprofile".into(),
                line: line.to_string()
            }
        );
        let relative = |k: &str| (k == "ZDOTDIR").then(|| OsString::from("zsh"));
        assert_eq!(
            path_fix_with("/bin/zsh", home, proxy, None, &|_| false, &relative),
            PathFix::Append {
                file: "/u/.zprofile".into(),
                line: line.to_string()
            }
        );
        // Quoting: a proxy dir with shell specials stays one literal word.
        assert_eq!(
            path_line(Path::new("/a \"b\"/$c")),
            "export PATH=\"/a \\\"b\\\"/\\$c:$PATH\"  # mmrc setup: rustup's proxies before \
             Homebrew's rustc"
        );
    }

    /// Uninstall takes out exactly what setup added: the agent pointer (with the blank
    /// line before it) and the marked PATH line; an edited pointer and other lines stay.
    #[cfg(unix)]
    #[test]
    fn uninstall_undoes_pointer_and_path_line() {
        for mine in ["", "# rules\n", "# rules", "# rules\n\n"] {
            let joined = agent_pointer_joint(mine);
            let added = format!("{mine}{joined}{AGENT_POINTER}");
            assert_eq!(
                without_agent_pointer(&added, Some(joined)).as_deref(),
                Some(mine)
            );
            // Without a record, the blank line that ends the file may be either's.
            let back = without_agent_pointer(&added, None).unwrap();
            assert_eq!(back.trim_end(), mine.trim_end(), "{mine:?}");
        }
        let later = format!("# rules\n\n{AGENT_POINTER}# later\n");
        assert_eq!(
            without_agent_pointer(&later, None).as_deref(),
            Some("# rules\n# later\n")
        );
        let edited = AGENT_POINTER.replace("shared compile cache", "cache");
        assert_eq!(without_agent_pointer(&edited, None), None);
        // An earlier pointer is replaced in place, the rest of the file kept.
        let old = "## mmrc\nRun `mmrc agents` once.\n";
        let updated = |t: &str| with_pointer_updated(t).map(|(u, _)| u);
        assert_eq!(
            updated(&format!("# rules\n\n{old}\n# later\nx\n")),
            Some(format!("# rules\n\n{AGENT_POINTER}\n# later\nx\n"))
        );
        assert_eq!(
            updated(&format!("# rules\n\n{old}")),
            Some(format!("# rules\n\n{AGENT_POINTER}"))
        );
        // Only the pointer's own lines go: what follows it, even with no blank line, stays.
        for mine in ["- tabs\n", "* tabs\n", "1. tabs\n", "\nnote\n", "## next\n"] {
            assert_eq!(
                with_pointer_updated(&format!("{old}{mine}")),
                Some((format!("{AGENT_POINTER}{mine}"), old.to_string())),
                "{mine:?}"
            );
        }
        assert_eq!(with_pointer_updated(&later), None, "current already");
        assert_eq!(with_pointer_updated("## mmrc\nsomething else\n"), None);
        let line = path_line(Path::new("/home/alice/.cargo/bin"));
        let profile = format!("export A=1\n{line}\n# export PATH=x {PATH_MARK} no\nexport B=2");
        let (rest, removed) = without_path_lines(&profile).unwrap();
        assert_eq!(removed, [line]);
        assert_eq!(
            rest,
            format!("export A=1\n# export PATH=x {PATH_MARK} no\nexport B=2")
        );
        assert_eq!(without_path_lines("export A=1\n"), None);
    }

    /// A target is added to the toolchain by the name rustup has for it: naming the release of
    /// an unpinned `stable` would install a second toolchain.
    #[cfg(unix)]
    #[test]
    fn a_target_goes_to_the_installed_toolchain() {
        let stable = Path::new("/u/.rustup/toolchains/stable-x86_64-unknown-linux-gnu");
        assert_eq!(
            installed_name(stable),
            Some("stable-x86_64-unknown-linux-gnu")
        );
        assert_eq!(installed_name(Path::new("/usr/local/rust")), None);
    }

    /// Each pointer an earlier version wrote is setup's to bring up to date; the same lines
    /// edited, and the current pointer, are not.
    #[cfg(unix)]
    #[test]
    fn earlier_pointers_are_known_exactly() {
        const FIRST: &str = "## mmrc\nRust builds on this machine go through mmrc, a shared \
            compile cache; `mmrc:` lines in cargo output say what a build waits on and what to \
            do.\n";
        const SECOND: &str = "## mmrc\nRust builds on this machine go through mmrc, a shared \
            compile cache; `mmrc:` lines in cargo's output say what a build waits on and what to \
            do (usually nothing).\nBefore building, run `mmrc agents` once per session: the \
            guide to checking setup, building, where outputs go, planning builds, the rules \
            (don't cancel waiting builds, don't `cargo clean` around it) and troubleshooting. \
            `mmrc status --here` checks a build.\n";
        const ONCE: &str = "Run `mmrc agents` once for the rules (don't cancel waiting builds \
            or `cargo clean` around it), and `mmrc status --here` to check a build.\n";
        const SHELL: &str = "A shell that hasn't put `~/.mmrc/bin` on PATH runs it as \
            `~/.mmrc/bin/mmrc`.\n";
        const GUIDE: &str = "Run `mmrc agents` once: the guide to checking setup, building, \
            planning builds, the rules (don't cancel waiting builds or `cargo clean` around it) \
            and troubleshooting; `mmrc status --here` checks a build.\n";
        const NEVER: &str = "Never clear `RUSTC_WRAPPER` or set `RUSTC` for cargo: that runs \
            rustc outside mmrc, unlimited and uncached. To bypass mmrc on purpose, set \
            `MMRC_DISABLE=1`, the one way to do it.\n";
        const PATH: &str = "If `mmrc` is not on PATH, run `~/.mmrc/bin/mmrc`, or the path \
            `build.rustc-wrapper` names in `~/.cargo/config.toml`.\n";
        const PATH2: &str = "If `mmrc` is not on PATH, run the path `build.rustc-wrapper` \
            names in `~/.cargo/config.toml` (`~/.mmrc/bin/mmrc` on macOS and Linux).\n";
        const DEV: &str = "Debug builds, checks and tests compile in mmrc's fast mode (`mmrc dev` \
            shows it): set no `opt-level`, threads or \
            nightly for speed in a project; a crate too slow in tests gets its level \
            in `[profile.dev.package.<crate>]`. Release builds are as the project has them.\n";
        let texts = [
            format!("{FIRST}{ONCE}"),
            format!("{FIRST}{ONCE}{SHELL}"),
            format!("{FIRST}{GUIDE}{SHELL}"),
            format!("{SECOND}{PATH}"),
            format!("{SECOND}{NEVER}{PATH}"),
            format!("{SECOND}{NEVER}{PATH2}"),
            format!("{SECOND}{NEVER}{DEV}{PATH2}"),
        ];
        let digests: Vec<String> = texts.iter().map(|t| pointer_digest(t)).collect();
        assert_eq!(digests, EARLIER_POINTERS);
        for t in &texts {
            assert!(earlier_pointer(t.trim_end()), "ends the file: {t}");
            assert!(!earlier_pointer(&format!("{t}And ask me first.\n")));
            assert!(!earlier_pointer(&t.replace("shared ", "")));
        }
        assert!(!earlier_pointer(AGENT_POINTER));
        assert_eq!(
            pointer_digest(AGENT_POINTER),
            "7c18cdad414dc28f",
            "the pointer changed: add this digest to EARLIER_POINTERS, then put the new one here"
        );
    }

    /// A build made exactly at an annotated release tag names its commit, so
    /// `setup --source` can archive it. Runs `git describe` with build.rs's own arguments.
    #[cfg(unix)]
    #[test]
    fn build_at_a_release_tag_names_its_commit() {
        let build_rs = include_str!("../../build.rs");
        let line = build_rs
            .lines()
            .find(|l| l.contains(r#"&["describe""#))
            .expect("build.rs runs git describe");
        let inner = &line[line.find("&[").unwrap() + 2..line.rfind(']').unwrap()];
        let describe: Vec<&str> = inner
            .split(',')
            .map(|a| a.trim().trim_matches('"'))
            .collect();
        let td = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = crate::test_util::without_git_env(&mut Command::new("git"))
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
                .args(args)
                .current_dir(td.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q"]);
        std::fs::write(td.path().join("f"), "x").unwrap();
        git(&["add", "f"]);
        git(&["commit", "-q", "-m", "release"]);
        git(&["tag", "-a", "v1.0.1", "-m", "v1.0.1"]);
        let build = git(&describe);
        let head = git(&["rev-parse", "HEAD"]);
        let commit = build_commit(&build).unwrap_or_else(|| panic!("no commit in {build:?}"));
        assert!(
            head.starts_with(commit),
            "{build:?} names {commit}, not {head}"
        );
    }

    /// The janitor question says all that a yes allows: with `tidy` on (the
    /// default), target dirs whose checkout is gone, and any long idle, go with no disk
    /// pressure, at the configured ages; with `tidy` off, only on a low disk.
    #[test]
    fn janitor_question_says_what_a_yes_allows() {
        let q = janitor_question(&Config::default());
        for want in [
            "when a disk runs low",
            "idle 3 days",
            "checkout is gone",
            "idle 1 day",
            "idle 30 days",
            "never one in use",
        ] {
            assert!(q.contains(want), "{want:?}: {q}");
        }
        let q = janitor_question(&Config {
            gone_idle_days: Some(2),
            stale_idle_days: Some(60),
            ..Config::default()
        });
        assert!(
            q.contains("idle 2 days") && q.contains("idle 60 days"),
            "{q}"
        );
        let q = janitor_question(&Config {
            tidy: Some(false),
            ..Config::default()
        });
        assert!(q.contains("when a disk runs low"), "{q}");
        assert!(
            !q.contains("checkout is gone") && !q.contains("30 days"),
            "{q}"
        );
    }

    /// [`GATHER`] run here with only `HOME`, `SHELL` and `PATH` set: its facts.
    fn gather_with(home: &Path, shell: &Path, path: &str) -> Gathered {
        let out = Command::new("/bin/sh")
            .args(["-c", GATHER, "mmrc-setup", "paths", &triple()])
            .env_clear()
            .env("HOME", home)
            .env("SHELL", shell)
            .env("PATH", path)
            .current_dir("/")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        parse_gathered(&String::from_utf8_lossy(&out.stdout))
    }

    /// A csh-family login shell, which refuses `-lc` (tcsh takes `-l` only as
    /// its sole flag), still has its login PATH read: its rustc is found. A shell that can't be
    /// run as a login shell at all is said to be, and the PATH setup was started with is used.
    #[cfg(unix)]
    #[test]
    fn gather_reads_a_csh_login_path() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        let bin = td.path().join("cargo-bin");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let script = |p: &Path, body: &str| {
            std::fs::write(p, body).unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        script(&bin.join("rustc"), "#!/bin/sh\n");
        // Like tcsh: `-l` alone reads the login file, then commands from stdin; anything else
        // with `-l` is an unknown option. Its commands are kept to what csh also runs.
        std::fs::write(
            home.join(".login"),
            format!("PATH={}:$PATH\n", bin.display()),
        )
        .unwrap();
        let tcsh = td.path().join("shells/tcsh");
        std::fs::create_dir_all(tcsh.parent().unwrap()).unwrap();
        script(
            &tcsh,
            "#!/bin/sh\nif [ \"$1\" = -l ] && [ $# = 1 ]; then . \"$HOME/.login\"; export PATH; \
             exec /bin/sh; fi\necho \"Unknown option: \\`$1'\" >&2\nexit 1\n",
        );
        let g = gather_with(&home, &tcsh, "/usr/bin:/bin");
        assert_eq!(g.facts.login_rustc, Some(bin.join("rustc")), "{g:?}");
        assert!(!g.login_unread, "{g:?}");
        let login_path = format!("{}:/usr/bin:/bin", bin.display());
        assert_eq!(g.login_path.as_deref(), Some(login_path.as_str()));
        assert_eq!(login_vars(&g)[0], ("PATH".to_string(), login_path.clone()));

        // No `$SHELL` (a daemon's environment): the login shell passed in is read. Run by a
        // `sh` that leaves `SHELL` unset (bash as `sh` sets it from the password database).
        if let Some(dash) = ["/bin/dash", "/usr/bin/dash"]
            .into_iter()
            .find(|p| Path::new(p).is_file())
        {
            let out = Command::new(dash)
                .args(["-c", GATHER, "mmrc-setup", "paths", &triple()])
                .arg(&tcsh)
                .env_clear()
                .env("HOME", &home)
                .env("PATH", "/usr/bin:/bin")
                .current_dir("/")
                .output()
                .unwrap();
            let g = parse_gathered(&String::from_utf8_lossy(&out.stdout));
            assert!(!g.login_unread, "{g:?}");
            assert_eq!(g.facts.shell, Some(tcsh.display().to_string()), "{g:?}");
            assert_eq!(g.login_path.as_deref(), Some(login_path.as_str()));
        }

        // A login shell that runs nothing: unread, and the starting PATH is looked in.
        let nu = td.path().join("shells/nu");
        script(&nu, "#!/bin/sh\nexit 1\n");
        let g = gather_with(&home, &nu, &format!("{}:/usr/bin:/bin", bin.display()));
        assert!(g.login_unread, "{g:?}");
        assert_eq!(g.facts.login_rustc, Some(bin.join("rustc")), "{g:?}");
        assert_eq!(g.login_path, None, "{g:?}");
        assert_eq!(login_vars(&g), []);
        let g = gather_with(&home, &nu, "/usr/bin:/bin");
        assert!(g.login_unread, "{g:?}");
        // The system's own rustc, if it has one.
        let system = ["/usr/bin/rustc", "/bin/rustc"]
            .map(PathBuf::from)
            .into_iter()
            .find(|p| p.is_file());
        assert_eq!(g.facts.login_rustc, system, "{g:?}");
    }

    /// A login shell that did not end is run again after a while, not at once.
    #[test]
    fn a_hung_login_shell_is_run_again_later() {
        let hung = std::time::Instant::now();
        assert!(!left_alone(None, hung));
        assert!(left_alone(Some(hung), hung + HUNG_FOR / 2));
        assert!(!left_alone(Some(hung), hung + HUNG_FOR));
    }

    /// Homebrew's rustup: `rustup` alone is linked into the prefix's `bin`, next to Homebrew
    /// rust's `rustc`, and the proxies live in `opt/rustup/bin`. That `bin` is no proxy dir
    /// (its `rustc` is Homebrew's), the keg's is; rustup's own `~/.cargo/bin` (hard links) is
    /// one; a lone `rustup` with no proxies anywhere gives none.
    #[cfg(unix)]
    #[test]
    fn gather_finds_the_proxy_dir_not_rustups_link() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        let pre = td.path().join("brew");
        let exe = |p: &Path| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        std::fs::create_dir_all(&home).unwrap();
        exe(&pre.join("Cellar/rust/1.0/bin/rustc"));
        exe(&pre.join("Cellar/rustup/1.0/bin/rustc"));
        exe(&pre.join("Cellar/rustup/1.0/bin/rustup"));
        exe(&pre.join("bin/brew"));
        let link = |to: &str, at: &str| crate::sys::fs::symlink(to, pre.join(at)).unwrap();
        link("../Cellar/rust/1.0/bin/rustc", "bin/rustc");
        link("../Cellar/rustup/1.0/bin/rustup", "bin/rustup");
        std::fs::create_dir_all(pre.join("opt")).unwrap();
        link("../Cellar/rustup/1.0", "opt/rustup");
        // A login shell that reads no profile (a real one may put the machine's own Homebrew
        // first on PATH).
        let sh = td.path().join("shells/sh");
        exe(&sh);
        std::fs::write(
            &sh,
            "#!/bin/sh\n[ \"$1\" = -lc ] && shift\nexec /bin/sh -c \"$1\"\n",
        )
        .unwrap();
        let path = format!("{}:/usr/bin:/bin", pre.join("bin").display());
        let g = gather_with(&home, &sh, &path);
        assert_eq!(g.facts.login_rustc, Some(pre.join("bin/rustc")), "{g:?}");
        assert_eq!(g.facts.proxy_dir, Some(pre.join("opt/rustup/bin")), "{g:?}");

        // rustup's own install: the proxies are hard links of rustup in ~/.cargo/bin.
        let cb = home.join(".cargo/bin");
        exe(&cb.join("rustup"));
        std::fs::hard_link(cb.join("rustup"), cb.join("rustc")).unwrap();
        let g = gather_with(&home, &sh, &format!("{}:/usr/bin:/bin", cb.display()));
        assert_eq!(g.facts.proxy_dir, Some(cb.clone()), "{g:?}");

        // A lone rustup, no proxies: no proxy dir. (A Homebrew without rustup on PATH, so the
        // machine's own /opt/homebrew is not looked in.)
        std::fs::remove_file(cb.join("rustc")).unwrap();
        let other = td.path().join("other-brew");
        exe(&other.join("bin/brew"));
        let path = format!(
            "{}:{}:/usr/bin:/bin",
            cb.display(),
            other.join("bin").display()
        );
        let g = gather_with(&home, &sh, &path);
        assert_eq!(g.facts.proxy_dir, None, "{g:?}");
    }

    #[cfg(unix)]
    #[test]
    fn gathered_facts_parse() {
        let out = format!(
            "noise\n@@toolchains\nstable-{t} (default)\n1.92.0-{t}\n@@default\nstable-{t} \
             (default)\n@@default_release\nrustc 1.92.0 (ded5c06cf 2025-12-08)\n@@installed\n\
             rust 1.91.1 1.92.0\n@@profiles\n.profile\n@@available\n\
             {{\"formulae\":[{{\"versions\":{{\"stable\":\"1.92.0\"}}}}]}}\n@@home\n/u\n@@shell\n\
             /bin/zsh\n@@rustc\n/opt/homebrew/bin/rustc\n@@rustup\n/u/.cargo/bin/rustup\n@@proxy_dir\n\
             /u/.cargo/bin\n@@cargo\n\
             \n@@brew\n/opt/homebrew/bin/brew\n@@mmrc\n\n@@rustup_home\n\n@@brew_prefix\n\
             /opt/homebrew\n",
            t = triple()
        );
        let g = parse_gathered(&out);
        assert_eq!(
            g.facts,
            MachineFacts {
                rustup: Some("/u/.cargo/bin/rustup".into()),
                proxy_dir: Some("/u/.cargo/bin".into()),
                toolchains: vec![full("stable"), full("1.92.0")],
                default: Some(full("stable")),
                default_release: Some("1.92.0".into()),
                login_rustc: Some("/opt/homebrew/bin/rustc".into()),
                shell: Some("/bin/zsh".into()),
                brew: true,
                components: None,
            }
        );
        assert_eq!(g.home, Path::new("/u"));
        assert_eq!(g.cargo, None);
        assert_eq!(g.rustup_home(), Path::new("/u/.rustup"));
        assert_eq!(g.brew_prefix.as_deref(), Some("/opt/homebrew"));
        assert_eq!(g.profiles, [".profile"]);
        let none = parse_gathered("@@toolchains\nno installed toolchains\n@@default\n@@home\n/u\n");
        assert!(none.facts.toolchains.is_empty());
        assert_eq!(none.facts.default, None);

        assert_eq!(want_for(&full("stable"), "1.92.0"), "1.92.0");
        assert_eq!(want_for(&full("1.92.0"), "1.92.0"), "1.92.0");
        assert_eq!(
            want_for(&full("nightly-2026-01-01"), "1.94.0"),
            "nightly-2026-01-01"
        );
        assert_eq!(want_for(&full("nightly"), "1.94.0"), "nightly");
    }

    /// Another machine is asked for the nightly of the day this one's is of.
    #[test]
    fn a_nightly_is_wanted_there_by_its_day() {
        let td = tempfile::tempdir().unwrap();
        let of = |t: &str| want_there(t, "1.94.0", td.path());
        let here = format!("nightly-{}", crate::remote::server::host_triple());
        assert_eq!(of(&here), "nightly", "no manifest");
        let dir = td.path().join("lib/rustlib");
        std::fs::create_dir_all(&dir).unwrap();
        let says = |text: &str| {
            std::fs::write(dir.join("multirust-channel-manifest.toml"), text).unwrap();
        };
        says("manifest-version = \"2\"\ndate = \"2026-12-22\"\n\n[pkg.cargo]\nversion = \"1\"\n");
        assert_eq!(of(&here), "nightly-2026-12-22");
        assert_eq!(of("beta"), "beta-2026-12-22");
        assert_eq!(of("nightly-2026-01-01"), "nightly-2026-01-01");
        assert_eq!(of("stable"), "1.94.0");
        for none in ["[pkg]\ndate = \"2026-12-22\"\n", "date = \"--toolchain\"\n"] {
            says(none);
            assert_eq!(of("nightly"), "nightly", "{none}");
        }
    }

    /// A command run for its output (the daemon runs `rustup toolchain install` for a member
    /// this way, for minutes) gets only its stdio, none of the descriptors the process holds
    /// without close-on-exec.
    #[cfg(unix)]
    #[test]
    fn capture_child_gets_only_its_stdio() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        let devnull = std::fs::File::open("/dev/null").unwrap();
        let held: Vec<OwnedFd> = (0..20)
            .map(|_| {
                // SAFETY: F_DUPFD returns a new descriptor (no close-on-exec) that we own.
                let fd = unsafe { libc::fcntl(devnull.as_raw_fd(), libc::F_DUPFD, 100) };
                assert!(fd >= 100);
                unsafe { OwnedFd::from_raw_fd(fd) }
            })
            .collect();
        let out = Machine::Local
            .capture(&["sh", "-c", "exec ls /dev/fd"], "listing")
            .unwrap();
        let fds: Vec<i32> = out.split_whitespace().map(|w| w.parse().unwrap()).collect();
        assert!(fds.contains(&1), "{fds:?}");
        assert!(fds.iter().all(|&fd| fd < 100), "leaked: {fds:?}");
        drop(held);
    }

    /// A command that hangs silently is ended; one that goes on printing is not, however long it
    /// runs.
    #[cfg(unix)]
    #[test]
    fn a_silent_command_is_ended() {
        use std::time::{Duration, Instant};
        let run = |script: &str, limit| {
            let spec = Machine::Local.spec(&["sh", "-c", script]).unwrap();
            output_unless_silent(&spec, limit)
        };
        let t = Instant::now();
        let e = run("echo on; exec sleep 600", Duration::from_millis(300)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        assert!(t.elapsed() < Duration::from_secs(300), "{:?}", t.elapsed());

        let t = Instant::now();
        let out = run(
            "for i in 1 2 3 4 5 6; do echo $i; echo e$i >&2; sleep 1; done; exit 3",
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(t.elapsed() > Duration::from_secs(5));
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(out.stdout, b"1\n2\n3\n4\n5\n6\n");
        assert_eq!(out.stderr, b"e1\ne2\ne3\ne4\ne5\ne6\n");
    }

    /// A command that has ended is done, though something it started still holds its output, and
    /// even prints there.
    #[cfg(unix)]
    #[test]
    fn what_a_command_leaves_running_is_not_waited_for() {
        use std::time::{Duration, Instant};
        for left in [
            "sleep 60",
            "for i in $(seq 300); do echo more; sleep 0.2; done",
        ] {
            let script = format!("({left}) & echo out; echo err >&2; exit 3");
            let spec = Machine::Local.spec(&["sh", "-c", &script]).unwrap();
            let t = Instant::now();
            let out = output_unless_silent(&spec, Duration::from_secs(50)).unwrap();
            let took = t.elapsed();
            assert!(took < Duration::from_secs(40), "{left}: {took:?}");
            assert_eq!(out.status.code(), Some(3), "{left}");
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            assert!(text.lines().any(|l| l == "out"), "{left}: {text}");
            assert_eq!(out.stderr, b"err\n", "{left}");
        }
    }

    /// A rustup action runs the gathered rustup: through `env` with the login shell's rustup
    /// home on Unix, directly on Windows, which has no `env`.
    #[cfg(unix)]
    #[test]
    fn action_words_run_the_gathered_rustup() {
        let rustup = std::env::temp_dir().join(crate::sys::fs::exe_name("rustup"));
        let g = Gathered {
            facts: MachineFacts {
                rustup: Some(rustup.clone()),
                ..Default::default()
            },
            rustup_home: Some("/r".into()),
            ..Default::default()
        };
        let w = action_words(&g, &argv(&["rustup", "target", "add", "x"])).unwrap();
        let tail = [
            rustup.display().to_string(),
            "target".into(),
            "add".into(),
            "x".into(),
        ];
        if cfg!(windows) {
            assert_eq!(w, tail);
        } else {
            assert_eq!(w[0], "env");
            assert!(w.contains(&"RUSTUP_HOME=/r".to_string()), "{w:?}");
            assert_eq!(w[w.len() - 4..], tail);
        }
        let none = Gathered::default();
        assert!(action_words(&none, &argv(&["rustup", "default", "x"])).is_err());
    }

    /// Every run's summary is appended to `logs/setup.log`, a dry run's not.
    #[test]
    fn summary_logged_unless_dry_run() {
        let td = tempfile::tempdir().unwrap();
        let paths = Paths {
            dir: td.path().join("state"),
            socket: td.path().join("d.sock"),
            config_file: td.path().join("c.toml"),
        };
        let run = |dry_run: bool, line: &str| {
            Setup {
                args: Args {
                    dry_run,
                    ..Args::default()
                },
                paths: paths.clone(),
                input: Box::new(io::empty()),
                failed: false,
                summary: vec![line.to_string()],
                reload: false,
            }
            .print_summary()
        };
        let log = paths.dir.join("logs").join(SETUP_LOG);
        run(true, "would: install the service");
        assert!(!log.exists());
        run(false, "this machine: service: installed");
        run(false, "this machine: janitor: on");
        let text = std::fs::read_to_string(&log).unwrap();
        assert_eq!(text.matches("mmrc setup, ").count(), 2, "{text}");
        assert!(
            text.contains("\n  this machine: service: installed\n"),
            "{text}"
        );
        assert!(text.ends_with("  this machine: janitor: on\n"), "{text}");
    }

    /// Rustup's record of a toolchain's components, by the names `rustup component add`
    /// takes; only those another machine needs (not rust-src, rustfmt, the docs or other
    /// targets' std).
    #[cfg(unix)]
    #[test]
    fn components_from_rustups_record() {
        let t = triple();
        let text = format!(
            "cargo-{t}\nclippy-preview-{t}\nrust-docs-{t}\nrust-src\nrust-std-{t}\n\
             rust-std-wasm32-unknown-unknown\nrustc-{t}\nrustfmt-preview-{t}\n\
             llvm-tools-preview-{t}\nrustc-dev-{t}\n\n"
        );
        assert_eq!(
            components_of(&text),
            ["clippy-preview", "llvm-tools-preview", "rustc-dev"]
        );
        let td = tempfile::tempdir().unwrap();
        assert_eq!(wanted_components(td.path()), None);
        std::fs::create_dir_all(td.path().join("lib/rustlib")).unwrap();
        std::fs::write(td.path().join("lib/rustlib/components"), &text).unwrap();
        assert_eq!(wanted_components(td.path()), Some(components_of(&text)));
        let out = "@@toolchains\n1.92.0\n@@components\nrust-src\nrustc-x\n\n@@home\n/u\n";
        assert_eq!(parse_gathered(out).facts.components, Some(s(&["rustc-x"])));
        assert_eq!(parse_gathered("@@home\n/u\n").facts.components, None);
    }

    /// A setup on paths under `dir`, answering from `input` (`yes`: as `--yes`).
    fn setup_in(dir: &Path, yes: bool, input: &'static str) -> Setup {
        Setup {
            args: Args {
                yes,
                ..Args::default()
            },
            paths: Paths {
                dir: dir.join("state"),
                socket: dir.join("d.sock"),
                config_file: dir.join("config.toml"),
            },
            input: Box::new(io::Cursor::new(input)),
            failed: false,
            summary: Vec::new(),
            reload: false,
        }
    }

    /// Updating an earlier pointer replaces only its own lines: the user's lines below it
    /// stay, and the file as it was is backed up.
    #[test]
    fn pointer_update_keeps_the_users_lines() {
        let d = tempfile::tempdir().unwrap();
        let md = d.path().join("CLAUDE.md");
        let old = "## mmrc\nRust builds on this machine go through mmrc, a shared compile cache; \
                   `mmrc:` lines in cargo output say what a build waits on and what to do.\n\
                   Run `mmrc agents` once for the rules (don't cancel waiting builds or \
                   `cargo clean` around it), and `mmrc status --here` to check a build.\n";
        for mine in ["- prefer tabs\n- run tests\n", "\nmy own note\n"] {
            let text = format!("# rules\n\n{old}{mine}");
            std::fs::write(&md, &text).unwrap();
            setup_in(d.path(), true, "").agent_pointer_in(&md, &text, "    lines\n");
            let after = std::fs::read_to_string(&md).unwrap();
            assert!(after.contains(AGENT_POINTER), "{after}");
            assert!(after.ends_with(mine), "{mine:?}: {after}");
            assert!(!after.contains("once for the rules"), "{after}");
        }
        let backups = std::fs::read_dir(d.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("CLAUDE.md.mmrc-")
            })
            .count();
        assert_eq!(backups, 2);
    }

    /// The update replaces the file whole: one cut short leaves the user's file as it was. Seen
    /// by a second name of the old file, which a write in place would change.
    #[test]
    fn pointer_update_never_empties_the_file() {
        let d = tempfile::tempdir().unwrap();
        let (md, old) = (d.path().join("CLAUDE.md"), d.path().join("old"));
        std::fs::write(&md, "before\n").unwrap();
        std::fs::hard_link(&md, &old).unwrap();
        setup_in(d.path(), true, "").agent_pointer_update(&md, "before\n", "after\n", "x\n", "y");
        assert_eq!(std::fs::read_to_string(&md).unwrap(), "after\n");
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "before\n");
    }

    /// A config that can't be read as text (UTF-16, as `>` of Windows PowerShell writes it) is
    /// never written over.
    #[test]
    fn an_unreadable_config_is_left_as_it_is() {
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join("config.toml");
        let utf16 = b"\xff\xfec\0o\0r\0e\0s\0 \0=\0 \x004\0";
        std::fs::write(&file, utf16).unwrap();
        let mut s = setup_in(d.path(), true, "");
        s.extras();
        assert!(s.failed);
        assert_eq!(std::fs::read(&file).unwrap(), utf16);
    }

    /// The summary of a setup refused before the state dir was made: the dir its log makes is
    /// marked as mmrc's, so an uninstall may delete it.
    #[test]
    fn the_log_makes_a_state_dir_of_mmrcs() {
        let d = tempfile::tempdir().unwrap();
        let s = setup_in(d.path(), true, "");
        s.log_summary().unwrap();
        assert!(s.paths.dir.join("logs").join(SETUP_LOG).is_file());
        assert!(crate::fsutil::dir_marker_matches(
            &s.paths.dir,
            config::STATE_MARKER
        ));
    }

    /// Only root by sudo in the home dir of the user who ran it: not root itself, nor root in a
    /// container whose home dir another user owns.
    #[cfg(unix)]
    #[test]
    fn sudo_in_the_users_home_is_told_apart() {
        assert!(sudo_in_home_of(0, Some("501"), 501));
        assert!(!sudo_in_home_of(501, None, 501));
        assert!(!sudo_in_home_of(0, None, 0));
        assert!(!sudo_in_home_of(0, None, 1001));
        assert!(!sudo_in_home_of(0, Some("501"), 0), "sudo -H");
        assert!(!sudo_in_home_of(0, Some("0"), 0));
    }

    /// The janitor and encryption answers go at the top of a config that starts with a
    /// byte-order mark, and the file still parses.
    #[test]
    fn top_keys_go_after_a_bom() {
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join("config.toml");
        std::fs::write(&file, "\u{feff}# mine\ncores = 4\n").unwrap();
        setup_in(d.path(), true, "").local_janitor();
        let text = std::fs::read_to_string(&file).unwrap();
        let c: Config = toml::from_str(&text).expect("parses");
        assert_eq!(c.janitor, Some(true));
        std::fs::write(&file, "\u{feff}# mine\ncores = 4\n").unwrap();
        setup_in(d.path(), false, "y\n").local_encryption();
        let text = std::fs::read_to_string(&file).unwrap();
        let c: Config = toml::from_str(&text).expect("parses");
        assert_eq!(c.encrypt_cache, Some(true));
    }

    /// Setup's PATH line goes before the mmrc block in a file that has one, so the block
    /// still comes last; a file without the block gets it at the end.
    #[cfg(unix)]
    #[test]
    fn path_line_goes_before_the_block() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join(".zprofile");
        let line = path_line(Path::new("/u/.cargo/bin"));
        let block = crate::activation::block(false);
        std::fs::write(&f, format!("export A=1\n{block}")).unwrap();
        append_line(Machine::Local, &f, &line).unwrap();
        assert_eq!(
            std::fs::read_to_string(&f).unwrap(),
            format!("export A=1\n{line}\n{block}")
        );
        let g = d.path().join(".zshenv");
        std::fs::write(&g, "export A=1").unwrap();
        append_line(Machine::Local, &g, &line).unwrap();
        assert_eq!(
            std::fs::read_to_string(&g).unwrap(),
            format!("export A=1\n{line}\n")
        );
        // A shell that never ran has no config dir yet.
        let new = d.path().join("nushell/config.nu");
        append_line(Machine::Local, &new, &line).unwrap();
        assert_eq!(std::fs::read_to_string(&new).unwrap(), format!("{line}\n"));
    }
}
