//! The client side of a remote job: decide whether a unit may go to a peer, list what it needs
//! there ([`prepare`]), and run it over a job session ([`run`]).
//!
//! Every failure is a [`RemoteResult::Failed`] with its [`FallbackReason`]: the caller then
//! compiles locally, so no remote problem ever breaks a build. Compile errors of the unit's own
//! ([`compile_errors_only`]) are the exception: they are the result, as here.

use crate::Digest;
use crate::args::{CrateType, LibPathKind, RustcArgs};
use crate::daemon::ingest::{Unit, resolve_manifest};
use crate::daemon::stats::FallbackReason;
use crate::depinfo::DepInfo;
use crate::envutil::lookup;
use crate::hashcache::{HashCache, hex};
use crate::outputs::expected_outputs;
use crate::remote::basis::{Proof, Prover, marks_of};
use crate::remote::holds::{AHEAD_MAX, Holds};
use crate::remote::job_server::collapse;
use crate::remote::linkid::LinkIdentity;
use crate::remote::named;
use crate::remote::proto::{
    BLOB_CHUNK, CrossJob, Enc, InputFile, JobSpec, NodeId, PeerMsg, PeerReply, RMETA_MAX, Refusal,
    RemoteOutput, Wire,
};
use crate::remote::transport::{PullError, Session, pull_while, take_pushed};
use crate::remote::xfer::{self, Encoding, Policy, SendError};
use crate::store::{PendingGuard, Store};
use crate::sys::fs::PermissionsExt;
use crate::toolchain::Toolchain;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Why a unit stays local.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotEligible(pub &'static str);

impl std::fmt::Display for NotEligible {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

/// Whether `unit` (keyed with toolchain `tc`) may compile on a peer: a built-in target (no
/// target JSON, no `--sysroot`), no link with a custom `-C linker`, not incremental. Which peers: those of this machine's host with
/// its toolchain when the unit targets the host ([`targets_host`]), and those of any host
/// when [`cross_eligible`] says so.
pub fn eligible(unit: &Unit, tc: &Toolchain) -> Result<(), NotEligible> {
    let a = &unit.args;
    if a.input.is_none() || a.info_only {
        return Err(NotEligible("no crate root"));
    }
    if a.target.as_deref().is_some_and(|t| t.ends_with(".json")) {
        return Err(NotEligible("a target JSON"));
    }
    if a.argv
        .iter()
        .any(|x| x == "--sysroot" || x.starts_with("--sysroot="))
    {
        return Err(NotEligible("a --sysroot"));
    }
    // rustc runs it only to link, and leaves it out of all it writes: cargo gives it to every unit
    // of a target with one (`target.<triple>.linker`, cargo-zigbuild).
    if a.linker.is_some() && a.links_executable() {
        return Err(NotEligible("a link with a custom -C linker"));
    }
    if a.incremental {
        return Err(NotEligible("an incremental compile"));
    }
    // The peer's CPU is not this machine's, and the key names this one's.
    if crate::key::wants_native_cpu(&a.argv) {
        return Err(NotEligible("-C target-cpu=native"));
    }
    // The key holds these files' contents; a peer may have others at the same path.
    // Nor is a backend given by name (`-Zcodegen-backend=cranelift`) sent: it is a file of the
    // sysroot that the toolchain's fingerprint leaves out, so a peer that says it has this
    // toolchain may lack that component, or have another build of it, and would only say so by
    // failing once the inputs were there.
    if !crate::key::host_plugins(&a.argv).is_empty() {
        return Err(NotEligible("a codegen backend or LLVM plugin"));
    }
    // rustc writes an option's text into the crate's hash: a path the peer moved gives another.
    let named = |f: &Path| {
        let options = crate::args::flag_values(&a.argv, &["-C", "--codegen", "-Z"]);
        f.to_str()
            .is_none_or(|f| options.iter().any(|v| v.contains(f)))
    };
    if option_files(a).iter().any(|f| named(f)) {
        return Err(NotEligible("an option that names a file by its whole path"));
    }
    if a.links_executable() {
        link_args_movable(a)?;
        // `lld-link` adds them to its command line; they stay here.
        let set = |v: &&str| lookup(&unit.env, v).is_some_and(|x| !x.is_empty());
        if unit_target(unit, tc).ends_with("-uefi") && ["LINK", "_LINK_"].iter().any(set) {
            return Err(NotEligible("a link with LINK or _LINK_ set"));
        }
    }
    // Without the target's cfg a dynamic library's name can't be worked out.
    if expected_outputs(a).is_empty() {
        return Err(NotEligible("outputs that cannot be worked out"));
    }
    if dylib_on_macos_peer(a) {
        return Err(NotEligible("a dynamic library on a macOS peer"));
    }
    if too_much(a) {
        return Err(NotEligible("its inputs are over remote_max_ship_mb"));
    }
    if !only_wrapper_remaps(unit, tc) {
        return Err(NotEligible("a --remap-path-prefix of the user's"));
    }
    // The peer resolves a root's `..` lexically (its scratch dirs are real); here a
    // symlink before the `..` may lead elsewhere. Such a root stays here.
    let roots = [&unit.roots.target, &unit.roots.src];
    let roots = roots.into_iter().flatten().chain(unit.roots.spellings());
    if !roots.into_iter().all(|r| leads_lexically(r)) {
        return Err(NotEligible("a root whose .. a symlink redirects"));
    }
    if !remapped_here(&a.cwd, unit) || a.input.as_deref().is_some_and(|i| !remapped_here(i, unit)) {
        return Err(OUTSIDE);
    }
    Ok(())
}

/// Whether `p`'s `..` components lead here where they lead on a peer, in its scratch dir of
/// real dirs ([`collapse`]): `p` and its collapse are the same file or dir here. A path without
/// `..` does; one that doesn't exist (or can't be resolved) doesn't.
fn leads_lexically(p: &Path) -> bool {
    if !p.components().any(|c| c == Component::ParentDir) {
        return true;
    }
    let Some(c) = collapse(p) else {
        return false;
    };
    match (std::fs::canonicalize(p), std::fs::canonicalize(&c)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Whether `a` links a dynamic library (`dylib`, `cdylib`, `proc-macro`) whose install name
/// would name the peer's scratch dir, and the peer is macOS. A Mach-O dylib records its own
/// absolute path as its install name (`LC_ID_DYLIB`) unless the command line sets one, so
/// the peer's would name its scratch dir and the output scan would discard it every time;
/// deciding here wastes no transfer. A proc macro whose command line sets the install name
/// (the wrapper gives every Apple proc macro `@rpath/<file>`) links the same there. A unit
/// that links goes only to a peer of the client's host and targets the host
/// ([`cross_eligible`]), so the target's cfg is the peer's platform.
fn dylib_on_macos_peer(a: &RustcArgs) -> bool {
    a.target_cfg.as_deref().is_some_and(|c| c.is_apple())
        && a.crate_types.iter().any(|t| match t {
            CrateType::Dylib | CrateType::Cdylib => true,
            CrateType::ProcMacro => !crate::wrapper::sets_install_name(&a.argv),
            _ => false,
        })
}

/// The target `unit` compiles for: its `--target`, else `tc`'s host.
pub fn unit_target(unit: &Unit, tc: &Toolchain) -> String {
    unit.args.target.clone().unwrap_or_else(|| tc.host.clone())
}

/// Whether `unit` targets `tc`'s host: then a peer of that host with `tc` itself (its
/// fingerprint) may take it, whether it links or not.
pub fn targets_host(unit: &Unit, tc: &Toolchain) -> bool {
    unit.args.target.as_deref().is_none_or(|t| t == tc.host)
}

/// Beyond [`eligible`]: whether `unit` may go to a peer of another host (and, when it targets
/// another target than the host, to any peer), and for which target, which the peer then
/// names with `--target`. Such a peer runs its own build of `tc`'s release with the same std
/// for the target, so what rustc writes is the same on every host as long as nothing of the
/// host's goes in: the unit links nothing (a linker for the target is the host's own), loads
/// nothing into rustc (a proc-macro, a Rust dylib, a codegen backend or plugin is built for
/// the client's host), and `tc` is a rustup toolchain with a commit hash (an official build,
/// the same on every host). With `macros` a proc-macro among its dependencies is no obstacle:
/// for a peer of this machine's host, whose rustc of the same commit loads it as this one does.
pub fn cross_eligible(unit: &Unit, tc: &Toolchain, macros: bool) -> Result<String, NotEligible> {
    let a = &unit.args;
    if a.links_executable() && !links_anywhere(unit, tc) {
        return Err(NotEligible(
            "a unit that links (only peers of its host that link alike)",
        ));
    }
    if a.crate_types
        .iter()
        .any(|t| matches!(t, CrateType::ProcMacro | CrateType::Dylib))
    {
        return Err(NotEligible("a proc-macro or dylib crate"));
    }
    if !crate::key::host_plugins(&a.argv).is_empty() {
        return Err(NotEligible(
            "a codegen backend or LLVM plugin of the host's",
        ));
    }
    if !crate::toolchain::host_free(tc) {
        return Err(NotEligible(
            "a toolchain that is not rustup's (other hosts' builds may differ)",
        ));
    }
    let deps = (a.externs.iter().filter(|_| !macros)).filter_map(|e| e.path.as_deref());
    for p in deps {
        if loads_into_rustc(p) {
            return Err(NotEligible(
                "a proc-macro or dylib dependency (built for this host)",
            ));
        }
        if !plugin_free(p) {
            return Err(NotEligible("a dependency not yet seen free of proc-macros"));
        }
    }
    Ok(unit_target(unit, tc))
}

/// Whether linking unit `unit` (compiled with `tc`) may link on a peer of another host: with
/// the toolchain's own rust-lld ([`crate::key::links_with_own_lld`]), or from macOS for an
/// Apple target, where every Mac's toolchain drives the same Apple linker for any of its
/// architectures (the peer must link alike, as for a unit of its own host).
pub fn links_anywhere(unit: &Unit, tc: &Toolchain) -> bool {
    let a = &unit.args;
    let target = a.target.as_deref().unwrap_or(&tc.host);
    crate::key::links_with_own_lld(a, tc)
        || (tc.host.ends_with("-apple-darwin") && target.ends_with("-apple-darwin"))
}

/// Beyond [`cross_eligible`]: whether `unit` may also go to a peer that writes paths otherwise
/// ([`crate::remote::crossing::PathFit::UnixOnWindows`]): this machine writes Unix paths, its
/// crate root is absolute (a dependency outside the workspace: cargo names a member's root
/// relative to the workspace, a name a remap can't give the peer's file), it links nothing, it
/// has no code with debuginfo (rustc names a debuginfo compile unit with its host's
/// separator), no `-Z remap-cwd-prefix` (rustc applies it after all other remaps, those that give
/// each file its Unix name there included), and its roots are paths a Windows machine can write.
pub fn crosses_path_style(unit: &Unit) -> Result<(), NotEligible> {
    let a = &unit.args;
    if cfg!(windows) {
        return Err(NotEligible("a Windows machine's paths"));
    }
    if a.links_executable() {
        return Err(NotEligible("a unit that links"));
    }
    if (crate::args::flag_values(&a.argv, &["-Z"]).iter())
        .any(|v| v.starts_with("remap-cwd-prefix="))
    {
        return Err(NotEligible("a -Z remap-cwd-prefix"));
    }
    if a.input_relative || a.input.is_none() {
        return Err(NotEligible(
            "a crate root relative to the working dir (a workspace member)",
        ));
    }
    let code = a.emit.is_empty()
        || a.emit.iter().any(|e| {
            !matches!(
                e.kind,
                crate::args::EmitKind::Metadata | crate::args::EmitKind::DepInfo
            )
        });
    if code && a.debuginfo {
        return Err(NotEligible("code with debuginfo"));
    }
    let roots = [&unit.roots.target, &unit.roots.src];
    let bad = |p: &Path| {
        p.to_str()
            .is_none_or(|s| s.contains(['\\', ':', '<', '>', '"', '|', '?', '*']))
    };
    if (roots.into_iter().flatten())
        .chain(&a.input)
        .any(|p| bad(p))
        || bad(&a.cwd)
    {
        return Err(NotEligible("a path a Windows machine cannot write"));
    }
    Ok(())
}

/// Whether a Windows machine can write a file at Unix path `p`: no component of it holds a
/// character Windows refuses, ends in a dot or a space, or is a device's name (`aux.rs`).
fn windows_writes(p: &str) -> bool {
    const DEVICES: [&str; 4] = ["con", "prn", "aux", "nul"];
    p.split('/')
        .filter(|c| !matches!(*c, "" | "." | ".."))
        .all(|c| {
            let stem = c
                .split('.')
                .next()
                .unwrap_or(c)
                .trim_end()
                .to_ascii_lowercase();
            let port = ["com", "lpt"].iter().any(|n| {
                (stem.strip_prefix(n)).is_some_and(|d| matches!(d.as_bytes(), [b'1'..=b'9']))
            });
            !c.contains(['\\', ':', '<', '>', '"', '|', '?', '*'])
                && !c.ends_with(['.', ' '])
                && !DEVICES.contains(&stem.as_str())
                && !port
        })
}

/// An input of `p` that a peer of host `peer` can't write where the job needs it, if any.
pub fn unwritable_there<'a>(p: &'a Prepared, peer: &str) -> Option<&'a str> {
    use crate::remote::crossing::{PathFit, path_fit};
    if path_fit(&p.spec.toolchain_id.host, peer) != PathFit::UnixOnWindows {
        return None;
    }
    (p.spec.inputs.iter())
        .map(|i| i.path.as_str())
        .find(|p| !windows_writes(p))
}

/// Whether dependency `p` is a dynamic library (a proc-macro, or a Rust dylib): rustc loads
/// it, or reads it as the client's host builds it.
fn loads_into_rustc(p: &Path) -> bool {
    matches!(
        p.extension().and_then(|x| x.to_str()),
        Some("so" | "dylib" | "dll")
    )
}

/// What the variables' names begin with that cargo sets to a path of this machine and a crate
/// may keep as a string (a test finds its data by `env!("CARGO_MANIFEST_DIR")`). Not `OUT_DIR`:
/// what it is for is reading files there.
const OWN_ENV: [&str; 4] = [
    "CARGO_MANIFEST_",
    "CARGO_BIN_EXE_",
    "CARGO_TARGET_TMPDIR",
    "CARGO_RUSTC_CURRENT_DIR",
];

/// The variables whose value `unit` may be given as it is here on a peer ([`JobSpec::own_env`]):
/// none when a macro it may call ([`in_reach`]) names one of them, as that would look there for
/// files, and nothing would tell.
pub fn own_env(unit: &Unit, hc: &HashCache) -> Vec<String> {
    // A program's go by another name there ([`crate::remote::alias`]), whatever macros it uses.
    if crate::remote::alias::takes(&unit.args) {
        let holds = |v: &str| Path::new(v).is_absolute() && remapped_here(Path::new(v), unit);
        return crate::remote::alias::names(&unit.env, &holds);
    }
    let own = |k: &str| OWN_ENV.iter().any(|o| k.starts_with(o));
    let names: Vec<String> = (unit.env.iter())
        .filter(|(k, v)| own(k) && Path::new(v).is_absolute())
        .map(|(k, _)| k.clone())
        .collect();
    if names.is_empty() {
        return names;
    }
    let reach = in_reach(&unit.args);
    let called = |p: &&PathBuf| {
        loads_into_rustc(p) && (reach.as_ref()).is_none_or(|r| r.contains(&p.with_extension("")))
    };
    let macros = needed_libraries(&unit.args, unit.args.links_executable());
    if macros
        .iter()
        .filter(called)
        .any(|p| names_any(p, &OWN_ENV, hc))
    {
        return Vec::new();
    }
    names
}

/// The libraries whose macros the compile of `a` may call, without their extensions: its
/// dependencies and theirs, one of which may pass a macro on as its own (`serde` does
/// `serde_derive`'s). rustc loads the macros further down too, but no code of the crate names
/// them. `None` if a dependency was never seen, or has no path.
fn in_reach(a: &RustcArgs) -> Option<HashSet<PathBuf>> {
    let direct = needs_of(a)?;
    let m = plugin_free_map();
    let mut all: HashSet<PathBuf> = direct.iter().cloned().collect();
    for p in direct.iter() {
        all.extend(m.get(p)?.needs.as_ref()?.iter().cloned());
    }
    Some(all)
}

/// What the library of a macro that asks git about the checkout holds (`git rev-parse`; the
/// names of refs, where it reads them itself).
const GIT_WORDS: [&str; 2] = ["rev-parse", "refs/heads"];

/// A unit with such a macro. A peer has no `.git`, and `git_version!(fallback = "unknown")` then
/// gives that text and no error.
const ASKS_GIT: NotEligible = NotEligible("a macro that asks git about the checkout");

/// Whether the compile of `a` may call a macro that asks git about the checkout, one of
/// `libraries`. A dependency never seen may pass one on: its metadata names every crate it
/// loads.
fn asks_git(a: &RustcArgs, libraries: &[PathBuf], hc: &HashCache) -> bool {
    let reach = in_reach(a);
    let called = |p: &Path| match &reach {
        Some(r) => r.contains(&p.with_extension("")),
        None => {
            let name = p.file_stem().and_then(|n| n.to_str()).unwrap_or_default();
            let name = name.strip_prefix("lib").unwrap_or(name);
            let name = name.rsplit_once('-').map_or(name, |(n, _)| n);
            (a.externs.iter())
                .filter_map(|e| e.path.as_deref())
                .any(|e| e == p || names_any(e, &[name], hc))
        }
    };
    (libraries.iter()).any(|p| loads_into_rustc(p) && names_any(p, &GIT_WORDS, hc) && called(p))
}

/// Whether the library `p` holds one of `words`, or can't be read.
fn names_any(p: &Path, words: &[&str], hc: &HashCache) -> bool {
    static SEEN: OnceLock<Mutex<HashMap<(Digest, String), bool>>> = OnceLock::new();
    let seen = || {
        let m = SEEN.get_or_init(Default::default);
        m.lock().unwrap_or_else(|p| p.into_inner())
    };
    let Ok(digest) = hc.hash_file(p) else {
        return true;
    };
    let key = (digest, words.join(" "));
    if let Some(&known) = seen().get(&key) {
        return known;
    }
    let Ok(b) = std::fs::read(p) else {
        return true;
    };
    let names = (words.iter()).any(|w| memchr::memmem::find(&b, w.as_bytes()).is_some());
    let mut g = seen();
    if g.len() >= 4096 {
        g.clear();
    }
    g.insert(key, names);
    names
}

/// Crates this daemon was asked to compile, by output path without its extension
/// (`<dir>/lib<name>-<hash>`): whether the crate and everything it depends on loads nothing
/// into rustc ([`note_unit`]), and its own dependencies. rustc loads every proc-macro among a
/// crate's dependencies, direct or not, so a crate is free only when its direct ones are.
static PLUGIN_FREE: OnceLock<Mutex<HashMap<PathBuf, Seen>>> = OnceLock::new();

/// What [`PLUGIN_FREE`] says of a crate.
struct Seen {
    free: bool,
    /// Its dependencies, as it is keyed itself; `None` when one of them had no path.
    needs: Option<Arc<[PathBuf]>>,
}

/// Crates kept in [`PLUGIN_FREE`] at most (beyond, it starts over).
const PLUGIN_FREE_CAP: usize = 200_000;

fn plugin_free_map() -> std::sync::MutexGuard<'static, HashMap<PathBuf, Seen>> {
    PLUGIN_FREE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

/// Whether dependency `p` (an `.rlib` or `.rmeta`) was seen free of proc-macros.
fn plugin_free(p: &Path) -> bool {
    (plugin_free_map().get(&p.with_extension(""))).is_some_and(|s| s.free)
}

/// The libraries the compile of `a` may load, without their extensions: its dependencies and
/// theirs, all the way, as [`note_unit`] saw them (a proc-macro's own are linked into it).
/// `None` if one of them was never seen, or has no path.
fn closure(a: &RustcArgs) -> Option<HashSet<PathBuf>> {
    let mut next = needs_of(a)?.to_vec();
    let m = plugin_free_map();
    let mut all = HashSet::new();
    while let Some(p) = next.pop() {
        if all.contains(&p) {
            continue;
        }
        next.extend(m.get(&p)?.needs.as_ref()?.iter().cloned());
        all.insert(p);
    }
    Some(all)
}

fn needs_of(a: &RustcArgs) -> Option<Arc<[PathBuf]>> {
    (a.externs.iter())
        .map(|e| Some(e.path.as_ref()?.with_extension("")))
        .collect()
}

/// Record unit `a` (asked of this daemon, compiled or not) for [`cross_eligible`]: its
/// `.rlib` and `.rmeta` are free of proc-macros when it is no proc-macro or dylib and each of
/// its dependencies is. Cargo asks for a crate's dependencies before the crate, so a build
/// this daemon sees from the start knows every crate of it; a dependency it never saw counts
/// as not free.
pub fn note_unit(a: &RustcArgs) {
    let free = !a
        .crate_types
        .iter()
        .any(|t| matches!(t, CrateType::ProcMacro | CrateType::Dylib))
        && a.externs
            .iter()
            .filter_map(|e| e.path.as_deref())
            .all(|p| !loads_into_rustc(p) && plugin_free(p));
    let macros = a.crate_types == [CrateType::ProcMacro];
    let needs = if macros {
        Some(Arc::from([]))
    } else {
        needs_of(a)
    };
    let outputs: Vec<PathBuf> = expected_outputs(a)
        .into_iter()
        .filter(|o| {
            matches!(
                o.extension().and_then(|x| x.to_str()),
                Some("rlib" | "rmeta")
            ) || (macros && loads_into_rustc(o))
        })
        .map(|o| o.with_extension(""))
        .collect();
    if outputs.is_empty() {
        return;
    }
    let mut m = plugin_free_map();
    if m.len() >= PLUGIN_FREE_CAP {
        m.clear();
    }
    for o in outputs {
        let needs = needs.clone();
        m.insert(o, Seen { free, needs });
    }
}

/// The units kept here for [`TOO_MUCH_FOR`] ([`unit_key`]), and since when: a peer needed more
/// than `remote_max_ship_mb` of their inputs shipped.
static TOO_MUCH: OnceLock<Mutex<HashMap<PathBuf, Instant>>> = OnceLock::new();

/// How long such a unit stays here: other units' jobs may have shipped its inputs since.
const TOO_MUCH_FOR: Duration = Duration::from_secs(3600);

/// What [`TOO_MUCH`] keys a unit by: its first output, without the extension.
fn unit_key(a: &RustcArgs) -> Option<PathBuf> {
    Some(expected_outputs(a).first()?.with_extension(""))
}

fn too_much_map() -> std::sync::MutexGuard<'static, HashMap<PathBuf, Instant>> {
    TOO_MUCH
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

fn too_much(a: &RustcArgs) -> bool {
    let m = too_much_map();
    !m.is_empty()
        && unit_key(a).is_some_and(|k| m.get(&k).is_some_and(|t| t.elapsed() < TOO_MUCH_FOR))
}

/// Keep `p`'s unit here from now on: it lacks `need` bytes there.
fn note_too_much(p: &Prepared, need: u64) {
    let Some(unit) = &p.unit_key else { return };
    tracing::info!(
        unit = %unit.display(),
        need,
        max = p.max_ship,
        "a peer needs more than remote_max_ship_mb shipped: this unit compiles here for an hour"
    );
    let mut m = too_much_map();
    m.retain(|_, t| t.elapsed() < TOO_MUCH_FOR);
    m.insert(unit.clone(), Instant::now());
}

/// The `FROM=TO` of every `--remap-path-prefix` in `argv` (both spellings), in order.
pub(crate) fn remaps(argv: &[String]) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    let mut it = argv.iter();
    while let Some(a) = it.next() {
        let v = match a.strip_prefix("--remap-path-prefix=") {
            Some(v) => v,
            None if a == "--remap-path-prefix" => match it.next() {
                Some(v) => v.as_str(),
                None => break,
            },
            None => continue,
        };
        if let Some(pair) = v.rsplit_once('=') {
            out.push(pair);
        }
    }
    out
}

/// Whether the unit's only `--remap-path-prefix`es are the wrapper's exact positional prefix
/// ([`crate::key::wrapper_prefix_len`], the key's own definition): rustc applies one remap
/// per path, so any other remap could not chain with the peer's scratch remaps, and a prefix
/// that isn't exact binds the unit to its roots anyway.
fn only_wrapper_remaps(unit: &Unit, tc: &Toolchain) -> bool {
    let a = &unit.args;
    crate::key::wrapper_prefix_len(a, &unit.roots, tc)
        .is_some_and(|n| remaps(&a.argv[n..]).is_empty())
}

/// `p` under the unit's effective `CARGO_HOME` if it is under the real one and the two differ
/// (an overlay), else `p`.
fn in_overlay(p: PathBuf, unit: &Unit) -> PathBuf {
    match &unit.roots.cargo_home {
        Some((effective, real)) if effective != real => match p.strip_prefix(real) {
            Ok(rest) => effective.join(rest),
            Err(_) => p,
        },
        _ => p,
    }
}

/// A unit reading sources the wrapper does not remap.
const OUTSIDE: NotEligible = NotEligible("sources outside its checkout or package dir");

/// A unit writing a file outside the roots the peer prefixes.
const OUTPUT_OUTSIDE: NotEligible =
    NotEligible("an output or link-arg path outside the paths shipped to the peer");

/// Whether `p` (absolute, a client path) lies under one of `roots` (a job's, as sent), by
/// where each leads ([`collapse`]), whole components: on the peer such a path is inside the
/// job's scratch dir.
pub(crate) fn under_roots(p: &Path, roots: &[String]) -> bool {
    collapse(p).is_some_and(|p| {
        roots
            .iter()
            .filter_map(|r| collapse(Path::new(r)))
            .any(|r| p.starts_with(r))
    })
}

/// The absolute paths a unit's link args name (a relative one is under its working dir, a
/// root): each linker argument ([`crate::key::link_arg_pieces`]) and the value after its last
/// `=`, as the peer gets them ([`args_for_peer`]); `-L` dirs aside. An MSVC linker's option
/// (`/NAME`, `/NAME:value`) is none, its value may be.
fn link_arg_paths(a: &RustcArgs) -> Vec<PathBuf> {
    let msvc = a.target_cfg.as_deref().is_some_and(|c| c.env == "msvc");
    let mut out = Vec::new();
    for piece in crate::key::link_arg_pieces(&args_for_peer(&a.argv)) {
        if piece.starts_with("-L") {
            continue;
        }
        let option = (msvc.then(|| piece.strip_prefix('/')).flatten())
            .map(|o| o.split_once(':').map_or("", |(_, value)| value))
            .map(|v| v.trim_start_matches('@').trim_matches('"'));
        let candidates = match option {
            Some(value) => [Some(value), None],
            None => [Some(piece.as_str()), piece.rsplit_once('=').map(|(_, f)| f)],
        };
        out.extend(
            (candidates.into_iter().flatten())
                .filter(|c| c.starts_with('/') || on_a_drive(c))
                .map(PathBuf::from),
        );
    }
    out
}

/// `Ok` if the linker reads the files `a`'s link args name in the job there. The peer moves a
/// path into the job where it stands alone or after a `=`, a `,` or a space, not one still
/// joined to its option in what it gets ([`args_for_peer`]: `-F/x`, `@/x`, `/DEF:C:\x.def`):
/// that would name the peer's own. A response file's contents are arguments too, whose files
/// neither ship nor move.
fn link_args_movable(a: &RustcArgs) -> Result<(), NotEligible> {
    for piece in crate::key::link_arg_pieces(&args_for_peer(&a.argv)) {
        let after = ["-L", "-F", "-T", "@"]
            .iter()
            .find_map(|o| piece.strip_prefix(o));
        let value = (piece.strip_prefix(['/', '-']))
            .and_then(|p| p.split_once(':'))
            .map(|(_, v)| v.trim_start_matches('@'));
        if after.is_some_and(|p| p.starts_with('/') || on_a_drive(p))
            || value.is_some_and(on_a_drive)
        {
            return Err(NotEligible("a link arg with a path joined to its option"));
        }
        if (piece.strip_prefix('@')).is_some_and(|f| a.cwd.join(f).is_file()) {
            return Err(NotEligible("a link with a response file"));
        }
    }
    Ok(())
}

/// `argv` as the peer gets it: an absolute path joined to `-L`, rustc's own or a linker
/// argument, or to a linker argument `-T`, is an argument of its own, where the peer moves it
/// into the job ([`link_args_movable`]). Linkers and the drivers that run them take both forms
/// alike.
fn args_for_peer(argv: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(argv.len());
    let mut args = argv.iter();
    // For `link-arg` and `pre-link-arg`: `-Xlinker` came last, which takes one argument.
    let mut passed = [false; 2];
    while let Some(a) = args.next() {
        if let Some((_, d)) = split_joined(a, &["-L"]) {
            out.extend(["-L".to_string(), d.to_string()]);
        } else if ["-C", "--codegen", "-Z"].contains(&a.as_str()) {
            let Some(opt) = args.next() else {
                out.push(a.clone());
                break;
            };
            for o in split_link_arg(opt, &mut passed) {
                out.extend([a.clone(), o]);
            }
        } else if let Some((flag, opt)) =
            (["-C", "--codegen=", "-Z"].iter()).find_map(|f| Some((*f, a.strip_prefix(f)?)))
        {
            let opts = split_link_arg(opt, &mut passed);
            out.extend(opts.iter().map(|o| format!("{flag}{o}")));
        } else {
            out.push(a.clone());
        }
    }
    out
}

/// `arg` as one of `options` and the absolute path joined to it.
fn split_joined<'a>(arg: &'a str, options: &[&'static str]) -> Option<(&'static str, &'a str)> {
    (options.iter())
        .find_map(|o| Some((*o, arg.strip_prefix(o)?)))
        .filter(|(_, p)| p.starts_with('/') || on_a_drive(p))
}

/// The options that stand for rustc's option `opt` in [`args_for_peer`]: `opt` itself, unless it
/// gives the linker a path joined to `-L` or `-T`. `passed`: see there.
fn split_link_arg(opt: &str, passed: &mut [bool; 2]) -> Vec<String> {
    const JOINED: [&str; 2] = ["-L", "-T"];
    let same = vec![opt.to_string()];
    let Some((name, value)) = opt.split_once('=') else {
        return same;
    };
    let passed = &mut passed[usize::from(name.starts_with("pre-"))];
    // The arguments that stand for linker argument `arg`.
    let mut split = |arg: &str| -> Vec<String> {
        if std::mem::replace(passed, arg == "-Xlinker") {
            return vec![arg.to_string()];
        }
        if let Some((o, p)) = split_joined(arg, &JOINED) {
            return vec![o.to_string(), p.to_string()];
        }
        if !arg.starts_with("-Wl,") {
            return vec![arg.to_string()];
        }
        let parts = arg.split(',').map(|part| {
            split_joined(part, &JOINED).map_or(part.to_string(), |(o, p)| format!("{o},{p}"))
        });
        vec![parts.collect::<Vec<_>>().join(",")]
    };
    match name {
        "link-arg" | "pre-link-arg" => (split(value).iter())
            .map(|v| format!("{name}={v}"))
            .collect(),
        "link-args" | "pre-link-args" => {
            let all: Vec<String> = value.split_whitespace().flat_map(split).collect();
            vec![format!("{name}={}", all.join(" "))]
        }
        _ => same,
    }
}

/// Whether `p` is an absolute path on a drive (`C:\x`, `C:/x`).
fn on_a_drive(p: &str) -> bool {
    matches!(p.as_bytes(), [d, b':', b'/' | b'\\', ..] if d.is_ascii_alphabetic())
}

/// A unit reading a variable the peer can't have as it is here.
const PEER_SETS_ENV: NotEligible =
    NotEligible("an env var the peer sets itself or never gets (PATH, HOME, ...)");

/// A clippy unit whose config can't ship.
const CLIPPY_CONF_OUTSIDE: NotEligible =
    NotEligible("a clippy config outside the checkout, target dir and CARGO_HOME");

/// Whether the wrapper remaps `path` in a local compile: it is in the checkout, the target dir
/// or the effective or real `CARGO_HOME` (registry and git crates; the prefix element remaps
/// the effective one to the real one, and the real one to itself: a registry crate's working
/// dir is its package's real dir when cargo reached it through an overlay or a link). A peer
/// can only map a scratch path back by remapping it, and rustc records a remapped path
/// differently from one it did not remap (other bytes, another SVH), so every path a compile
/// embeds must be remapped locally too. So is the dir of a package outside the workspace
/// ([`crate::key::Roots::package`]); a file such a package reads elsewhere is not.
fn remapped_here(path: &Path, unit: &Unit) -> bool {
    let homes = unit
        .roots
        .cargo_home
        .iter()
        .flat_map(|(effective, real)| [effective, real]);
    [&unit.roots.src, &unit.roots.target, &unit.roots.package]
        .into_iter()
        .flatten()
        .chain(homes)
        .any(|r| path.starts_with(r))
}

/// The names the peer gets besides the key's built-in allowlist: the config's `env_extra`
/// (keyed, so the peer must see them) and `remote_env_allow`. Pass it to
/// [`prepare`] as `env_allow`.
pub fn env_allow(cfg: &crate::config::Config) -> Vec<String> {
    let mut v = cfg.env_extra.clone();
    for k in cfg.remote_env_allow() {
        if !v.contains(k) {
            v.push(k.clone());
        }
    }
    v
}

/// A job ready to send: its spec, where each input digest is read from, and the input bytes.
#[derive(Clone, Debug)]
pub struct Prepared {
    pub spec: JobSpec,
    pub sources: HashMap<Digest, PathBuf>,
    /// Bytes of every input (what a peer that has none of them would need).
    pub ship_bytes: u64,
    /// The most bytes [`run`] sends: the inputs the peer `Need`s, not those it has.
    pub max_ship: u64,
    /// The target dir (else out dir) made local-only when the peer needs more.
    pub unit_key: Option<PathBuf>,
    /// The unit's expected outputs ([`expected_outputs`]): a `Success` lacking one is a
    /// failure.
    pub expected: Vec<PathBuf>,
    /// The unit's `.d` (a client path), whose `# env-dep:` lines are checked.
    pub dep_info: Option<PathBuf>,
    /// The unit's environment here: what each variable the peer's compile read must have
    /// been there. Not sent.
    pub client_env: Vec<(String, String)>,
    /// The hint named a file that exists here and could not ship (outside the roots, past a
    /// `..` a symlink redirects, too large): the peer's rustc may read its own file of that
    /// name.
    pub hint_left_out: bool,
    /// What the level of the inputs sent is chosen from (`None`: raw).
    pub policy: Option<Policy>,
    /// The level the inputs are sent at whatever `policy` says.
    pub level: Option<i8>,
    /// What the peer is known to hold ([`choose_ahead`]): learns from the job's answers.
    pub holds: Option<Arc<Holds>>,
    /// The inputs (digest, size) predicted lacking on the peer, `spec.ahead` among them.
    pub predicted: Vec<(Digest, u64)>,
    /// Inputs to send against an earlier version the peer holds, each with that version, and
    /// the rmetas the peer holds that rlib inputs may hold: those the store holds, and those
    /// that are only files here ([`note_bases`]).
    pub bases: Vec<(Digest, Digest)>,
    pub held_bases: Vec<Digest>,
    pub held_files: Vec<(Digest, PathBuf)>,
}

/// Outputs smaller than this come without naming an earlier version.
pub const EARLIER_MIN: u64 = 256 << 10;

/// Fill `p.spec.earlier`: for each of its expected outputs, the version of that path the peer
/// got last (`p.holds`), else the file there now if it is at least [`EARLIER_MIN`] bytes (its
/// digest by `hash`), when the store holds it.
pub fn note_earlier(p: &mut Prepared, store: &Store, hash: &dyn Fn(&Path) -> io::Result<Digest>) {
    let holds = p.holds.clone();
    p.spec.earlier = (p.expected.iter())
        .filter_map(|f| {
            let path = f.to_str()?.to_string();
            let d = match holds.as_ref().and_then(|h| h.version_at(&path)) {
                Some(d) => d,
                None => {
                    let m = std::fs::metadata(f).ok()?;
                    if !m.is_file() || m.len() < EARLIER_MIN {
                        return None;
                    }
                    hash(f).ok()?
                }
            };
            store.has_blob(&d).then_some((path, d))
        })
        .collect();
}

/// Prove to the peer (`peer`) that this machine (`me`) holds each input of `p`: from the marks
/// left when they were hashed ([`crate::mark`]), else from their files. An input whose file
/// changed since `prepare` stays unproved: the peer asks for it, and the job fails as it is sent.
pub fn prove_inputs(p: &mut Prepared, me: &NodeId, peer: &NodeId) {
    let ds: Vec<Digest> = p.sources.keys().copied().collect();
    let marks = marks_of(&ds, &|d| std::fs::File::open(&p.sources[d]));
    let by = Prover::new(me, peer);
    for i in &mut p.spec.inputs {
        i.proof = (marks.get(&i.digest)).map_or_else(Proof::default, |m| by.proof(m));
    }
}

/// The rmeta of rlib `rlib` (a client path) that the peer holds (`holds`) and this machine does:
/// `listed` (the unit's input of that path) or the version of it the peer got last, in `store`,
/// or the file there now (its digest by `hash`), then with its path.
pub(crate) fn held_rmeta(
    rlib: &str,
    listed: impl FnOnce(&str) -> Option<Digest>,
    holds: &Holds,
    store: &Store,
    hash: &dyn Fn(&Path) -> io::Result<Digest>,
) -> Option<(Digest, Option<PathBuf>)> {
    let rmeta = format!("{}.rmeta", rlib.strip_suffix(".rlib")?);
    let known = listed(&rmeta).or_else(|| holds.version_at(&rmeta));
    if let Some(d) = known.filter(|d| holds.has(d) && store.has_blob(d)) {
        return Some((d, None));
    }
    let file = PathBuf::from(rmeta);
    let d = hash(&file).ok().filter(|d| holds.has(d))?;
    Some((d, Some(file)))
}

/// Fill `p.bases` and the held rmetas (`p.held_bases`, `p.held_files`) from what the peer holds
/// (`p.holds`, set by [`choose_ahead`]) for each input of at least [`EARLIER_MIN`] bytes it is
/// predicted to lack: the version of its path the peer got last, when `store` holds it, and
/// for an rlib, its rmeta, when `store` holds it or it is the file there now (its digest by
/// `hash`). Then fill `p.spec.proofs`: the proof that this machine (`me`) holds each of those,
/// and of `p.spec.earlier` ([`note_earlier`]), to the peer (`peer`), but for inputs, which
/// carry their own ([`prove_inputs`]).
pub fn note_bases(
    p: &mut Prepared,
    store: &Store,
    me: &NodeId,
    peer: &NodeId,
    hash: &dyn Fn(&Path) -> io::Result<Digest>,
) {
    p.bases.clear();
    p.held_bases.clear();
    p.held_files.clear();
    let inputs: HashMap<&str, Digest> = (p.spec.inputs.iter())
        .map(|i| (i.path.as_str(), i.digest))
        .collect();
    if let Some(holds) = p.holds.clone() {
        for i in (p.spec.inputs.iter()).filter(|i| i.size >= EARLIER_MIN && !holds.has(&i.digest)) {
            if let Some(e) = holds
                .version_at(&i.path)
                .filter(|e| *e != i.digest && holds.has(e) && store.has_blob(e))
                && !p.bases.iter().any(|(x, _)| *x == i.digest)
            {
                p.bases.push((i.digest, e));
            }
            let listed = |rmeta: &str| inputs.get(rmeta).copied();
            match held_rmeta(&i.path, listed, &holds, store, hash) {
                Some((d, None)) if !p.held_bases.contains(&d) => p.held_bases.push(d),
                Some((d, Some(f))) if !p.held_files.iter().any(|(x, _)| *x == d) => {
                    p.held_files.push((d, f));
                }
                _ => {}
            }
        }
    }
    let inputs: HashSet<Digest> = inputs.into_values().collect();
    let mut named: Vec<Digest> = (p.bases.iter().map(|(_, e)| *e))
        .chain(p.held_bases.iter().copied())
        .chain(p.held_files.iter().map(|(d, _)| *d))
        .chain(p.spec.earlier.iter().map(|(_, d)| *d))
        .filter(|d| !inputs.contains(d))
        .collect();
    named.sort_unstable();
    named.dedup();
    let files = &p.held_files;
    let marks = marks_of(&named, &|d| -> io::Result<Box<dyn io::Read>> {
        match files.iter().find(|(x, _)| x == d) {
            Some((_, f)) => Ok(Box::new(std::fs::File::open(f)?)),
            None => Ok(Box::new(store.open_blob(d)?)),
        }
    });
    let shown = |d: &Digest| inputs.contains(d) || marks.contains_key(d);
    p.bases.retain(|(_, e)| shown(e));
    p.held_bases.retain(|r| shown(r));
    p.held_files.retain(|(r, _)| shown(r));
    p.spec.earlier.retain(|(_, d)| shown(d));
    let by = Prover::new(me, peer);
    p.spec.proofs = marks.iter().map(|(d, m)| (*d, by.proof(m))).collect();
}

/// Predict which of `p`'s inputs the peer lacks (those `holds` doesn't name) and, while
/// `holds` is trusted, put them in `spec.ahead`, small ones first
/// ([`crate::remote::uplink::SMALL_BLOB`]), else in input order, at most [`AHEAD_MAX`] and
/// `max_ship` bytes in all. A speculative job sends nothing ahead.
/// Nor does any send those `elsewhere` names: another job is sending them.
pub fn choose_ahead(p: &mut Prepared, holds: Arc<Holds>, elsewhere: &dyn Fn(&Digest) -> bool) {
    let mut seen = HashSet::new();
    p.predicted = (p.spec.inputs.iter())
        .filter(|i| seen.insert(i.digest) && !holds.has(&i.digest))
        .map(|i| (i.digest, i.size))
        .collect();
    p.spec.ahead.clear();
    if holds.trusted() && !p.spec.speculative {
        let mut left = AHEAD_MAX.min(p.max_ship);
        let mut order: Vec<&(Digest, u64)> = p.predicted.iter().collect();
        order.sort_by_key(|(_, size)| *size > crate::remote::uplink::SMALL_BLOB);
        for (d, size) in order {
            if *size <= left && !elsewhere(d) {
                left -= size;
                p.spec.ahead.push(*d);
            }
        }
    }
    p.holds = Some(holds);
}

/// Files over this size under `CARGO_MANIFEST_DIR` that no manifest names are not shipped for a
/// unit that loads no macro: rustc fails there on one it reads. For one that does, see
/// [`Whole`].
const MAX_WALKED_FILE: u64 = 16 << 20;

/// Most files, and bytes, of a package dir sent whole: past them (a package at the root of a
/// repository with its `node_modules`) the unit compiles here, which gives it a manifest.
const MAX_PACKAGE_FILES: usize = 20_000;
const MAX_PACKAGE_BYTES: u64 = 512 << 20;

/// Most files, and bytes, of a dir whose files a source reads by names a macro gives it.
const MAX_NAMED_FILES: usize = 1_000;
const MAX_NAMED_BYTES: u64 = 64 << 20;

/// Such a package, before its first compile here or with macros that may read any of it.
const HUGE_PACKAGE: NotEligible = NotEligible("a package dir too large to send whole");

/// Directory names never walked under `CARGO_MANIFEST_DIR`: version control.
const VCS_DIRS: &[&str] = &[".git", ".hg", ".svn", ".jj", ".bzr", "_darcs", ".pijul"];

/// Whether dir `p` under `CARGO_MANIFEST_DIR` holds no source of this package
/// for the walk: a target dir (by its marker, whatever its name), or another checkout (a
/// nested repository's `.git` dir, or a linked worktree's `.git` file, whose `gitdir` is
/// `<repo>/.git/worktrees/<name>`; agent tools keep many under a checkout). A submodule's
/// `.git` file names `<repo>/.git/modules/...`: a submodule is walked (crates read files from
/// them).
fn not_this_package(p: &Path) -> bool {
    if crate::key::TARGET_MARKERS
        .iter()
        .any(|m| p.join(m).exists())
    {
        return true;
    }
    let git = p.join(".git");
    match std::fs::metadata(&git) {
        Ok(m) if m.is_dir() => true,
        Ok(m) if m.is_file() => std::fs::read_to_string(&git).is_ok_and(|t| {
            t.lines()
                .find_map(|l| l.strip_prefix("gitdir:"))
                .and_then(|d| {
                    Path::new(d.trim())
                        .parent()?
                        .file_name()
                        .map(|n| n == "worktrees")
                })
                .unwrap_or(false)
        }),
        _ => false,
    }
}

/// The job for `unit`: its inputs, each hashed through `hc`, and the roots the
/// peer prefixes with its scratch dir. `manifest` is the newest candidate manifest (normalized),
/// if any; `link` the client's link identity (sent for linking units); `env_allow` the names
/// [`env_allow`] gives (the config's `env_extra` and `remote_env_allow`); `max_ship` the most
/// input bytes [`run`] may send (checked against what the peer needs).
///
/// Inputs: the crate root; the manifest's files, or without one every file under
/// `CARGO_MANIFEST_DIR` but its own `target`, target dirs, VCS dirs, nested checkouts
/// ([`not_this_package`]) and files over 16 MiB; for a unit that loads a macro both, with the big
/// files and more ([`Whole`]), and the dirs beside the package it read from ([`listed_dirs`]); a
/// clippy unit's config; the files its sources name by a literal ([`named`]); the `OUT_DIR` tree; for each `--extern` and `-L dependency=` candidate
/// the `.rmeta` (the `.rlib` only when there is no `.rmeta`) of a non-linking unit, the `.rlib`s
/// of a linking one or a staticlib, and proc-macro dylibs for all; resolved `-l` libraries (only `static` ones for a unit that
/// links nothing); and for linking units the files of the native search dirs inside the target
/// dir or working dir and the files named by link args. Never the unit's own expected outputs,
/// whatever finds them.
///
/// The roots, longest first: the working dir, out dir, `-L` dirs, `OUT_DIR`,
/// `CARGO_MANIFEST_DIR`, target dir, checkout and the inputs' parent dirs.
pub fn prepare(
    unit: &Unit,
    manifest: Option<&DepInfo>,
    tc: &Toolchain,
    hc: &HashCache,
    link: Option<&LinkIdentity>,
    env_allow: &[String],
    max_ship: u64,
) -> Result<Prepared, NotEligible> {
    prepare_with_hint(
        unit, manifest, None, tc, hc, link, None, env_allow, max_ship,
    )
}

/// [`prepare`], and without a `manifest`, the files and variables `hint` names (the newest
/// manifest of the unit's class) shipped as well: those that exist and could ship (inside
/// the roots, no `..` a symlink redirects). One of the hint's that exists and can't keeps the
/// unit here. With `cross`, the job is for a peer of any host ([`cross_eligible`]); without, for
/// one of this host with `tc` itself, which only a unit targeting the host may be.
#[allow(clippy::too_many_arguments)]
pub fn prepare_with_hint(
    unit: &Unit,
    manifest: Option<&DepInfo>,
    hint: Option<&DepInfo>,
    tc: &Toolchain,
    hc: &HashCache,
    link: Option<&LinkIdentity>,
    cross: Option<&CrossJob>,
    env_allow: &[String],
    max_ship: u64,
) -> Result<Prepared, NotEligible> {
    eligible(unit, tc)?;
    match cross {
        Some(c) => {
            // A unit for the host that loads macros goes to a peer of its host as that
            // host's own.
            if cross_eligible(unit, tc, !targets_host(unit, tc))? != c.target {
                return Err(NotEligible("another target than the job's"));
            }
        }
        None if !targets_host(unit, tc) => {
            return Err(NotEligible("another --target than the host"));
        }
        None => {}
    }
    let hint = hint.filter(|_| manifest.is_none());
    let a = &unit.args;
    let links = a.links_executable();
    if links && link.is_none() {
        return Err(NotEligible("a linking unit without a link identity"));
    }
    let mut env_deps: Vec<String> = manifest
        .or(hint)
        .map(|m| m.env.iter().map(|(k, _)| k.clone()).collect())
        .unwrap_or_default();
    // What the build script set for rustc (`env!` reads them): known before the first compile,
    // which no manifest yet names.
    let mut by_script: Vec<String> = Vec::new();
    if let Some(out_dir) = lookup(&unit.env, "OUT_DIR") {
        for k in build_script_env(Path::new(out_dir)) {
            if lookup(&unit.env, &k).is_some() && !by_script.contains(&k) {
                by_script.push(k);
            }
        }
    }
    for k in &by_script {
        if !env_deps.contains(k) {
            env_deps.push(k.clone());
        }
    }
    // Such a variable would read differently there every time ([`drive`] would
    // discard every result).
    if (env_deps.iter()).any(|k| peer_sets(k) && !set_by_script(k, &by_script)) {
        return Err(PEER_SETS_ENV);
    }

    let mut files: BTreeSet<PathBuf> = BTreeSet::new();
    files.extend(a.input.clone());
    let manifest_dir = lookup(&unit.env, "CARGO_MANIFEST_DIR").map(PathBuf::from);
    let target = unit.roots.target.as_deref();
    // A macro may read any file of the package, or list a dir, and tell rustc nothing: such a
    // unit ships its whole package always, as every unit without a manifest does.
    let macros = loads_macros(a).then(|| Whole::of(unit));
    let whole = manifest.is_none() || macros.is_some();
    let mut trees: Vec<PathBuf> = manifest_dir.iter().filter(|_| whole).cloned().collect();
    if let (Some(_), Some(read)) = (&macros, manifest.or(hint)) {
        let listed = resolve_manifest(read, &unit.roots);
        trees.extend(listed_dirs(&listed, manifest_dir.as_deref(), unit));
    }
    for dir in &trees {
        if !walk_package(
            dir,
            target,
            macros.as_ref(),
            &mut files,
            MAX_PACKAGE_FILES,
            MAX_PACKAGE_BYTES,
        ) {
            return Err(HUGE_PACKAGE);
        }
    }
    if let Some(m) = manifest {
        // A manifest names the real CARGO_HOME (aliases normalize to it); rustc in an overlay
        // reads the overlay's paths. Its source trees in the package go whole: a module or
        // file added since that compile is read from there.
        let listed: Vec<PathBuf> = resolve_manifest(m, &unit.roots)
            .into_iter()
            .map(|p| in_overlay(p, unit))
            .collect();
        if let Some(dir) = manifest_dir.as_deref().filter(|_| !whole) {
            for tree in source_trees(&listed, a.input.as_deref(), dir) {
                walk(&tree, &mut files, &|p, n, d| {
                    package_file(dir, target, MAX_WALKED_FILE, p, n, d)
                });
            }
        }
        files.extend(listed);
    }
    let mut hint_left_out = false;
    let shippable = |p: &PathBuf| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() <= MAX_WALKED_FILE)
            && p.to_str().is_some()
            && leads_lexically(p)
            && remapped_here(p, unit)
    };
    if let Some(h) = hint {
        let (hinted, left): (Vec<PathBuf>, Vec<PathBuf>) = resolve_manifest(h, &unit.roots)
            .into_iter()
            .map(|p| in_overlay(p, unit))
            .filter(|p| !files.contains(p))
            .partition(shippable);
        // The last compile of its class read them: this one would look for them there in vain.
        if left.iter().any(|p| p.exists()) {
            return Err(OUTSIDE);
        }
        files.extend(hinted);
    }
    // What the sources name themselves (`include_str!("../../data.json")`): nothing else tells
    // before the first compile, or since the source changed.
    let is_source = |p: &Path| p.extension().is_some_and(|x| x == "rs");
    let var = |k: &str| lookup(&unit.env, k);
    let homes = unit.roots.cargo_home.iter().flat_map(|(a, b)| [a, b]);
    let around: Vec<PathBuf> = [&unit.roots.src, &unit.roots.target, &manifest_dir]
        .into_iter()
        .flatten()
        .chain(homes)
        .filter_map(|d| collapse(d))
        .collect();
    let package = manifest_dir.as_deref().and_then(collapse);
    let in_package = |p: &Path| {
        (package.as_ref()).is_some_and(|d| collapse(p).is_some_and(|p| p.starts_with(d)))
    };
    let mut to_read: Vec<PathBuf> = files.iter().filter(|p| is_source(p)).cloned().collect();
    while let Some(source) = to_read.pop() {
        // One this machine sets would read as unset there.
        for k in named::vars_of(&source, hc) {
            if !peer_sets(&k) && !env_deps.contains(&k) && var(&k).is_some() {
                env_deps.push(k);
            }
        }
        let mut read: Vec<PathBuf> = Vec::new();
        for (p, dir) in named::named_by(&source, &var, hc) {
            if !dir {
                read.push(p);
                continue;
            }
            // Any file of it may be read. A large one is no guess, nor one that the checkout,
            // its target dir, the package or a cargo home lies in.
            let mut all = BTreeSet::new();
            let above = collapse(&p).is_none_or(|p| around.iter().any(|d| d.starts_with(&p)));
            if above || !walk_package(&p, target, None, &mut all, MAX_NAMED_FILES, MAX_NAMED_BYTES)
            {
                hint_left_out = true;
                continue;
            }
            read.extend(all);
        }
        // The package's own go anyway; of a source outside it nothing else tells its modules.
        if !in_package(&source) {
            let modules = named::modules_of(&source, hc).into_iter();
            read.extend(modules.filter(|p| p.is_file()));
        }
        for p in read {
            if files.contains(&p) || collapse(&p).is_some_and(|c| files.contains(&c)) {
                continue;
            }
            if !shippable(&p) {
                hint_left_out |= p.exists();
                continue;
            }
            if is_source(&p) {
                to_read.push(p.clone());
            }
            files.insert(p);
        }
    }
    files.extend(clippy_config(unit)?);
    // A profile-guided build reads its profile, which only a manifest names.
    files.extend(profile_files(a));
    files.extend(option_files(a));
    let out_dir_env = lookup(&unit.env, "OUT_DIR").map(PathBuf::from);
    if let Some(d) = &out_dir_env {
        walk(d, &mut files, &|_, _, _| true);
    }
    // A staticlib bundles its dependencies' objects: it needs their rlibs as a
    // linking unit does, without linking anything itself.
    let staticlib = a.crate_types.contains(&CrateType::Staticlib);
    let libraries = dependency_files(a, links || staticlib);
    if macros.is_some() && asks_git(a, &libraries, hc) {
        return Err(ASKS_GIT);
    }
    files.extend(libraries);
    // Libraries and link inputs: read by rustc or the linker, their paths not embedded.
    let mut native: BTreeSet<PathBuf> = native_libs(a, links).into_iter().collect();
    // Where the linker looks besides the `-L` dirs; `rust-lld` run by itself reads no variable.
    let search = match links {
        false => Vec::new(),
        true if crate::key::links_with_own_lld(a, tc) => crate::key::link_arg_dirs(a),
        true => crate::key::linker_dirs(a, &unit.env),
    };
    if links {
        native.extend(link_inputs(a, &search, target));
        native.extend(outside_libraries(a, &search, target)?);
    }
    files.extend(native.iter().cloned());
    // The unit's own outputs (from its previous build, say its rmeta in a `-L dependency=` dir)
    // are outputs, not inputs: rustc never reads them, so they are not shipped.
    let outputs = expected_outputs(a);
    for o in &outputs {
        files.remove(o);
    }
    let dep_dirs: Vec<&PathBuf> = a
        .lib_paths
        .iter()
        .filter(|(k, _)| *k == LibPathKind::Dependency)
        .map(|(_, d)| d)
        .collect();

    let mut inputs = Vec::new();
    let mut sources = HashMap::new();
    let mut ship_bytes = 0u64;
    for p in &files {
        let meta = match std::fs::metadata(p) {
            Ok(m) if m.is_file() => m,
            Ok(_) => continue,
            // A manifest file since deleted is no input any more.
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return Err(NotEligible("an unreadable input")),
        };
        let Some(path) = p.to_str() else {
            return Err(NotEligible("an input path that is not UTF-8"));
        };
        // Shipped by its text, placed where its `..` leads on the peer.
        if !leads_lexically(p) {
            return Err(NotEligible("an input whose .. a symlink redirects"));
        }
        let digest = hc
            .hash_file(p)
            .map_err(|_| NotEligible("an unreadable input"))?;
        if !dep_dirs.iter().any(|d| p.parent() == Some(d.as_path()))
            && !native.contains(p)
            && !remapped_here(p, unit)
        {
            return Err(OUTSIDE);
        }
        ship_bytes += meta.len();
        inputs.push(InputFile {
            path: path.to_string(),
            digest,
            executable: meta.permissions().mode() & 0o111 != 0,
            size: meta.len(),
            proof: Proof::default(),
        });
        sources.entry(digest).or_insert_with(|| p.clone());
    }

    // Every spelling is its own root: the peer prefixes paths by their text, and a
    // `BTreeSet<PathBuf>` would merge `/t//x` into `/t/x` (equal by components).
    let mut roots: Vec<PathBuf> = vec![a.cwd.clone()];
    roots.extend(a.out_dir.clone());
    roots.extend(a.lib_paths.iter().map(|(_, d)| d.clone()));
    // One with nothing to ship too: the peer's own of that name is not read.
    roots.extend(search);
    roots.extend(out_dir_env);
    roots.extend(manifest_dir);
    roots.extend(unit.roots.target.clone());
    roots.extend(unit.roots.src.clone());
    roots.extend(unit.roots.spellings().cloned());
    roots.extend(
        files
            .iter()
            .filter_map(|f| f.parent().map(Path::to_path_buf)),
    );
    if !roots.iter().all(|r| leads_lexically(r)) {
        return Err(NotEligible("a path whose .. a symlink redirects"));
    }
    let mut roots = strings(roots.into_iter().filter(|r| r.parent().is_some()))?;
    roots.sort_by(|x, y| y.len().cmp(&x.len()).then_with(|| x.cmp(y)));
    roots.dedup();
    // The peer gives only the roots its scratch prefix. An output named past
    // them (`-o /abs/tool`, `--emit=asm=/abs/x.s`), or a path a link arg names that is not a
    // shipped input or a dir (`-Wl,-map,/abs/map.txt`), would be written to the peer's own
    // file of that name.
    if outputs.iter().any(|o| !under_roots(o, &roots))
        || (links && (link_arg_paths(a).iter()).any(|p| !under_roots(p, &roots) && !p.is_dir()))
    {
        return Err(OUTPUT_OUTSIDE);
    }
    // The dirs the peer creates: the roots, and the dirs outputs go to.
    let mut dirs: BTreeSet<PathBuf> = roots.iter().map(PathBuf::from).collect();
    dirs.extend(
        outputs
            .iter()
            .filter_map(|o| o.parent().map(Path::to_path_buf)),
    );
    let dirs = strings(dirs.into_iter())?;
    let env = env_for_peer(&unit.env, &env_deps, env_allow, &by_script);

    let spec = JobSpec {
        toolchain: tc.fingerprint,
        toolchain_id: tc.id(),
        clippy: unit.tools.len() > 1,
        args: args_for_peer(&a.argv),
        cwd: a
            .cwd
            .to_str()
            .ok_or(NotEligible("a working dir that is not UTF-8"))?
            .to_string(),
        env,
        inputs,
        dirs,
        roots,
        links,
        link: if links { link.cloned() } else { None },
        link_tools: links.then_some(tc.link_tools),
        cross: cross.cloned(),
        wire: Wire::default(),
        job: [0; 16],
        speculative: false,
        push: true,
        ahead: vec![],
        own_env: vec![],
        earlier: vec![],
        proofs: vec![],
    };
    Ok(Prepared {
        spec,
        sources,
        ship_bytes,
        max_ship,
        unit_key: unit_key(a),
        expected: outputs,
        dep_info: crate::daemon::ingest::dep_info_path(a),
        client_env: unit.env.clone(),
        hint_left_out,
        policy: None,
        level: None,
        holds: None,
        predicted: Vec::new(),
        bases: Vec::new(),
        held_bases: Vec::new(),
        held_files: Vec::new(),
    })
}

/// The clippy config a clippy unit (`clippy-driver` runs) reads, to ship: the
/// files its key hashed ([`crate::key::clippy_config_files`]), which no dep-info names. The
/// peer's clippy-driver then finds them where this one does: in the job's view of the same
/// dirs, before any dir of the peer's own. `CLIPPY_CONF_DIR` (a dir the peer would read as
/// its own), or a config that can't ship, keeps the unit here.
fn clippy_config(unit: &Unit) -> Result<Vec<PathBuf>, NotEligible> {
    if unit.tools.len() < 2 {
        return Ok(Vec::new());
    }
    if lookup(&unit.env, "CLIPPY_CONF_DIR").is_some() {
        return Err(NotEligible("CLIPPY_CONF_DIR"));
    }
    let found = crate::key::clippy_config_files(&unit.args.cwd, &unit.env);
    if found
        .iter()
        .any(|f| f.to_str().is_none() || !leads_lexically(f) || !remapped_here(f, unit))
    {
        return Err(CLIPPY_CONF_OUTSIDE);
    }
    Ok(found)
}

/// The profiles a profile-guided compile reads (`-C profile-use=`, `-C` or, before it was
/// stable, `-Z profile-sample-use=`, however spelled), against its working dir: inputs, which [`prepare`] ships when they are
/// under the roots and refuses otherwise.
fn profile_files(a: &RustcArgs) -> Vec<PathBuf> {
    crate::args::flag_values(&a.argv, &["-C", "--codegen", "-Z"])
        .iter()
        .filter_map(|v| {
            v.strip_prefix("profile-use=")
                .or_else(|| v.strip_prefix("profile-sample-use="))
        })
        .map(|f| a.cwd.join(f))
        .collect()
}

/// The files options other than a profile's ([`profile_files`]) name
/// ([`crate::key::option_files`]), which no manifest does: inputs. The linker's plugin
/// (`-C linker-plugin-lto=`) is none for a unit that doesn't link: rustc only passes it on.
fn option_files(a: &RustcArgs) -> Vec<PathBuf> {
    let mut files = crate::key::option_files(a);
    if files.is_empty() {
        return files;
    }
    let mut not = profile_files(a);
    if !a.links_executable() {
        not.extend(
            (crate::args::flag_values(&a.argv, &["-C", "--codegen"]).iter())
                .filter_map(|v| v.strip_prefix("linker-plugin-lto="))
                .map(|f| a.cwd.join(f)),
        );
    }
    files.retain(|f| !not.contains(f));
    files
}

/// `paths` as strings without a trailing `/`, or `NotEligible` if one is not UTF-8.
fn strings(paths: impl Iterator<Item = PathBuf>) -> Result<Vec<String>, NotEligible> {
    paths
        .map(|p| {
            p.to_str()
                .map(|s| s.trim_end_matches('/').to_string())
                .ok_or(NotEligible("a path that is not UTF-8"))
        })
        .collect()
}

/// Whether the walk of package dir `package` (target dir `target`) takes `p` (named `name`, a
/// dir if `is_dir`): no VCS dir, target dir or other package ([`not_this_package`]), no file
/// over `most` bytes.
fn package_file(
    package: &Path,
    target: Option<&Path>,
    most: u64,
    p: &Path,
    name: &str,
    is_dir: bool,
) -> bool {
    if is_dir {
        !(VCS_DIRS.contains(&name)
            || (name == "target" && p.parent() == Some(package))
            || target == Some(p)
            || not_this_package(p))
    } else {
        std::fs::metadata(p).is_ok_and(|m| m.len() <= most)
    }
}

/// What the walk of a package takes besides for a unit that loads a macro: files of any size, and
/// the dirs its links lead to. A macro that lists a dir takes what it finds there: where something
/// is missing it says nothing, and what it makes lacks it.
struct Whole {
    /// The checkout and the package's own dir, by their real paths: only links that lead inside
    /// one are followed.
    within: Vec<PathBuf>,
    /// The target dir, by its real path: no link into it is.
    target: Option<PathBuf>,
}

impl Whole {
    fn of(unit: &Unit) -> Whole {
        let real = |p: &PathBuf| std::fs::canonicalize(p).ok();
        let within = [&unit.roots.src, &unit.roots.package];
        Whole {
            within: within.into_iter().flatten().filter_map(real).collect(),
            target: unit.roots.target.as_ref().and_then(real),
        }
    }

    /// Whether the walk goes on in the dir `link` leads to, reached through the links in the dirs
    /// `via`: those dirs and `link`'s own, or `None`. Never into a dir it is in already, nor
    /// through the links a package manager makes between its packages (`node_modules`).
    fn through(&self, link: &Path, via: &[PathBuf]) -> Option<Vec<PathBuf>> {
        if link.components().any(|c| c.as_os_str() == "node_modules") {
            return None;
        }
        let to = std::fs::canonicalize(link).ok()?;
        let mut via = via.to_vec();
        via.push(std::fs::canonicalize(link.parent()?).ok()?);
        (self.within.iter().any(|w| to.starts_with(w))
            && !self.target.as_ref().is_some_and(|t| to.starts_with(t))
            && !via.iter().any(|d| d.starts_with(&to)))
        .then_some(via)
    }
}

/// The dirs of the checkout beside package dir `package` that a compile read files from other
/// than Rust source (`listed`, some of them gone since): a macro that listed such a dir
/// (`#[folder = "../web/dist"]`) would find there on a peer what it read then, without what was
/// added since. The top ones of them; none that holds the package itself, none in the target dir
/// or in version control's.
fn listed_dirs(listed: &[PathBuf], package: Option<&Path>, unit: &Unit) -> Vec<PathBuf> {
    let (Some(src), Some(package)) = (
        unit.roots.src.as_deref().and_then(collapse),
        package.and_then(collapse),
    ) else {
        return Vec::new();
    };
    let target = unit.roots.target.as_deref().and_then(collapse);
    let vcs = |d: &Path| {
        d.components()
            .any(|c| VCS_DIRS.iter().any(|v| c.as_os_str() == *v))
    };
    let dirs = (listed.iter())
        .filter(|f| f.extension().is_none_or(|x| x != "rs"))
        .filter_map(|f| collapse(f.parent()?))
        .filter(|d| {
            d.starts_with(&src)
                && !d.starts_with(&package)
                && !package.starts_with(d)
                && !target.as_ref().is_some_and(|t| d.starts_with(t))
                && !vcs(d)
        });
    top_dirs(dirs.collect())
}

/// Those of `dirs` that are in none of the others.
fn top_dirs(mut dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    dirs.sort();
    dirs.dedup();
    let mut top: Vec<PathBuf> = Vec::new();
    for d in dirs {
        if !top.iter().any(|t| d.starts_with(t)) {
            top.push(d);
        }
    }
    top
}

/// Add the files of package dir `package` ([`package_file`]) to `out`, and with `whole` what that
/// names; false, with part of them added, when `out` would pass `most` files or they are over
/// `bytes` in all.
fn walk_package(
    package: &Path,
    target: Option<&Path>,
    whole: Option<&Whole>,
    out: &mut BTreeSet<PathBuf>,
    most: usize,
    bytes: u64,
) -> bool {
    let left = std::cell::Cell::new((most, bytes));
    let stopped = std::cell::Cell::new(false);
    let largest = whole.map_or(MAX_WALKED_FILE, |_| u64::MAX);
    walk_links(package, out, whole, &[], &|p, n, d| {
        if stopped.get() || !package_file(package, target, largest, p, n, d) {
            return false;
        }
        if !d {
            let (files, bytes) = left.get();
            let size = std::fs::metadata(p).map_or(0, |m| m.len());
            if files == 0 || size > bytes {
                stopped.set(true);
                return false;
            }
            left.set((files - 1, bytes - size));
        }
        true
    });
    !stopped.get()
}

/// Whether the compile may load a macro: one of its dependencies is one, or isn't known to
/// load none ([`note_unit`]; a facade crate may re-export one).
fn loads_macros(a: &RustcArgs) -> bool {
    (a.externs.iter())
        .filter_map(|e| e.path.as_deref())
        .any(|p| loads_into_rustc(p) || !plugin_free(p))
}

/// Whether the compile may load a macro that none of its `--extern`s is: the peer, which sees
/// those alone, then streams an rmeta early that the macro's output may yet belie.
pub fn hides_macros(a: &RustcArgs) -> bool {
    let direct = (a.externs.iter())
        .filter_map(|e| e.path.as_deref())
        .any(loads_into_rustc);
    !direct && loads_macros(a)
}

/// The source trees of a compile in its package dir `package`: the top dirs, below `package`
/// itself, holding its crate root `input` or one of the `.rs` files it read (`listed`), where a
/// module added since lives. Files of other packages it read are not among them.
fn source_trees(listed: &[PathBuf], input: Option<&Path>, package: &Path) -> Vec<PathBuf> {
    let Some(package) = collapse(package) else {
        return Vec::new();
    };
    let dirs = (listed.iter().map(PathBuf::as_path))
        .chain(input)
        .filter(|f| f.extension().is_some_and(|x| x == "rs"))
        .filter_map(|f| collapse(f.parent()?))
        .filter(|d| d.starts_with(&package) && *d != package);
    top_dirs(dirs.collect())
}

/// Add every regular file under `dir` to `out` (symlinks to files followed; symlinked dirs not
/// walked). `keep(path, name, is_dir)` prunes dirs and files.
fn walk(dir: &Path, out: &mut BTreeSet<PathBuf>, keep: &dyn Fn(&Path, &str, bool) -> bool) {
    walk_links(dir, out, None, &[], keep);
}

/// [`walk`], the symlinked dirs `whole` says walked too, each file named through its link. `via`:
/// the dirs of the links that led here.
fn walk_links(
    dir: &Path,
    out: &mut BTreeSet<PathBuf>,
    whole: Option<&Whole>,
    via: &[PathBuf],
    keep: &dyn Fn(&Path, &str, bool) -> bool,
) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name();
        let name = name.to_string_lossy();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            if keep(&p, &name, true) {
                walk_links(&p, out, whole, via, keep);
            }
        } else if ft.is_symlink() && p.is_dir() {
            if let Some(via) = whole.and_then(|w| w.through(&p, via))
                && keep(&p, &name, true)
            {
                walk_links(&p, out, whole, &via, keep);
            }
        } else if (ft.is_file() || (ft.is_symlink() && p.is_file())) && keep(&p, &name, false) {
            out.insert(p);
        }
    }
}

/// The library files the compile may load: each `--extern`'s file, and each candidate in
/// the `-L dependency=` dirs. Per candidate a non-linking unit takes the `.rmeta` (the `.rlib`
/// only when there is no `.rmeta`), a linking unit the `.rlib` (the `.rmeta` only when there is
/// no `.rlib`); proc-macro dylibs (`lib*.dylib`, `lib*.so`, `*.dll`) go for both. Of those
/// dirs' libraries only the ones its dependencies lead to ([`closure`]), when all of these are
/// known and there: a deps dir keeps every build's. An rlib without its metadata
/// (`-Z embed-metadata=no`) comes with the `.rmeta` beside it, which rustc reads it from.
fn dependency_files(a: &RustcArgs, links: bool) -> Vec<PathBuf> {
    let mut files = needed_libraries(a, links);
    let metas: Vec<PathBuf> = (files.iter())
        .filter(|p| p.extension().is_some_and(|x| x == "rlib") && lacks_metadata(p))
        .map(|p| p.with_extension("rmeta"))
        .collect();
    files.extend(metas);
    files
}

/// Whether rlib `p` holds only a stub of its metadata: less than the `.rmeta` beside it has.
fn lacks_metadata(p: &Path) -> bool {
    let Ok(whole) = std::fs::metadata(p.with_extension("rmeta")) else {
        return false;
    };
    let held = || -> std::io::Result<Option<u64>> {
        let mut f = std::fs::File::open(p)?;
        let len = f.metadata()?.len();
        let members = super::archive::first_members(&mut f, len, 1)?;
        Ok((members.iter().find(|m| m.name == "lib.rmeta")).map(|m| m.size))
    };
    matches!(held(), Ok(Some(n)) if n < whole.len())
}

/// [`dependency_files`], without the metadata beside an rlib.
fn needed_libraries(a: &RustcArgs, links: bool) -> Vec<PathBuf> {
    let Some(needed) = closure(a) else {
        return libraries(a, links, &|_| true);
    };
    // Only these are looked at: a deps dir may hold thousands of others.
    let found = libraries(a, links, &|p| needed.contains(&p.with_extension("")));
    let there: HashSet<PathBuf> = found.iter().map(|p| p.with_extension("")).collect();
    if there.len() < needed.len() {
        return libraries(a, links, &|_| true);
    }
    found
}

/// [`needed_libraries`], with each library `wanted` in the `-L dependency=` dirs.
fn libraries(a: &RustcArgs, links: bool, wanted: &dyn Fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = (a.externs.iter())
        .filter_map(|e| e.path.clone())
        .filter(|p| wanted(p))
        .collect();
    let (want, other) = if links {
        ("rlib", "rmeta")
    } else {
        ("rmeta", "rlib")
    };
    for (kind, dir) in &a.lib_paths {
        if *kind != LibPathKind::Dependency {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(dir) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if !wanted(&p) {
                continue;
            }
            let lib =
                (p.file_name().and_then(|n| n.to_str())).is_some_and(|n| n.starts_with("lib"));
            let keep = match p.extension().and_then(|x| x.to_str()) {
                Some(x) if lib && x == want => true,
                Some(x) if lib && x == other => !p.with_extension(want).is_file(),
                Some("dylib" | "so") => lib,
                Some("dll") => true,
                _ => false,
            };
            if keep && p.is_file() {
                out.push(p);
            }
        }
    }
    out
}

/// The native, all and framework search dirs.
fn native_dirs(a: &RustcArgs) -> impl Iterator<Item = &PathBuf> {
    a.lib_paths
        .iter()
        .filter(|(k, _)| {
            matches!(
                k,
                LibPathKind::Native | LibPathKind::All | LibPathKind::Framework
            )
        })
        .map(|(_, d)| d)
}

/// Every existing candidate file of each `-l` in the native search dirs. A unit that links
/// nothing (`links` false: an rlib, a staticlib) reads only its `static` libraries, which it
/// bundles (a `-l dylib=` it only records may be hundreds of MB).
fn native_libs(a: &RustcArgs, links: bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for lib in &a.native_libs {
        let name = &lib.name;
        let candidates = if links {
            crate::key::native_lib_names(name)
        } else if lib.kind.as_deref() == Some("static") {
            crate::key::static_lib_names(name)
        } else {
            continue;
        };
        for dir in native_dirs(a) {
            out.extend(
                candidates
                    .iter()
                    .map(|c| dir.join(c))
                    .filter(|p| p.is_file()),
            );
        }
    }
    out
}

/// A linking unit's other link-time inputs: every file directly in a native search
/// dir (`search`: those that are no `-L` flag's) inside the target dir or the working dir, the
/// files link args name, the linker scripts in the working dir (another's `INCLUDE` looks there),
/// and the libraries the link args' `-l` options resolve to.
fn link_inputs(a: &RustcArgs, search: &[PathBuf], target: Option<&Path>) -> Vec<PathBuf> {
    let inside = |d: &Path| target.is_some_and(|t| d.starts_with(t)) || d.starts_with(&a.cwd);
    let dir_files = |d: &Path, out: &mut Vec<PathBuf>| {
        if let Ok(rd) = std::fs::read_dir(d) {
            out.extend(rd.flatten().map(|e| e.path()).filter(|p| p.is_file()));
        }
    };
    let mut out = Vec::new();
    dir_files(&a.cwd, &mut out);
    out.retain(|p| {
        (p.file_name().and_then(|n| n.to_str())).is_some_and(crate::key::is_linker_script)
    });
    for dir in native_dirs(a).chain(search) {
        if inside(dir) {
            dir_files(dir, &mut out);
        }
    }
    for piece in crate::key::link_arg_pieces(&a.argv) {
        for c in crate::key::link_arg_files(&piece) {
            let p = a.cwd.join(c);
            if p.is_file() {
                out.push(p);
            }
        }
    }
    out.extend(
        crate::key::link_arg_libs(a)
            .into_iter()
            .flat_map(|(_, f)| f),
    );
    out
}

/// The most bytes of libraries a linking unit ships from its search dirs outside the target
/// dir and working dir ([`outside_libraries`]); past them it links here.
const MAX_OUTSIDE_LIBRARIES: u64 = 256 << 20;

/// The options, besides `-L`, that name a dir the linker or its driver reads files from.
const READ_DIRS: [&str; 5] = ["-F", "-iframework", "-isysroot", "-syslibroot", "--sysroot"];

/// Whether file `name` is one a linker's `-l` may resolve to in a search dir: `lib*.a`,
/// `lib*.dylib`, `lib*.so`, `lib*.tbd`, and Windows' `*.lib` and `lib*.dll.a`.
fn is_library_file(name: &str) -> bool {
    name.ends_with(".lib")
        || (name.starts_with("lib")
            && [".a", ".dylib", ".so", ".tbd"]
                .iter()
                .any(|x| name.ends_with(x)))
}

/// A linking unit's libraries in its search dirs outside the target dir and working dir (`-L
/// native=`/`all=` dirs, and `search`, the others the linker looks in): every library file and
/// linker script directly in them ([`is_library_file`]). The linker looks there for the `-l`
/// libraries the unit's dependencies recorded in their rlibs (a `-sys` crate's build script's
/// `rustc-link-lib`), which this command line does not name; on a peer each such dir is a dir of
/// the job's view, holding what ships. A framework search dir or a sysroot ([`READ_DIRS`]) outside
/// them, or more than
/// [`MAX_OUTSIDE_LIBRARIES`] of libraries, keeps the unit here.
fn outside_libraries(
    a: &RustcArgs,
    search: &[PathBuf],
    target: Option<&Path>,
) -> Result<Vec<PathBuf>, NotEligible> {
    let inside = |d: &Path| target.is_some_and(|t| d.starts_with(t)) || d.starts_with(&a.cwd);
    let mut dirs: Vec<PathBuf> = Vec::new();
    for (kind, d) in &a.lib_paths {
        match kind {
            LibPathKind::Native | LibPathKind::All => dirs.push(d.clone()),
            LibPathKind::Framework if !inside(d) => {
                return Err(NotEligible(
                    "a framework search dir outside the target dir and checkout",
                ));
            }
            _ => {}
        }
    }
    // The dir follows its option joined, after a `=`, or as the next argument.
    let mut pieces = (crate::key::link_arg_pieces(&a.argv).into_iter()).filter(|p| p != "-Xlinker");
    while let Some(piece) = pieces.next() {
        let Some(joined) = READ_DIRS.iter().find_map(|o| piece.strip_prefix(o)) else {
            continue;
        };
        let dir = match joined {
            "" => pieces.next(),
            d => Some(d.strip_prefix('=').unwrap_or(d).to_string()),
        };
        if dir.is_some_and(|d| !inside(&a.cwd.join(d))) {
            return Err(NotEligible(
                "a linker's framework dir or sysroot outside the target dir and checkout",
            ));
        }
    }
    dirs.extend_from_slice(search);
    dirs.sort();
    dirs.dedup();
    let mut out = Vec::new();
    let mut bytes = 0u64;
    for dir in dirs.iter().filter(|d| !inside(d)) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            let lib = (e.file_name().to_str())
                .is_some_and(|n| is_library_file(n) || crate::key::is_linker_script(n));
            match std::fs::metadata(&p) {
                Ok(m) if lib && m.is_file() => {
                    bytes = bytes.saturating_add(m.len());
                    out.push(p);
                }
                _ => {}
            }
        }
    }
    if bytes > MAX_OUTSIDE_LIBRARIES {
        return Err(NotEligible(
            "libraries outside the target dir and checkout over 256 MiB",
        ));
    }
    Ok(out)
}

/// Variables cargo sets for rustc ("Env"), shipped by name.
const CARGO_SET: &[&str] = &[
    "CARGO",
    "CARGO_CRATE_NAME",
    "CARGO_MANIFEST_DIR",
    "CARGO_MANIFEST_PATH",
    "CARGO_BIN_NAME",
    "CARGO_PRIMARY_PACKAGE",
    "CARGO_TARGET_TMPDIR",
    "CARGO_RUSTC_CURRENT_DIR",
    "OUT_DIR",
];

/// Prefixes of variables cargo sets for rustc, shipped by name.
const CARGO_SET_PREFIXES: &[&str] = &["CARGO_PKG_", "CARGO_BIN_EXE_"];

/// Whether `name` is one a build script set for rustc (`by_script`, [`build_script_env`]) that
/// would otherwise stay home ([`stays_home`]: `MMRC_*`): the unit's own, shipped.
fn set_by_script(name: &str, by_script: &[String]) -> bool {
    name.starts_with("MMRC_") && by_script.iter().any(|k| k == name)
}

/// Never shipped, even if allowed: the client's jobserver and wrappers, and mmrc's own.
fn stays_home(name: &str) -> bool {
    matches!(
        name,
        "CARGO_MAKEFLAGS" | "MAKEFLAGS" | "RUSTC_WRAPPER" | "RUSTC_WORKSPACE_WRAPPER"
    ) || name.starts_with("MMRC_")
}

/// Whether a compile on a peer reads `name` with the peer's value, never this machine's: it
/// never ships ([`stays_home`]), or the peer sets it for the job (its `PATH`, `HOME`,
/// `TMPDIR`, its jobserver, on Windows its `SystemRoot`, `ProgramData`, `TMP` and `TEMP`, and
/// on macOS its `DEVELOPER_DIR` and `SDKROOT`: the job server's `peer_env`).
fn peer_sets(name: &str) -> bool {
    stays_home(name)
        || matches!(name, "PATH" | "HOME" | "TMPDIR" | "MFLAGS")
        || (cfg!(windows) && matches!(name, "SystemRoot" | "ProgramData" | "TMP" | "TEMP"))
        || (cfg!(target_os = "macos") && matches!(name, "DEVELOPER_DIR" | "SDKROOT"))
}

/// How an env mismatch's failure text ([`env_read_alike`]) starts.
const ENV_MISMATCH: &str = "the peer's rustc read ";

/// What a build is told of remote failure (`reason`, `text`) (the `PeerFallback`): the
/// reason's label, or `env mismatch` for a result not used because the peer's rustc read the
/// environment otherwise than here (counted under `scan`).
pub fn told_reason(reason: FallbackReason, text: &str) -> &'static str {
    if reason == FallbackReason::Scan && text.starts_with(ENV_MISMATCH) {
        "env mismatch"
    } else {
        reason.as_str()
    }
}

/// `Ok` if every variable the peer's compile read (`dep_info`'s `# env-dep:`
/// lines, client paths) had there the value `env` (this machine's) gives it, unset matching
/// unset. A remote result is stored under this machine's values: one compiled with another
/// (an `option_env!` of a variable that was not shipped) would be a wrong artifact under a
/// right key. Values are never put in the text: they may be secrets.
fn env_read_alike(env: &[(String, String)], dep_info: &[u8]) -> Result<(), Fail> {
    let scan = |text: String| Fail::from((FallbackReason::Scan, text));
    let d = crate::depinfo::parse_dep_file(dep_info)
        .map_err(|e| scan(format!("the peer's dep-info: {e}")))?;
    for (name, there) in d.info().env {
        let here = lookup(env, &name);
        if here != there.as_deref() {
            let what = |v: Option<&str>| if v.is_some() { "set" } else { "unset" };
            return Err(scan(format!(
                "{ENV_MISMATCH}{name} {} and other than here ({})",
                what(there.as_deref()),
                what(here)
            )));
        }
    }
    Ok(())
}

/// `Ok` if the peer's compile read as it would here: every variable
/// alike ([`env_read_alike`]), and every file its `.d` (`dep_info`, client paths) lists inside
/// the job's roots, so read from the job's view of what was shipped. A file past them (a
/// profile or an `include_bytes!` of an absolute path that no manifest named yet) was read from
/// the peer's own file system: the result would be stored under this machine's contents of it,
/// a wrong artifact under a right key.
fn read_alike(p: &Prepared, dep_info: &[u8]) -> Result<(), Fail> {
    env_read_alike(&p.client_env, dep_info)?;
    let scan = |text: String| Fail::from((FallbackReason::Scan, text));
    let d = crate::depinfo::parse_dep_file(dep_info)
        .map_err(|e| scan(format!("the peer's dep-info: {e}")))?;
    let cwd = Path::new(&p.spec.cwd);
    for f in d.info().files {
        let f = cwd.join(f);
        if !under_roots(&f, &p.spec.roots) {
            return Err(scan(format!(
                "the peer's compile read {}, which was not shipped",
                f.display()
            )));
        }
    }
    Ok(())
}

/// The variables a build script set for rustc (`cargo:rustc-env=K=V`, or `cargo::` since
/// cargo 1.77), from what it printed: the `output` file beside `out_dir`
/// (`target/<profile>/build/<pkg>-<hash>/out`), or in a build dir's layout
/// (`<build-dir>/<profile>/build/<pkg>/<hash>/out`) its `run/stdout`; none if neither can be
/// read.
fn build_script_env(out_dir: &Path) -> Vec<String> {
    let Some(text) = out_dir.parent().and_then(|d| {
        ["output", "run/stdout"]
            .iter()
            .find_map(|f| std::fs::read(d.join(f)).ok())
    }) else {
        return Vec::new();
    };
    // A tool's output it passed on may be no UTF-8.
    let text = String::from_utf8_lossy(&text);
    text.lines()
        .filter_map(|l| {
            l.strip_prefix("cargo::rustc-env=")
                .or_else(|| l.strip_prefix("cargo:rustc-env="))
        })
        .filter_map(|kv| kv.split_once('=').map(|(k, _)| k.trim().to_string()))
        .filter(|k| !k.is_empty())
        .collect()
}

/// The part of the client's environment `env` a peer gets: the key's allowlist, the
/// manifest's `env_deps`, the variables cargo sets for rustc and the config's `allow`; never
/// the jobserver, wrapper or `MMRC_*` variables, but for an `MMRC_*` one a build script set for
/// rustc (`by_script`). Everything else stays home.
pub fn env_for_peer(
    env: &[(String, String)],
    env_deps: &[String],
    allow: &[String],
    by_script: &[String],
) -> Vec<(String, String)> {
    env.iter()
        .filter(|(k, _)| {
            set_by_script(k, by_script)
                || (!stays_home(k)
                    && (crate::key::in_key_env(k, env)
                        || env_deps.contains(k)
                        || CARGO_SET.contains(&k.as_str())
                        || CARGO_SET_PREFIXES.iter().any(|p| k.starts_with(p))
                        || allow.contains(k)))
        })
        .cloned()
        .collect()
}

/// Where a remote job's results go as they arrive.
pub trait RemoteSink {
    /// The peer's `.rmeta`, at the client's `path`, with its `.d` text (client paths). It
    /// arrives only once rustc has exited 0 and every output passed the peer's scan,
    /// before the job's `Exit`, so after the artifact line that announced it.
    fn rmeta(&mut self, path: &Path, dep_info: &[u8], data: &[u8]) -> io::Result<()>;
    /// One stdout (`stdout`) or stderr line of the remote rustc, naming client paths; the caller
    /// buffers it until the job has succeeded.
    fn output_line(&mut self, stdout: bool, bytes: Vec<u8>);
    /// The job is getting somewhere (a frame arrived, or a blob chunk went out).
    fn progress(&mut self);
    /// The peer said `Ready`: its rustc starts (what came before was overhead: transfer, the
    /// job's view; the planner measures it). It had waited `queued` for its slot there.
    fn ready(&mut self, _queued: Duration) {}
    /// How much longer than any job this one may wait for a slot there before it is taken back.
    fn may_queue(&self) -> Duration {
        Duration::ZERO
    }
    /// The remote rustc exited 0 (what follows, until `run` returns, is overhead too).
    fn exited(&mut self) {}
    /// The peer's rustc exited with `code`, not 0: all its output came before.
    fn failed(&mut self, _code: i32) {}
    /// Bytes received from the peer so far in this job's session (each frame;
    /// notices).
    fn received(&mut self, _bytes: u64) {}
    /// Its outputs are on their way back: `got` of `of` plaintext bytes came so far.
    fn bringing(&mut self, _got: u64, _of: u64) {}
    /// Whoever wanted the compile is gone: asked at each frame and each blob
    /// chunk; once true it must stay true. The job is then cancelled.
    fn cancelled(&mut self) -> bool {
        false
    }
    /// Whether the job may send the peer a frame of `plain` bytes of its inputs now; waits a
    /// little for it. Asked again until it may.
    fn turn(&mut self, _plain: u64) -> bool {
        true
    }
    /// A frame of `plain` bytes of inputs, `wire` on the wire, was handed over, which took
    /// `took`.
    fn sent(&mut self, _plain: u64, _wire: u64, _took: Duration) {}
    /// Nothing to send for now; `arrived`: the peer answered to all that was.
    fn rests(&mut self, _arrived: bool) {}
    /// The peer lacks `blobs`, each with about the bytes it comes to. False gives the job up:
    /// sending them isn't worth it.
    fn needs(&mut self, _blobs: &[(Digest, u64)]) -> bool {
        true
    }
}

/// Error codes rustc gives for what a compile lacks rather than what its code says: a crate,
/// a module's file or a library it could not find or load.
const ENVIRONMENT_CODES: &[&str] = &[
    "E0152", "E0455", "E0458", "E0459", "E0460", "E0461", "E0462", "E0463", "E0464", "E0514",
    "E0519", "E0523", "E0583", "E0786",
];

/// Words in an error's message that say the compile lacked something here or there (a file,
/// a variable, a tool) or broke, not what its code says.
const ENVIRONMENT_WORDS: &[&str] = &[
    "couldn't read",
    "couldn't find",
    "could not find",
    "No such file",
    "os error",
    "not defined at compile time",
    "environment variable",
    "linking with",
    "linker",
    "could not exec",
    "unable to",
    "error writing",
    "error reading",
    "Permission denied",
    "Too many open files",
    "No space",
    "panicked",
    "proc macro",
    "proc-macro",
    "internal compiler error",
    "out of memory",
];

/// Whether a JSON diagnostic `v` of a compile run in `cwd` with environment `env` is an error
/// for something the compile lacked that it lacks here too, so a compile here gives it as well:
/// a variable `env!` reads that `env` does not set, a file `include_*!` or `#[path]` names
/// (relative to `cwd`) that does not exist here, a module none of whose candidate files (the
/// help's) exists here.
fn lacks_here_too(v: &serde_json::Value, cwd: &Path, env: &[(String, String)]) -> bool {
    let message = v["message"].as_str().unwrap_or_default();
    let quoted = |text: &str, before: &str, after: &str| {
        let rest = text.strip_prefix(before)?;
        let (name, tail) = rest.split_once('`')?;
        tail.starts_with(after).then(|| name.to_string())
    };
    let missing = |rel: &str| {
        !rel.is_empty()
            && matches!(std::fs::symlink_metadata(cwd.join(rel)), Err(e) if e.kind() == io::ErrorKind::NotFound)
    };
    if let Some(name) = quoted(
        message,
        "environment variable `",
        " not defined at compile time",
    ) {
        return lookup(env, &name).is_none();
    }
    if let Some(path) = quoted(message, "couldn't read `", ": No such file or directory") {
        return missing(&path);
    }
    if v["code"]["code"].as_str() == Some("E0583") {
        // `to create the module `m`, create file "src/m.rs" or "src/m/mod.rs"`
        let candidates: Vec<String> = (v["children"].as_array().into_iter().flatten())
            .filter_map(|c| c["message"].as_str())
            .filter(|m| m.starts_with("to create the module"))
            .flat_map(|m| m.split('"').skip(1).step_by(2).map(str::to_string))
            .collect();
        return !candidates.is_empty() && candidates.iter().all(|c| missing(c));
    }
    false
}

/// Whether rustc's stderr `lines` (JSON diagnostics as cargo asks for them, or rustc's
/// human-readable text) of a compile run in `cwd` with environment `env` (the client's) hold
/// compile errors and nothing that says the compile lacked something or broke that a compile
/// here would not: at least one error, every error with an error code that is not one of
/// [`ENVIRONMENT_CODES`] or a lint's name (a lint denied, `-D warnings`) or one for what the
/// compile lacked that it lacks here too ([`lacks_here_too`]), and no other message, nor any
/// line that is not JSON, with one of [`ENVIRONMENT_WORDS`]. The closing "aborting due to"
/// error is not counted. An error without a code (`compile_error!`, a missing file or variable)
/// or a line that can't be read says nothing certain: false.
pub fn compile_errors_only(lines: &[Vec<u8>], cwd: &Path, env: &[(String, String)]) -> bool {
    let environmental = |text: &str| ENVIRONMENT_WORDS.iter().any(|w| text.contains(w));
    let mut errors = 0usize;
    for line in lines {
        let Ok(text) = std::str::from_utf8(line) else {
            return false;
        };
        let text = text.trim_end();
        if text.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
            // rustc's human-readable output: an `error[CODE]: ...` line per error.
            if environmental(text) {
                return false;
            }
            if let Some(rest) = text.strip_prefix("error") {
                match rest.strip_prefix('[').and_then(|r| r.split_once(']')) {
                    Some((code, _)) if !ENVIRONMENT_CODES.contains(&code) => errors += 1,
                    Some(_) => return false,
                    None if rest.starts_with(": aborting due to") => {}
                    None => return false,
                }
            }
            continue;
        };
        if v["$message_type"] != "diagnostic" {
            continue;
        }
        if v["level"].as_str().is_some_and(|l| l.starts_with("error"))
            && lacks_here_too(&v, cwd, env)
        {
            errors += 1;
            continue;
        }
        let message = v["message"].as_str().unwrap_or_default();
        let rendered = v["rendered"].as_str().unwrap_or_default();
        if environmental(message) || environmental(rendered) {
            return false;
        }
        let level = v["level"].as_str().unwrap_or_default();
        if !level.starts_with("error") {
            continue;
        }
        if message.starts_with("aborting due to") {
            continue;
        }
        match v["code"]["code"].as_str() {
            Some(code) if !ENVIRONMENT_CODES.contains(&code) => errors += 1,
            _ => return false,
        }
    }
    errors > 0
}

/// How a remote job ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteResult {
    /// Every output is in the local store.
    Success { outputs: Vec<RemoteOutput> },
    /// The class for stats, and the text for the log.
    Failed(FallbackReason, String),
    /// Not run, not a failure: the peer needs more than `remote_max_ship_mb` of the inputs
    /// shipped, so the unit stays here for [`TOO_MUCH_FOR`]. Build it locally.
    LocalOnly,
    /// Not run, not a failure: the peer has compiles of its own queued, or its store takes
    /// nothing new (`Refuse(Busy)`). Build it locally; counted in `remote_busy`.
    Busy,
    /// Not run, not a failure: what the peer lacks takes longer to send than the compile saves
    /// ([`RemoteSink::needs`]). Build it locally.
    NotWorth,
    /// Given up because [`RemoteSink::cancelled`] said so: nobody wants the compile any more.
    Cancelled,
}

impl RemoteResult {
    /// One word for how it ended (the debug log).
    pub fn word(&self) -> &'static str {
        match self {
            RemoteResult::Success { .. } => "success",
            RemoteResult::Failed(reason, _) => reason.as_str(),
            RemoteResult::LocalOnly => "local only",
            RemoteResult::Busy => "busy",
            RemoteResult::NotWorth => "too much to send",
            RemoteResult::Cancelled => "cancelled",
        }
    }
}

/// Where a remote job's time went, from the client's side.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Phases {
    /// From sending the job to the peer's `Ready`: the blobs it needed, its view and queue.
    pub ship: Duration,
    /// Bytes the session sent while sending the blobs (encoded, framed).
    pub shipped: u64,
    /// Plaintext bytes of the blobs sent.
    pub shipped_plain: u64,
    /// Of `ship`, the time spent sending them.
    pub sending: Duration,
    /// From `Ready` to the `Outputs` list: the compile, the peer's scan and store.
    pub wait: Duration,
    /// Of `wait`, from `Ready` to rustc's exit.
    pub compile: Duration,
    /// Pulling the outputs the store lacked.
    pub receive: Duration,
    /// Output bytes received (encoded, framed): the streamed rmeta and the pulled blobs.
    pub received: u64,
    /// Plaintext bytes of the outputs received.
    pub received_plain: u64,
    /// Of `received`, the pulled blobs' (what `receive` timed).
    pub pulled: u64,
    /// The level the peer was asked to send at.
    pub level: i8,
}

/// `d` in milliseconds, one decimal: `12.3ms`.
pub fn ms(d: Duration) -> String {
    format!("{:.1}ms", d.as_secs_f64() * 1e3)
}

/// `bytes` over `d` as a speed ([`mb_per_s`]), 0 for no time.
pub fn rate(bytes: u64, d: Duration) -> String {
    let s = d.as_secs_f64();
    mb_per_s(if s > 0.0 { bytes as f64 / s } else { 0.0 })
}

/// `b` bytes a second in MB/s (10^6 bytes): `112 MB/s`, below 10 with a decimal (`0.7 MB/s`:
/// a slow link does move something).
pub fn mb_per_s(b: f64) -> String {
    let mb = b / 1e6;
    if mb < 9.95 {
        format!("{mb:.1} MB/s")
    } else {
        format!("{mb:.0} MB/s")
    }
}

/// Bytes of stdout and stderr a remote rustc may print in all: past them the job fails, and
/// the unit is built here.
pub const MAX_REMOTE_OUTPUT: u64 = 64 << 20;
/// A job that waits on the peer, its inputs sent, for this many silence limits is taken back.
const QUEUED_SILENCES: u32 = 2;

/// How [`drive`] ends without failing.
enum Ended {
    Outputs(Vec<RemoteOutput>),
    LocalOnly,
    Busy,
    NotWorth,
}

/// Why a job failed: the reason for stats, the text for the log, and whether the session
/// broke (another one may go on with the job).
#[derive(Debug)]
struct Fail {
    reason: FallbackReason,
    text: String,
    transient: bool,
}

impl From<(FallbackReason, String)> for Fail {
    fn from((reason, text): (FallbackReason, String)) -> Fail {
        Fail {
            reason,
            text,
            transient: false,
        }
    }
}

/// An I/O error on the session: no frame in time is `Silence`, anything else `Transfer`;
/// either is transient.
fn io_fail(e: io::Error, doing: &str) -> Fail {
    let reason = match e.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => FallbackReason::Silence,
        _ => FallbackReason::Transfer,
    };
    Fail {
        reason,
        text: format!("{doing}: {e}"),
        transient: true,
    }
}

/// Run `p` over `session` (a job session, already welcomed): send the job and the blobs the peer
/// needs (re-hashed as they are read: a file changed since `prepare` fails the job), take the
/// output as it streams into `sink`, and on success pull the outputs the local `store` lacks.
/// Nothing from the peer for `silence` fails the job; the session is then poisoned (drop it).
/// The outputs are not held against eviction once it returns: a caller that stores them uses
/// [`run_held`].
pub fn run(
    session: &mut Session,
    p: &Prepared,
    store: &Store,
    silence: Duration,
    sink: &mut dyn RemoteSink,
) -> RemoteResult {
    let mut phases = Phases::default();
    run_held(
        session,
        p,
        store,
        &mut store.pending(&[]),
        silence,
        sink,
        &mut phases,
    )
}

/// [`run`], holding the outputs' blobs in `held` (a guard on `store`) from before they are
/// looked for: the caller keeps it until their entry is stored, so no eviction pass deletes
/// them first. `phases` gets where the time went.
pub fn run_held(
    session: &mut Session,
    p: &Prepared,
    store: &Store,
    held: &mut PendingGuard<'_>,
    silence: Duration,
    sink: &mut dyn RemoteSink,
    phases: &mut Phases,
) -> RemoteResult {
    ended(
        drive(session, p, store, held, silence, sink, phases, None),
        session,
        p,
        sink,
    )
}

/// What [`drive`]'s end makes of the job.
fn ended(
    ended: Result<Ended, Fail>,
    session: &mut Session,
    p: &Prepared,
    sink: &mut dyn RemoteSink,
) -> RemoteResult {
    if ended.is_err() && sink.cancelled() {
        let _ = session.send(&PeerMsg::Cancel);
        return RemoteResult::Cancelled;
    }
    // A job given up ends on the peer too (one that runs on after its session ends).
    if ended.is_err() && p.spec.job != [0; 16] {
        let _ = session.send(&PeerMsg::Cancel);
    }
    match ended {
        Ok(Ended::Outputs(outputs)) => match missing_output(&p.expected, &outputs) {
            None => RemoteResult::Success { outputs },
            Some(lost) => {
                let text = format!("the peer's outputs lack {}", lost.display());
                crate::log::limited("remote_incomplete", |n| {
                    tracing::warn!(
                        "a remote job succeeded incompletely, building locally: {text}{}",
                        crate::log::more(n)
                    )
                });
                RemoteResult::Failed(FallbackReason::Scan, text)
            }
        },
        Ok(Ended::LocalOnly) => RemoteResult::LocalOnly,
        Ok(Ended::Busy) => RemoteResult::Busy,
        Ok(Ended::NotWorth) => RemoteResult::NotWorth,
        Err(f) => RemoteResult::Failed(f.reason, f.text),
    }
}

/// The first of `expected` (the unit's outputs) that `outputs` (a `Success` reply's)
/// lacks, compared by path components.
fn missing_output<'a>(expected: &'a [PathBuf], outputs: &[RemoteOutput]) -> Option<&'a Path> {
    expected
        .iter()
        .find(|e| !outputs.iter().any(|o| Path::new(&o.path) == e.as_path()))
        .map(PathBuf::as_path)
}

/// How a job goes on when its session breaks: a new session from `dial`, after a backoff,
/// at most [`RETRIES`] times per phase without getting further, and not past `give_up`.
pub struct Redial<'a> {
    pub dial: &'a mut dyn FnMut() -> io::Result<Session>,
    /// Past this, a job still sent or compiling is given up (it compiles here). One that
    /// compiled is not: only its outputs are left to bring.
    pub give_up: Option<Instant>,
    /// Called before each wait for a new session, but not before the first one after a session
    /// that ended rather than went silent: its peer may well answer at once. True gives the job
    /// up.
    pub hedge: &'a mut dyn FnMut() -> bool,
    /// Sessions opened after the first.
    pub redialed: u32,
    /// The bytes the sessions before the last one sent and received.
    pub carried: (u64, u64),
    /// The job was given up after a session broke.
    pub lost: bool,
}

/// How long a job session may stay silent before it is taken as broken: 8 times the path's
/// p90 round trip, at least 3 s and 3 heartbeats, at most `most`; `most` without a round trip
/// measured.
pub fn silence_for(rtt_p90: Option<Duration>, heartbeat: Duration, most: Duration) -> Duration {
    let Some(rtt) = rtt_p90 else {
        return most;
    };
    (rtt * 8)
        .max(Duration::from_secs(3))
        .max(heartbeat * 3)
        .min(most)
}

/// New sessions a job tries per phase, without getting further, before it is given up.
pub const RETRIES: u32 = 4;
/// A session that brought this much got the job further, whatever ended it.
const FURTHER: u64 = 1 << 20;
/// The first backoff before a new session, doubled each time up to [`BACKOFF_MAX`].
pub const BACKOFF: Duration = Duration::from_millis(200);
pub const BACKOFF_MAX: Duration = Duration::from_secs(5);

/// The wait before try `n` (from 1): a random part of [`BACKOFF`] doubled `n - 1` times, at
/// most [`BACKOFF_MAX`].
pub fn backoff(n: u32) -> Duration {
    let top = BACKOFF
        .saturating_mul(1 << n.saturating_sub(1).min(16))
        .min(BACKOFF_MAX);
    let mut b = [0u8; 4];
    let _ = getrandom::getrandom(&mut b);
    top.mul_f64(f64::from(u32::from_le_bytes(b)) / f64::from(u32::MAX))
}

/// [`run_held`] that goes on over a new session when one breaks ([`Redial`]): before
/// `Ready` the job is sent again (the peer asks only for the bytes it lacks), after it the
/// job is taken up with `Reattach` and its outputs pulled from where they stopped.
#[allow(clippy::too_many_arguments)]
pub fn run_resumable(
    session: &mut Session,
    p: &Prepared,
    store: &Store,
    held: &mut PendingGuard<'_>,
    silence: Duration,
    sink: &mut dyn RemoteSink,
    phases: &mut Phases,
    redial: &mut Redial<'_>,
) -> RemoteResult {
    ended(
        drive(session, p, store, held, silence, sink, phases, Some(redial)),
        session,
        p,
        sink,
    )
}

/// What a job got over the sessions it ran on so far.
#[derive(Default)]
struct Got {
    ready: bool,
    exited: bool,
    rmeta: bool,
    outputs: Option<Vec<RemoteOutput>>,
    stdout_lines: u64,
    stderr_lines: u64,
    printed: u64,
    /// The streamed rmeta (its client path and bytes), stored from here rather than pulled
    /// again once the outputs name it.
    streamed: Option<(String, Vec<u8>)>,
    /// The rmeta being streamed: its client path, `.d`, size and the bytes so far.
    streaming: Option<(String, Vec<u8>, u64, Vec<u8>)>,
}

/// Where a job is: what a retry goes on with.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    Ship,
    Compile,
    Pull,
}

impl Got {
    fn phase(&self) -> Phase {
        match (self.ready, &self.outputs) {
            (false, _) => Phase::Ship,
            (true, None) => Phase::Compile,
            (true, Some(_)) => Phase::Pull,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn drive(
    session: &mut Session,
    p: &Prepared,
    store: &Store,
    held: &mut PendingGuard<'_>,
    silence: Duration,
    sink: &mut dyn RemoteSink,
    phases: &mut Phases,
    mut redial: Option<&mut Redial<'_>>,
) -> Result<Ended, Fail> {
    let began = Instant::now();
    phases.level = p.spec.wire.level;
    // The earlier versions named stay here until the outputs are.
    held.hold(&p.spec.earlier.iter().map(|(_, d)| *d).collect::<Vec<_>>());
    let mut got = Got::default();
    let mut tries = 0u32;
    let mut failed_in = None;
    loop {
        // Once the job broke, waiting on it is bounded by the give-up time.
        let until = (redial.as_deref())
            .filter(|r| r.redialed > 0)
            .and_then(|r| r.give_up);
        let before = session.bytes().1;
        let f = match attempt(
            session, p, store, held, silence, sink, phases, &mut got, began, until,
        ) {
            Err(f) if f.transient && p.spec.job != [0; 16] => f,
            other => return other,
        };
        let Some(r) = redial.as_deref_mut() else {
            return Err(f);
        };
        let phase = got.phase();
        let came = session.bytes().1 - before;
        if failed_in != Some(phase) || came >= FURTHER {
            failed_in = Some(phase);
            tries = 0;
        }
        let ended = f.reason != FallbackReason::Silence;
        loop {
            tries += 1;
            let late = phase != Phase::Pull && r.give_up.is_some_and(|t| Instant::now() >= t);
            let first = tries == 1 && ended;
            if tries > RETRIES || late || sink.cancelled() || (!first && (r.hedge)()) {
                r.lost = true;
                return Err(f);
            }
            std::thread::sleep(backoff(tries));
            match (r.dial)() {
                Ok(s) => {
                    let (sent, received) = session.bytes();
                    r.carried = (r.carried.0 + sent, r.carried.1 + received);
                    *session = s;
                    r.redialed += 1;
                    break;
                }
                Err(e) => tracing::debug!("job {}: a new session: {e}", p.spec.id()),
            }
        }
        tracing::debug!(
            "job {}: going on over a new session ({:?}): {}",
            p.spec.id(),
            phase,
            f.text
        );
    }
}

/// One session's part of [`drive`]: from where `got` says, to the end.
#[allow(clippy::too_many_arguments)]
fn attempt(
    session: &mut Session,
    p: &Prepared,
    store: &Store,
    held: &mut PendingGuard<'_>,
    silence: Duration,
    sink: &mut dyn RemoteSink,
    phases: &mut Phases,
    got: &mut Got,
    began: Instant,
    until: Option<Instant>,
) -> Result<Ended, Fail> {
    // A `Job` (not a `Reattach`) asked for the outputs pushed after `Outputs`.
    let asked_push = !got.ready && p.spec.push;
    if got.ready {
        session
            .send(&PeerMsg::Reattach {
                job: p.spec.job,
                stdout_from: got.stdout_lines,
                stderr_from: got.stderr_lines,
            })
            .map_err(|e| io_fail(e, "taking the job up again"))?;
        match next(session, silence, sink)? {
            PeerReply::Ready { .. } => {}
            PeerReply::Refuse(r) => {
                return Err(Fail::from((FallbackReason::Transfer, r.to_string())));
            }
            other => return Err(unexpected(&other, "on a reattach")),
        }
    } else {
        session
            .send(&PeerMsg::Job(p.spec.clone()))
            .map_err(|e| io_fail(e, "sending the job"))?;
        // The inputs sent so far: one the peer asks for again goes plain.
        let mut tried = HashSet::new();
        if !p.spec.ahead.is_empty() {
            let list: Vec<(Digest, u64)> = p.spec.ahead.iter().map(|d| (*d, 0)).collect();
            let sending = Instant::now();
            let before = session.bytes().0;
            let sent = send_blobs(session, p, &list, sink, (store, &mut tried));
            phases.shipped += session.bytes().0 - before;
            phases.sending += sending.elapsed();
            phases.shipped_plain += sent?;
        }
        // Heartbeats alone, its inputs sent, for `queued_max`: the job waits in the peer's
        // queue (or on another job's inputs there); it is taken back and compiles here.
        let queued_max = silence * QUEUED_SILENCES + sink.may_queue();
        let mut shipped_at = Instant::now();
        // What the peer had of the blobs sent ahead, until its first `Need`.
        let mut had: Option<Vec<Digest>> = None;
        let mut first_need = true;
        loop {
            let Some(reply) = next_by(session, silence, sink, Some(shipped_at + queued_max))?
            else {
                let _ = session.send(&PeerMsg::Cancel);
                return Ok(Ended::Busy);
            };
            sink.rests(true);
            match reply {
                PeerReply::Had(list) if first_need && had.is_none() => had = Some(list),
                PeerReply::Need(list) => {
                    if first_need {
                        first_need = false;
                        learn(p, had.as_deref().unwrap_or_default(), &list);
                    }
                    let need: u64 = list
                        .iter()
                        .filter_map(|(d, have)| Some((p.sources.get(d)?, have)))
                        .filter_map(|(f, have)| {
                            Some(std::fs::metadata(f).ok()?.len().saturating_sub(*have))
                        })
                        .sum();
                    if need > p.max_ship {
                        note_too_much(p, need);
                        let _ = session.send(&PeerMsg::Cancel);
                        return Ok(Ended::LocalOnly);
                    }
                    let left = to_send(p, &list);
                    if !sink.needs(&left) {
                        let _ = session.send(&PeerMsg::Cancel);
                        return Ok(Ended::NotWorth);
                    }
                    let sending = Instant::now();
                    let before = session.bytes().0;
                    let sent = send_blobs(session, p, &list, sink, (store, &mut tried));
                    phases.shipped += session.bytes().0 - before;
                    phases.sending += sending.elapsed();
                    phases.shipped_plain += sent?;
                    shipped_at = Instant::now();
                }
                PeerReply::Ready { queued_us } => {
                    sink.ready(Duration::from_micros(queued_us));
                    phases.ship = began.elapsed();
                    got.ready = true;
                    if let Some(h) = &p.holds {
                        h.add(p.spec.inputs.iter().map(|i| &i.digest));
                        h.job_reads(p.spec.inputs.iter().map(|i| &i.digest), Instant::now());
                        for i in p.spec.inputs.iter().filter(|i| i.size >= EARLIER_MIN) {
                            h.version(&i.path, i.digest);
                        }
                    }
                    break;
                }
                PeerReply::Refuse(Refusal::Busy) => {
                    // A peer refuses so what is over its own limit too.
                    let lacks: u64 = p.predicted.iter().map(|(_, size)| size).sum();
                    if lacks > p.max_ship {
                        note_too_much(p, lacks);
                        return Ok(Ended::LocalOnly);
                    }
                    return Ok(Ended::Busy);
                }
                PeerReply::Refuse(r @ Refusal::NoToolchain(_)) => {
                    return Err(Fail::from((FallbackReason::Toolchain, r.to_string())));
                }
                PeerReply::Refuse(r) => {
                    return Err(Fail::from((FallbackReason::Refuse, r.to_string())));
                }
                other => return Err(unexpected(&other, "before Ready")),
            }
        }
    }
    let print = |sink: &mut dyn RemoteSink, got: &mut Got, stdout: bool, b: Vec<u8>| {
        got.printed += b.len() as u64;
        if stdout {
            got.stdout_lines += 1;
        } else {
            got.stderr_lines += 1;
        }
        if got.printed > MAX_REMOTE_OUTPUT {
            return Err(Fail::from((
                FallbackReason::Transfer,
                format!("the remote rustc printed over {MAX_REMOTE_OUTPUT} bytes"),
            )));
        }
        sink.output_line(stdout, b);
        Ok(())
    };
    let outputs = loop {
        let Some(reply) = next_by(session, silence, sink, until)? else {
            let _ = session.send(&PeerMsg::Cancel);
            return Err(Fail {
                reason: FallbackReason::Silence,
                text: "the job broke and was not done by its give-up time".into(),
                transient: true,
            });
        };
        match reply {
            PeerReply::Stdout(b) => print(sink, got, true, b)?,
            PeerReply::Stderr(b) => print(sink, got, false, b)?,
            PeerReply::Rmeta { .. } | PeerReply::RmetaMore { .. } if got.rmeta => {}
            PeerReply::Rmeta {
                path,
                dep_info,
                size,
                enc,
                data,
            } => {
                if size > RMETA_MAX {
                    return Err(Fail::from((
                        FallbackReason::Transfer,
                        format!("a streamed rmeta of {size} bytes"),
                    )));
                }
                got.streaming = Some((path, dep_info, size, Vec::new()));
                rmeta_part(p, store, sink, phases, got, enc, data)?;
            }
            PeerReply::RmetaMore { enc, data } if got.streaming.is_some() => {
                rmeta_part(p, store, sink, phases, got, enc, data)?;
            }
            PeerReply::Exit { code: 0 } => {
                if !got.exited {
                    sink.exited();
                    phases.compile = began.elapsed() - phases.ship;
                    got.exited = true;
                }
            }
            PeerReply::Exit { code } => {
                sink.failed(code);
                return Err(Fail::from((
                    FallbackReason::Exit,
                    format!("the remote rustc exited with {code}"),
                )));
            }
            PeerReply::Outputs(list) if got.exited => break list,
            PeerReply::Refuse(r) => {
                return Err(Fail::from((FallbackReason::Refuse, r.to_string())));
            }
            PeerReply::Discarded(why) if got.exited => {
                return Err(Fail::from((FallbackReason::Scan, why)));
            }
            other => return Err(unexpected(&other, "while rustc ran")),
        }
    };
    let pushed = if asked_push {
        match next(session, silence, sink)? {
            PeerReply::Pushed(list) => list,
            other => return Err(unexpected(&other, "after Outputs")),
        }
    } else {
        Vec::new()
    };
    if let Some(h) = &p.holds {
        h.add(outputs.iter().map(|o| &o.digest));
        for o in outputs.iter().filter(|o| o.size >= EARLIER_MIN) {
            h.version(&o.path, o.digest);
        }
    }
    if got.outputs.is_none() {
        phases.wait = began.elapsed() - phases.ship;
        held.hold(&outputs.iter().map(|o| o.digest).collect::<Vec<_>>());
        if let Some((path, data)) = got.streamed.take()
            && let Some(o) =
                (outputs.iter()).find(|o| o.path == path && o.size == data.len() as u64)
            && !store.has_blob_sized(&o.digest, o.size)
        {
            // Verified against its digest as a pulled blob is: bytes that don't match it
            // store nothing, and the blob is pulled below.
            let _ = store
                .blob_writer(o.digest)
                .and_then(|mut w| w.write(&data).and_then(|()| w.finish()));
        }
        got.outputs = Some(outputs.clone());
    }
    // Asked at every frame here too.
    let coming = std::cell::Cell::new(0);
    let mut wanted = |bytes, got| {
        sink.received(bytes);
        sink.bringing(got, coming.get());
        sink.progress();
        !sink.cancelled()
    };
    if !pushed.is_empty() {
        let mut sized = Vec::with_capacity(pushed.len());
        for d in &pushed {
            let Some(o) = outputs.iter().find(|o| o.digest == *d) else {
                return Err(Fail::from((
                    FallbackReason::Transfer,
                    format!("the peer pushed blob {}, not an output", hex(d)),
                )));
            };
            sized.push((*d, o.size));
        }
        let taking = Instant::now();
        let before = session.bytes().1;
        coming.set(sized.iter().map(|(_, n)| n).sum());
        wanted(before, 0);
        let took = take_pushed(session, &sized, store, silence, &mut wanted);
        phases.receive += taking.elapsed();
        let moved = session.bytes().1 - before;
        phases.pulled += moved;
        phases.received += moved;
        phases.received_plain += *took.as_ref().unwrap_or(&0);
        took.map_err(|e| match e {
            PullError::Missing(d) => Fail::from((
                FallbackReason::Transfer,
                format!("the peer lost output blob {}", hex(&d)),
            )),
            PullError::Io(e) => io_fail(e, "taking the pushed outputs"),
        })?;
    }
    cut_members(store, &outputs);
    // Members of an output not here yet are cut once it is.
    let mut missing: Vec<(Digest, u64)> = Vec::new();
    for o in &outputs {
        let later = o.within.is_some_and(|(base, _)| {
            !store.has_blob(&base) && outputs.iter().any(|b| b.digest == base)
        });
        if !later
            && !store.has_blob_sized(&o.digest, o.size)
            && !missing.iter().any(|(d, _)| *d == o.digest)
        {
            missing.push((o.digest, o.size));
        }
    }
    for pass in 0..2 {
        if pass == 1 {
            cut_members(store, &outputs);
            missing.clear();
            for o in &outputs {
                if !store.has_blob_sized(&o.digest, o.size)
                    && !missing.iter().any(|(d, _)| *d == o.digest)
                {
                    missing.push((o.digest, o.size));
                }
            }
        }
        if missing.is_empty() {
            continue;
        }
        let pulling = Instant::now();
        let before = session.bytes().1;
        coming.set(missing.iter().map(|(_, n)| n).sum());
        wanted(before, 0);
        let pulled = pull_while(session, &missing, store, silence, p.spec.wire, &mut wanted);
        phases.receive += pulling.elapsed();
        let moved = session.bytes().1 - before;
        phases.pulled += moved;
        phases.received += moved;
        phases.received_plain += *pulled.as_ref().unwrap_or(&0);
        pulled.map_err(|e| match e {
            PullError::Missing(d) => Fail::from((
                FallbackReason::Transfer,
                format!("the peer lost output blob {}", hex(&d)),
            )),
            PullError::Io(e) => io_fail(e, "pulling the outputs"),
        })?;
    }
    // The `.d` of every unit, with or without a streamed rmeta (a binary has
    // none), before its outputs are taken. One the peer did not send is a missing output
    // ([`run`]).
    if let Some(d) = &p.dep_info
        && let Some(o) = outputs.iter().find(|o| Path::new(&o.path) == d.as_path())
    {
        let mut text = Vec::new();
        store
            .open_blob(&o.digest)
            .and_then(|mut f| io::Read::read_to_end(&mut f, &mut text))
            .map_err(|e| {
                Fail::from((
                    FallbackReason::Transfer,
                    format!("reading the peer's .d: {e}"),
                ))
            })?;
        read_alike(p, &text)?;
    }
    // Every output is here: a session that breaks now takes nothing from them.
    if let Err(e) = session.send(&PeerMsg::Done) {
        tracing::debug!("job {}: ending it: {e}", p.spec.id());
    }
    Ok(Ended::Outputs(outputs))
}

/// Teach `p.holds` how well `p.predicted` named what the peer lacked: of the blobs sent ahead,
/// those it `had` not; of the rest, those in its first `need`.
fn learn(p: &Prepared, had: &[Digest], need: &[(Digest, u64)]) {
    let Some(h) = &p.holds else {
        return;
    };
    let ahead: HashSet<&Digest> = p.spec.ahead.iter().collect();
    let had: HashSet<&Digest> = had.iter().collect();
    let need: HashSet<&Digest> = need.iter().map(|(d, _)| d).collect();
    let predicted: u64 = p.predicted.iter().map(|(_, n)| n).sum();
    let lacked: u64 = (p.predicted.iter())
        .filter(|(d, _)| {
            if ahead.contains(d) {
                !had.contains(d)
            } else {
                need.contains(d)
            }
        })
        .map(|(_, n)| n)
        .sum();
    h.learn(predicted, lacked);
}

/// Take the next part of the rmeta being streamed (`got.streaming`), decoded against the
/// earlier version in `store` if it came so; once it is whole, check its `.d` and hand it to
/// `sink`.
fn rmeta_part(
    p: &Prepared,
    store: &Store,
    sink: &mut dyn RemoteSink,
    phases: &mut Phases,
    got: &mut Got,
    enc: Enc,
    data: Vec<u8>,
) -> Result<(), Fail> {
    phases.received += data.len() as u64;
    let Some((path, dep_info, size, mut whole)) = got.streaming.take() else {
        return Ok(());
    };
    let base = |d: &Digest, at: u64, len: u64| -> io::Result<Vec<u8>> {
        let mut r = store.open_blob(d)?;
        r.skip(at)?;
        let mut out = Vec::new();
        io::Read::read_to_end(&mut io::Read::take(&mut r, len), &mut out)?;
        Ok(out)
    };
    let part = xfer::decode_against(enc, data, BLOB_CHUNK as u64, &base)
        .map_err(|e| io_fail(e, "decoding the streamed rmeta"))?;
    if whole.len() as u64 + part.len() as u64 > size {
        return Err(Fail::from((
            FallbackReason::Transfer,
            format!("the streamed {path} is over its {size} bytes"),
        )));
    }
    whole.extend_from_slice(&part);
    if (whole.len() as u64) < size {
        // Such parts could follow one another without end.
        if part.is_empty() {
            return Err(Fail::from((
                FallbackReason::Transfer,
                format!("an empty part of the streamed {path}"),
            )));
        }
        got.streaming = Some((path, dep_info, size, whole));
        return Ok(());
    }
    // Checked before anyone can take it.
    read_alike(p, &dep_info)?;
    sink.rmeta(Path::new(&path), &dep_info, &whole)
        .map_err(|e| {
            Fail::from((
                FallbackReason::Transfer,
                format!("taking the streamed {path}: {e}"),
            ))
        })?;
    phases.received_plain += whole.len() as u64;
    got.rmeta = true;
    got.streamed = Some((path, whole));
    Ok(())
}

/// Store each of `outputs` that is [`RemoteOutput::within`] another the store holds, cut
/// from it: what does not hash to its digest stores nothing (it is pulled).
fn cut_members(store: &Store, outputs: &[RemoteOutput]) {
    for o in outputs {
        let Some((base, offset)) = o.within else {
            continue;
        };
        if store.has_blob_sized(&o.digest, o.size) || !store.has_blob(&base) {
            continue;
        }
        let cut = (|| -> io::Result<()> {
            let mut r = store.open_blob(&base)?;
            io::copy(&mut io::Read::take(&mut r, offset), &mut io::sink())?;
            let mut r = io::Read::take(r, o.size);
            let mut w = store.blob_writer(o.digest)?;
            let mut buf = vec![0u8; 1 << 20];
            loop {
                let n = io::Read::read(&mut r, &mut buf)?;
                if n == 0 {
                    break;
                }
                w.write(&buf[..n])?;
            }
            w.finish()
        })();
        if let Err(e) = cut {
            tracing::debug!("{} from its rlib: {e}", o.path);
        }
    }
}

/// The next frame that is not a heartbeat.
fn next(
    session: &mut Session,
    silence: Duration,
    sink: &mut dyn RemoteSink,
) -> Result<PeerReply, Fail> {
    next_by(session, silence, sink, None).map(|r| r.expect("no deadline"))
}

/// [`next`]; `None` once a heartbeat comes at or after `deadline`.
fn next_by(
    session: &mut Session,
    silence: Duration,
    sink: &mut dyn RemoteSink,
    deadline: Option<Instant>,
) -> Result<Option<PeerReply>, Fail> {
    loop {
        let r = session
            .recv(silence)
            .map_err(|e| io_fail(e, "waiting for the peer"))?;
        sink.received(session.bytes().1);
        sink.progress();
        if sink.cancelled() {
            return Err(Fail::from((
                FallbackReason::Connect,
                "the compile is no longer wanted".into(),
            )));
        }
        if r != PeerReply::Heartbeat {
            return Ok(Some(r));
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok(None);
        }
    }
}

fn unexpected(r: &PeerReply, when: &str) -> Fail {
    let what = match r {
        PeerReply::Blob { digest, .. } => format!("Blob({})", hex(digest)),
        PeerReply::Rmeta { path, .. } => format!("Rmeta({path})"),
        other => format!("{other:?}"),
    };
    Fail::from((
        FallbackReason::Transfer,
        format!("unexpected {what} {when}"),
    ))
}

/// About how many bytes each of `list` (an input, and the bytes of it the peer has) comes to: a
/// quarter of one sent against an earlier version the peer holds.
pub fn to_send(p: &Prepared, list: &[(Digest, u64)]) -> Vec<(Digest, u64)> {
    let sizes: HashMap<&Digest, u64> = p.spec.inputs.iter().map(|i| (&i.digest, i.size)).collect();
    let against: HashSet<&Digest> = p.bases.iter().map(|(d, _)| d).collect();
    (list.iter())
        .filter_map(|(d, have)| {
            let left = sizes.get(d)?.saturating_sub(*have);
            Some((*d, if against.contains(d) { left / 4 } else { left }))
        })
        .collect()
}

/// Send the inputs the peer needs, `list` (each with the bytes of it the peer has), each from
/// its file, hashing it as it is read: a file that no longer hashes to its digest (or is gone)
/// has its last frame not sent, and the job fails as `Changed`. Parts go against what the peer
/// holds ([`note_bases`], and the rmetas of `list` sent before an rlib), read from `store`,
/// unless a blob of `list` is among `tried` (sent before: the peer dropped it); each blob sent
/// joins `tried`. Returns the plaintext bytes sent.
fn send_blobs(
    session: &mut Session,
    p: &Prepared,
    list: &[(Digest, u64)],
    sink: &mut dyn RemoteSink,
    (store, tried): (&Store, &mut HashSet<Digest>),
) -> Result<u64, Fail> {
    let mut paths = Vec::with_capacity(list.len());
    for (d, _) in list {
        let path = p.sources.get(d).ok_or_else(|| {
            (
                FallbackReason::Transfer,
                format!("the peer asked for blob {}, not an input", hex(d)),
            )
        })?;
        paths.push(path.clone());
    }
    let again = list.iter().any(|(d, _)| tried.contains(d));
    tried.extend(list.iter().map(|(d, _)| *d));
    let bases = crate::remote::basis::StoreBases::from_files(
        vec![store],
        list,
        &paths,
        &p.held_bases,
        &p.bases,
    )
    .holding_files(&p.held_files);
    let level = |profile| match (p.level, p.policy) {
        (Some(l), _) => l.clamp(0, xfer::LEVEL_MAX),
        (None, Some(pol)) => xfer::choose_level_here(&pol, profile),
        (None, None) => 0,
    };
    let enc = Encoding {
        level: &level,
        threads: p.policy.map_or(1, |pol| pol.sender_cores as usize),
        bases: (!again).then_some(&bases as &dyn xfer::Bases),
    };
    let sent = xfer::send(
        list,
        &mut |i| {
            let f = std::fs::File::open(&paths[i])?;
            Ok(Some(Box::new(f) as Box<dyn io::Read>))
        },
        true,
        &enc,
        &mut |frame| {
            let plain = frame.plain_len();
            let Some(m) = PeerMsg::of_frame(frame) else {
                return Ok(());
            };
            // Before each frame, so that a unit worth more passes here.
            loop {
                let mine = sink.turn(plain);
                sink.progress();
                if sink.cancelled() {
                    return Err(io::Error::other("the compile is no longer wanted"));
                }
                if mine {
                    break;
                }
            }
            let (began, before) = (Instant::now(), session.bytes().0);
            session.send(&m)?;
            sink.sent(plain, session.bytes().0 - before, began.elapsed());
            sink.progress();
            Ok(())
        },
    );
    sink.rests(false);
    let path_of = |d: &Digest| {
        let i = list.iter().position(|(x, _)| x == d).unwrap_or(0);
        paths[i].display().to_string()
    };
    match sent {
        Ok(moved) => Ok(moved.plain),
        Err(SendError::Changed(d)) => Err(Fail::from((
            FallbackReason::Changed,
            format!("{} changed since the job was prepared", path_of(&d)),
        ))),
        Err(SendError::Read(d, e)) => Err(Fail::from((
            FallbackReason::Changed,
            format!("reading {}: {e}", path_of(&d)),
        ))),
        Err(SendError::Emit(e)) => Err(io_fail(e, "sending inputs")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key::Roots;
    use std::ffi::OsString;

    /// The unit for `argv` run in `cwd` as the wrapper sends it: the exact remap prefix for
    /// [`tc`] first.
    fn unit_in(cwd: &Path, argv: &[&str], env: &[(&str, &str)]) -> Unit {
        let argv: Vec<String> = argv.iter().map(|a| a.to_string()).collect();
        let raw = unit_raw(cwd, &argv, env);
        let mut v = prefix(&raw, &tc());
        v.extend(argv);
        unit_raw(cwd, &v, env)
    }

    /// The wrapper's exact remap prefix for `unit` and `tc` ([`crate::key::wrapper_remaps`]).
    fn prefix(unit: &Unit, tc: &Toolchain) -> Vec<String> {
        let hash = Some(tc.commit.as_str()).filter(|h| crate::toolchain::is_commit_hash(h));
        crate::key::wrapper_remaps(&unit.args, &unit.roots, Some(&tc.sysroot), hash)
            .into_iter()
            .map(|(from, to)| format!("--remap-path-prefix={}={to}", s(&from)))
            .collect()
    }

    /// The unit for exactly `argv` run in `cwd`.
    fn unit_raw(cwd: &Path, argv: &[String], env: &[(&str, &str)]) -> Unit {
        let os: Vec<OsString> = argv.iter().map(OsString::from).collect();
        let mut args = crate::args::parse(&os, cwd).unwrap();
        args.target_cfg = Some(std::sync::Arc::new(
            crate::toolchain::TargetCfg::parse("target_os=\"macos\"\ntarget_vendor=\"apple\"\n")
                .unwrap(),
        ));
        let env: Vec<(String, String)> = env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let roots = Roots::of(&args, &env);
        Unit {
            args,
            tools: vec![PathBuf::from("rustc")],
            env,
            roots,
            prekey: [0; 32],
            tc: std::sync::Arc::new(tc()),
        }
    }

    fn tc() -> Toolchain {
        Toolchain {
            fingerprint: [1; 32],
            cross_base: [0; 32],
            link_tools: [0; 32],
            host: "aarch64-apple-darwin".into(),
            release: "1.100.1".into(),
            commit: "c".into(),
            sysroot: PathBuf::from("/sysroot"),
        }
    }

    fn vars(kv: &[(&str, &str)]) -> Vec<(String, String)> {
        kv.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn names(env: &[(String, String)]) -> Vec<&str> {
        let mut v: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        v.sort_unstable();
        v
    }

    #[test]
    fn build_script_env_read_from_its_output() {
        let t = tempfile::tempdir().unwrap();
        let out = t.path().join("build/app-1a2b/out");
        std::fs::create_dir_all(&out).unwrap();
        assert!(build_script_env(&out).is_empty(), "no output yet");
        std::fs::write(
            out.parent().unwrap().join("output"),
            "cargo:rerun-if-changed=build.rs\ncargo:rustc-env=BUILD_TRIPLE=aarch64-apple-darwin\n\
             cargo::rustc-env=GIT_HASH=abc=def\ncargo:rustc-cfg=feature_x\ncargo:warning=env=1\n",
        )
        .unwrap();
        assert_eq!(build_script_env(&out), ["BUILD_TRIPLE", "GIT_HASH"]);
    }

    /// A JSON diagnostic line as rustc writes it for cargo.
    fn diag(level: &str, code: Option<&str>, message: &str) -> Vec<u8> {
        let code = code.map_or(
            serde_json::Value::Null,
            |c| serde_json::json!({ "code": c }),
        );
        let v = serde_json::json!({
            "$message_type": "diagnostic",
            "message": message,
            "code": code,
            "level": level,
            "rendered": format!("{level}: {message}\n"),
        });
        let mut b = serde_json::to_vec(&v).unwrap();
        b.push(b'\n');
        b
    }

    /// Compile errors of the code itself (an error code, a denied lint) are a result; an error
    /// that says the compile lacked a file, a variable or a crate, one without a code, or a
    /// crash is not, nor is output without an error.
    #[test]
    fn compile_errors_told_from_what_the_compile_lacked() {
        let abort = diag("error", None, "aborting due to 1 previous error");
        // Here, the variable is set, the file and the module's file exist.
        let td = tempfile::tempdir().unwrap();
        let cwd = td.path();
        std::fs::create_dir_all(cwd.join("src/native")).unwrap();
        std::fs::create_dir_all(cwd.join("docs")).unwrap();
        std::fs::write(cwd.join("docs/pages.json"), "{}").unwrap();
        std::fs::write(cwd.join("src/native.rs"), "").unwrap();
        let env = vars(&[("APP_NOQ", "1")]);
        let ok = |lines: &[Vec<u8>]| compile_errors_only(lines, cwd, &env);
        assert!(ok(&[
            diag("warning", Some("unused_variables"), "unused variable: `x`"),
            diag("error", Some("E0308"), "mismatched types"),
            abort.clone(),
        ]));
        assert!(ok(&[
            diag("error", Some("clippy::redundant_clone"), "redundant clone"),
            abort.clone(),
        ]));
        let module = |name: &str| {
            let mut v: serde_json::Value = serde_json::from_slice(&diag(
                "error",
                Some("E0583"),
                &format!("file not found for module `{name}`"),
            ))
            .unwrap();
            v["children"] = serde_json::json!([{
                "message": format!(
                    "to create the module `{name}`, create file \"src/{name}.rs\" or \"src/{name}/mod.rs\""
                ),
                "level": "help",
            }]);
            let mut b = serde_json::to_vec(&v).unwrap();
            b.push(b'\n');
            b
        };
        let lacked_there = [
            diag(
                "error",
                None,
                "environment variable `APP_NOQ` not defined at compile time",
            ),
            diag(
                "error",
                None,
                "couldn't read `src/../docs/pages.json`: No such file or directory (os error 2)",
            ),
            diag("error", Some("E0463"), "can't find crate for `dep`"),
            module("native"),
            diag("error", None, "a compile_error! of the crate's"),
        ];
        for lacked in lacked_there {
            assert!(
                !ok(&[
                    diag("error", Some("E0308"), "mismatched types"),
                    lacked.clone()
                ]),
                "{}",
                String::from_utf8_lossy(&lacked)
            );
        }
        // What the peer's compile lacked that this machine lacks too: its own errors.
        for lacked_here in [
            diag(
                "error",
                None,
                "environment variable `APP_GONE` not defined at compile time",
            ),
            diag(
                "error",
                None,
                "couldn't read `src/../docs/gone.json`: No such file or directory (os error 2)",
            ),
            module("gone"),
        ] {
            assert!(
                ok(&[
                    diag("error", Some("E0308"), "mismatched types"),
                    lacked_here.clone(),
                    abort.clone(),
                ]),
                "{}",
                String::from_utf8_lossy(&lacked_here)
            );
        }
        assert!(
            !ok(&[diag("warning", Some("dead_code"), "never used")]),
            "no error"
        );
        assert!(!ok(&[]));
        // rustc's own text.
        let text = |t: &str| {
            t.lines()
                .map(|l| format!("{l}\n").into_bytes())
                .collect::<Vec<_>>()
        };
        assert!(ok(&text(
            "error[E0308]: mismatched types\n --> src/lib.rs:1:14\n\nerror: aborting due to 1 previous error\n"
        )));
        assert!(!ok(&text("error: unused variable: `x`\n")));
        assert!(!ok(&text(
            "error[E0308]: mismatched types\nthread 'rustc' panicked at compiler/x.rs\n"
        )));
    }

    /// A build dir's layout (`build/<pkg>/<hash>/out` beside `run/stdout`) is read too.
    #[test]
    fn build_script_env_read_from_a_build_dir_run() {
        let t = tempfile::tempdir().unwrap();
        let unit = t.path().join("debug/build/app/1a2b");
        let out = unit.join("out");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::create_dir_all(unit.join("run")).unwrap();
        std::fs::write(
            unit.join("run/stdout"),
            "cargo::rerun-if-changed=build.rs\ncargo::rustc-env=APP_NOQ=1.7.0\n",
        )
        .unwrap();
        assert_eq!(build_script_env(&out), ["APP_NOQ"]);
    }

    #[test]
    fn env_for_peer_allowlist() {
        let env = vars(&[
            ("GITHUB_TOKEN", "t"),
            ("AWS_SECRET_ACCESS_KEY", "s"),
            ("SSH_AUTH_SOCK", "/tmp/ssh"),
            ("PATH", "/usr/bin"),
            ("CARGO_MAKEFLAGS", "-j --jobserver-auth=fifo:/x"),
            ("MMRC_DIR", "/r"),
            ("CARGO_PKG_NAME", "app"),
            ("OUT_DIR", "/t/out"),
            ("DATABASE_URL", "postgres://x"),
            ("MY_DEP", "1"),
        ]);
        let got = env_for_peer(
            &env,
            &["MY_DEP".to_string()],
            &["DATABASE_URL".to_string(), "CARGO_MAKEFLAGS".to_string()],
            &[],
        );
        assert_eq!(
            names(&got),
            ["CARGO_PKG_NAME", "DATABASE_URL", "MY_DEP", "OUT_DIR"]
        );
        assert!(got.contains(&("OUT_DIR".to_string(), "/t/out".to_string())));

        // Never shipped, whatever the lists say.
        let home = vars(&[
            ("RUSTC_WRAPPER", "x"),
            ("RUSTC_WORKSPACE_WRAPPER", "x"),
            ("MAKEFLAGS", "x"),
            ("MMRC_DISABLE", "1"),
        ]);
        let all: Vec<String> = home.iter().map(|(k, _)| k.clone()).collect();
        assert!(env_for_peer(&home, &all, &all, &[]).is_empty());
        // An `MMRC_*` variable a build script set for rustc is the unit's: it goes, and only it.
        let script = vars(&[
            ("MMRC_TARGET_TRIPLE", "aarch64-apple-darwin"),
            ("MMRC_DIR", "/r"),
        ]);
        assert_eq!(
            env_for_peer(&script, &[], &[], &["MMRC_TARGET_TRIPLE".to_string()]),
            vars(&[("MMRC_TARGET_TRIPLE", "aarch64-apple-darwin")])
        );

        // The key's allowlist and cargo's own variables go.
        let kept = vars(&[
            ("CARGO", "/toolchain/bin/cargo"),
            ("RUSTC_BOOTSTRAP", "v"),
            ("CARGO_CFG_X", "v"),
            ("CARGO_BIN_EXE_app", "v"),
            ("CARGO_CRATE_NAME", "v"),
            ("CARGO_MANIFEST_PATH", "v"),
            ("CARGO_TARGET_TMPDIR", "v"),
            ("CARGO_RUSTC_CURRENT_DIR", "v"),
            ("CARGO_PRIMARY_PACKAGE", "v"),
        ]);
        assert_eq!(env_for_peer(&kept, &[], &[], &[]), kept);
    }

    #[test]
    fn not_eligible_cross_target_sysroot_custom_linker() {
        let td = tempfile::tempdir().unwrap();
        let with = |extra: &[&str]| {
            let mut v = vec!["--crate-name", "x", "src/lib.rs", "--crate-type", "lib"];
            v.extend_from_slice(extra);
            eligible(&unit_in(td.path(), &v, &[]), &tc())
        };
        assert_eq!(with(&[]), Ok(()));
        assert_eq!(
            with(&["--target", "aarch64-apple-darwin"]),
            Ok(()),
            "the host"
        );
        // Another target: eligible, for a peer of any host only.
        assert_eq!(with(&["--target", "x86_64-unknown-linux-gnu"]), Ok(()));
        assert_eq!(
            with(&["--target", "my-board.json"]),
            Err(NotEligible("a target JSON"))
        );
        assert_eq!(with(&["--sysroot", "/s"]), Err(NotEligible("a --sysroot")));
        assert_eq!(with(&["--sysroot=/s"]), Err(NotEligible("a --sysroot")));
        assert_eq!(
            with(&["-C", "linker=/opt/cc"]),
            Ok(()),
            "a lib links nothing"
        );
        let test = [
            "--crate-name",
            "x",
            "src/lib.rs",
            "--test",
            "-C",
            "linker=/opt/cc",
        ];
        assert_eq!(
            eligible(&unit_in(td.path(), &test, &[]), &tc()),
            Err(NotEligible("a link with a custom -C linker"))
        );
        assert_eq!(with(&["-C", "linker-plugin-lto"]), Ok(()), "bitcode");
        // A peer's CPU is not this machine's.
        for native in [&["-C", "target-cpu=native"][..], &["-Ctarget-cpu=native"]] {
            assert_eq!(with(native), Err(NotEligible("-C target-cpu=native")));
        }
        assert_eq!(with(&["-C", "target-cpu=apple-m4"]), Ok(()));
        // Host code: by path, or a component a peer with this toolchain may lack.
        for plugin in [
            "-Zcodegen_backend=/x/libb.so",
            "-Zllvm-plugins=/x/p.so",
            "-Zcodegen-backend=cranelift",
        ] {
            assert_eq!(
                with(&[plugin]),
                Err(NotEligible("a codegen backend or LLVM plugin"))
            );
        }
    }

    /// [`tc`] installed by rustup (its origin judged by its path).
    fn rustup_tc() -> Toolchain {
        Toolchain {
            sysroot: PathBuf::from("/h/.rustup/toolchains/1.100.1-aarch64-apple-darwin"),
            ..tc()
        }
    }

    /// What of a Unix machine's units may go to a Windows peer: an absolute crate root (a
    /// dependency outside the workspace), no code with debuginfo, roots a Windows machine
    /// can write.
    #[cfg(unix)]
    #[test]
    fn units_that_cross_path_styles() {
        let td = tempfile::tempdir().unwrap();
        let out = s(&td.path().join("deps"));
        let root = s(&td.path().join("dep/src/lib.rs"));
        let unit = |input: &str, extra: &[&str]| {
            let mut v = vec![
                "--crate-name",
                "x",
                input,
                "--crate-type",
                "lib",
                "--out-dir",
                &out,
            ];
            v.extend_from_slice(extra);
            unit_in(td.path(), &v, &[])
        };
        let link = "--emit=dep-info,metadata,link";
        let check = "--emit=dep-info,metadata";
        assert_eq!(crosses_path_style(&unit(&root, &[link])), Ok(()));
        assert_eq!(
            crosses_path_style(&unit(&root, &[link, "-C", "debuginfo=0"])),
            Ok(())
        );
        assert_eq!(
            crosses_path_style(&unit(&root, &[link, "-C", "debuginfo=2"])),
            Err(NotEligible("code with debuginfo"))
        );
        assert_eq!(
            crosses_path_style(&unit(&root, &[link, "-g"])),
            Err(NotEligible("code with debuginfo"))
        );
        // Metadata only (`cargo check`, clippy): no compile unit is named.
        assert_eq!(
            crosses_path_style(&unit(&root, &[check, "-C", "debuginfo=2"])),
            Ok(())
        );
        assert_eq!(
            crosses_path_style(&unit("src/lib.rs", &[link])),
            Err(NotEligible(
                "a crate root relative to the working dir (a workspace member)"
            ))
        );
        let odd = s(&td.path().join("a:b/src/lib.rs"));
        assert_eq!(
            crosses_path_style(&unit(&odd, &[link])),
            Err(NotEligible("a path a Windows machine cannot write"))
        );
    }

    /// What may go to a peer of another host, and for which target: a unit that links
    /// nothing and loads nothing into rustc, of a rustup toolchain with a commit hash. Only a
    /// unit that targets the host may go to a peer with this machine's toolchain.
    #[test]
    fn cross_eligible_units() {
        let td = tempfile::tempdir().unwrap();
        let deps = td.path().join("deps");
        let out = s(&deps);
        let unit = |extra: &[&str]| {
            let mut v = vec![
                "--crate-name",
                "x",
                "src/lib.rs",
                "--crate-type",
                "lib",
                "--emit=dep-info,metadata,link",
                "--out-dir",
                &out,
            ];
            v.extend_from_slice(extra);
            unit_in(td.path(), &v, &[])
        };
        let tc = rustup_tc();
        let cross = |extra: &[&str]| cross_eligible(&unit(extra), &tc, false);
        assert_eq!(cross(&[]), Ok("aarch64-apple-darwin".to_string()));
        let other = ["--target", "x86_64-apple-darwin"];
        assert_eq!(cross(&other), Ok("x86_64-apple-darwin".to_string()));
        assert!(targets_host(&unit(&[]), &tc));
        assert!(targets_host(
            &unit(&["--target", "aarch64-apple-darwin"]),
            &tc
        ));
        assert!(!targets_host(&unit(&other), &tc));

        let bin = |extra: &[&str]| {
            let mut v = vec!["--crate-name", "x", "src/main.rs", "--crate-type", "bin"];
            v.extend_from_slice(extra);
            cross_eligible(&unit_in(td.path(), &v, &[]), &tc, false)
        };
        let alike = Err(NotEligible(
            "a unit that links (only peers of its host that link alike)",
        ));
        assert_eq!(bin(&[]), Ok("aarch64-apple-darwin".to_string()));
        assert_eq!(
            bin(&["--target", "x86_64-apple-darwin"]),
            Ok("x86_64-apple-darwin".to_string())
        );
        assert_eq!(bin(&["--target", "x86_64-unknown-linux-gnu"]), alike);
        let wasm = ["--target", "wasm32-unknown-unknown"];
        assert_eq!(bin(&wasm), Ok("wasm32-unknown-unknown".to_string()));
        assert_eq!(bin(&[&wasm[..], &["-C", "linker=wasm-ld"]].concat()), alike);
        let mut linux_tc = rustup_tc();
        linux_tc.host = "x86_64-unknown-linux-gnu".into();
        let linux_bin = unit_in(
            td.path(),
            &["--crate-name", "x", "src/main.rs", "--crate-type", "bin"],
            &[],
        );
        assert_eq!(cross_eligible(&linux_bin, &linux_tc, false), alike);
        let macro_check = unit_in(
            td.path(),
            &[
                "--crate-name",
                "m",
                "src/lib.rs",
                "--crate-type",
                "proc-macro",
                "--emit=metadata",
                "--out-dir",
                &out,
            ],
            &[],
        );
        assert_eq!(
            cross_eligible(&macro_check, &tc, false),
            Err(NotEligible("a proc-macro or dylib crate"))
        );
        assert_eq!(
            cross(&["-Zcodegen-backend=cranelift"]),
            Err(NotEligible(
                "a codegen backend or LLVM plugin of the host's"
            ))
        );
        let not_rustup = Err(NotEligible(
            "a toolchain that is not rustup's (other hosts' builds may differ)",
        ));
        assert_eq!(cross_eligible(&unit(&[]), &self::tc(), false), not_rustup);
        let no_commit = Toolchain {
            commit: String::new(),
            ..rustup_tc()
        };
        assert_eq!(cross_eligible(&unit(&[]), &no_commit, false), not_rustup);

        // Dependencies: free of proc-macros once seen so, through every level.
        let noted = |name: &str, extra: &[&str]| {
            let mut v = vec![
                "--crate-name",
                name,
                "src/lib.rs",
                "--crate-type",
                "lib",
                "--emit=dep-info,metadata,link",
                "--out-dir",
                &out,
            ];
            v.extend_from_slice(extra);
            note_unit(&unit_in(td.path(), &v, &[]).args);
        };
        let ext = |name: &str, file: &str| format!("{name}={}", s(&deps.join(file)));
        let leaf = ext("leaf", "libleaf-1.rmeta");
        assert_eq!(
            cross(&["--extern", &leaf]),
            Err(NotEligible("a dependency not yet seen free of proc-macros")),
            "never seen"
        );
        noted("leaf", &["-C", "extra-filename=-1"]);
        assert_eq!(
            cross(&["--extern", &leaf]),
            Ok("aarch64-apple-darwin".into())
        );
        let rlib = ext("leaf", "libleaf-1.rlib");
        assert_eq!(
            cross(&["--extern", &rlib]),
            Ok("aarch64-apple-darwin".into())
        );
        let mac = ext("mac", "libmac-2.dylib");
        assert_eq!(
            cross_eligible(&unit(&["--extern", &mac]), &tc, true),
            Ok("aarch64-apple-darwin".into()),
            "on a peer of this host"
        );
        assert_eq!(
            cross(&["--extern", &mac]),
            Err(NotEligible(
                "a proc-macro or dylib dependency (built for this host)"
            ))
        );
        // A crate that uses the macro, and one above it: neither is free.
        noted("mid", &["-C", "extra-filename=-3", "--extern", &mac]);
        let mid = ext("mid", "libmid-3.rmeta");
        noted(
            "top",
            &[
                "-C",
                "extra-filename=-4",
                "--extern",
                &mid,
                "--extern",
                &leaf,
            ],
        );
        for dep in [&mid, &ext("top", "libtop-4.rmeta")] {
            assert_eq!(
                cross(&["--extern", dep]),
                Err(NotEligible("a dependency not yet seen free of proc-macros"))
            );
        }
        noted("up", &["-C", "extra-filename=-5", "--extern", &leaf]);
        let up = ext("up", "libup-5.rmeta");
        assert_eq!(cross(&["--extern", &up]), Ok("aarch64-apple-darwin".into()));
        assert_eq!(
            cross(&["--extern", "proc_macro"]),
            Ok("aarch64-apple-darwin".into()),
            "a sysroot crate"
        );
    }

    /// A job for a peer of another host names its target; one for a peer of this host is
    /// only for a unit that targets the host.
    #[test]
    fn prepared_cross_job() {
        let (_td, w, t) = layout();
        let job = |extra: &[&str], cross: Option<&CrossJob>| {
            let (unit, _, _) = lib_unit(&w, &t, extra);
            prepare_with_hint(
                &unit,
                None,
                None,
                &rustup_tc(),
                &HashCache::new(),
                None,
                cross,
                &[],
                1 << 30,
            )
        };
        let host = CrossJob {
            target: "aarch64-apple-darwin".into(),
            identity: [5; 32],
        };
        let p = job(&[], Some(&host)).unwrap();
        assert_eq!(p.spec.cross, Some(host.clone()));
        assert_eq!(job(&[], None).unwrap().spec.cross, None);
        let other = ["--target", "x86_64-apple-darwin"];
        assert_eq!(
            job(&other, None).map(|_| ()),
            Err(NotEligible("another --target than the host"))
        );
        assert_eq!(
            job(&other, Some(&host)).map(|_| ()),
            Err(NotEligible("another target than the job's"))
        );
        let x86 = CrossJob {
            target: "x86_64-apple-darwin".into(),
            identity: [6; 32],
        };
        assert_eq!(job(&other, Some(&x86)).unwrap().spec.cross, Some(x86));
    }

    /// Without a manifest or a hint, a file outside the package that a source names by a literal
    /// ships, and what a source outside names in turn; one named by its absolute path outside
    /// the checkout, a name the peer's compile can't give it, does not.
    #[test]
    fn files_the_sources_name_ship() {
        let (_td, w, t) = layout();
        // As cargo names them: Windows takes no `/../` in a canonical path.
        let plain = crate::sys::fs::simplified;
        let (w, t) = (plain(&w), plain(&t));
        let p = w.join("p");
        for d in [
            "p/src",
            "shared/far",
            "shared/rows",
            "vectors/in",
            "data/dict",
        ] {
            std::fs::create_dir_all(w.join(d)).unwrap();
        }
        let away = w.parent().unwrap().join("away.txt");
        std::fs::write(&away, "away").unwrap();
        let lib = format!(
            r#"const A: &str = include_str!("../../shared/a.txt");
#[path = "../../shared/m.rs"] mod m;
macro_rules! t {{ ($n:ident, $p:literal) => {{ #[path = $p] mod $n; }} }}
t!(rows, "../../shared/rows/mod.rs");
const G: &str = include_str!("../../shared/gone.txt");
macro_rules! v {{ ($f:expr) => {{ include_str!(concat!("../../vectors/in/", $f)) }} }}
macro_rules! w {{ ($f:expr) => {{ include_str!(concat!("../../", $f)) }} }}
const O: &str = include_str!({:?});
macro_rules! x {{ ($f:expr) => {{ include_str!(concat!(env!("DATA_DIR"), $f)) }} }}
macro_rules! y {{ ($f:expr) => {{ include_str!(concat!(env!("ABOVE"), $f)) }} }}
const E: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../shared/far/e.txt"
));"#,
            s(&away)
        );
        for (f, text) in [
            ("p/src/lib.rs", lib.as_str()),
            ("shared/a.txt", "a"),
            ("shared/m.rs", r#"const B: &str = include_str!("b.txt");"#),
            ("shared/b.txt", "b"),
            ("shared/rows/mod.rs", "mod device;"),
            (
                "shared/rows/device.rs",
                "const R: &str = include_str!(\"r.txt\"); const S: &str = env!(\"SITE\");",
            ),
            ("shared/rows/r.txt", "r"),
            ("shared/rows/other.rs", "nobody names it"),
            ("shared/c.txt", "nobody names it"),
            ("vectors/in/d.json", "a macro may"),
            ("vectors/e.json", "nobody names it"),
            ("data/dict/d.bin", "in the variable's dir"),
            ("shared/far/e.txt", "from the package's dir"),
        ] {
            std::fs::write(w.join(f), text).unwrap();
        }
        let argv = ["--crate-name", "p", "p/src/lib.rs", "--crate-type", "lib"];
        let argv = argv.map(String::from).to_vec();
        let data = w.join("data");
        let of = |argv: &[String]| {
            let env = [
                ("CARGO_MANIFEST_DIR", p.to_str().unwrap()),
                ("DATA_DIR", data.to_str().unwrap()),
                ("ABOVE", w.to_str().unwrap()),
                ("SITE", "of the module"),
                ("UNREAD", "no source names it"),
            ];
            let mut unit = unit_raw(&w, argv, &env);
            unit.roots.src = Some(w.clone());
            unit.roots.target = Some(t.clone());
            unit
        };
        let unit = of(&[prefix(&of(&argv), &tc()), argv.clone()].concat());
        // One of them can't go: it stays behind, unless the last compile is known to have read it.
        let hinted = |hint: Option<&DepInfo>| {
            let hc = HashCache::new();
            prepare_with_hint(&unit, None, hint, &tc(), &hc, None, None, &[], 1 << 30)
        };
        let read = DepInfo {
            files: vec![away.clone()],
            ..DepInfo::default()
        };
        assert_eq!(hinted(Some(&read)).err().map(|e| e.0), Some(OUTSIDE.0));
        let job = hinted(None).unwrap();
        let mut sent: Vec<PathBuf> = (job.spec.inputs.iter())
            .filter_map(|i| collapse(Path::new(&i.path)))
            .filter_map(|f| Some(f.strip_prefix(&w).ok()?.to_path_buf()))
            .filter(|f| !f.starts_with("p"))
            .collect();
        sent.sort();
        let want = [
            "data/dict/d.bin",
            "shared/a.txt",
            "shared/b.txt",
            "shared/far/e.txt",
            "shared/m.rs",
            "shared/rows/device.rs",
            "shared/rows/mod.rs",
            "shared/rows/r.txt",
            "vectors/in/d.json",
        ];
        assert_eq!(sent, want.map(PathBuf::from));
        assert!(!job.spec.inputs.iter().any(|i| i.path.ends_with("away.txt")));
        assert!(job.hint_left_out);
        let var = |k: &str| lookup(&job.spec.env, k);
        assert_eq!((var("SITE"), var("UNREAD")), (Some("of the module"), None));
    }

    /// A cargo-1.100-shaped target dir `t` and checkout `w` in a temp dir.
    fn layout() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().canonicalize().unwrap();
        let (w, t) = (root.join("w"), root.join("t"));
        std::fs::create_dir_all(w.join("src")).unwrap();
        std::fs::create_dir_all(t.join("debug/deps")).unwrap();
        std::fs::write(t.join(".rustc_info.json"), "{}").unwrap();
        std::fs::write(w.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
        std::fs::write(w.join("src/main.rs"), "fn main() {}\n").unwrap();
        (td, w, t)
    }

    fn link() -> LinkIdentity {
        LinkIdentity {
            cc: "cc".into(),
            ld: "ld".into(),
            sdk_version: "1".into(),
            os_build: "x".into(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_linking_unit_ships_rmeta_not_rlib() {
        let (_td, w, t) = layout();
        let deps = t.join("debug/deps");
        for (name, data) in [
            ("liba-1.rmeta", "a meta"),
            ("liba-1.rlib", "a lib"),
            ("libb-2.rlib", "b lib only"),
            ("libm-3.dylib", "a proc macro"),
            ("n-4.dll", "a Windows proc macro"),
            ("a-1.d", "dep info"),
        ] {
            std::fs::write(deps.join(name), data).unwrap();
        }
        let out_dir = deps.to_str().unwrap().to_string();
        let shipped_on = |argv: &[&str], linux: bool| -> Vec<String> {
            let l = format!("dependency={out_dir}");
            let mut v: Vec<&str> = argv.to_vec();
            // A dependency this daemon never saw: any library may be one of its own.
            let unseen = format!("z={out_dir}/libz-9.rmeta");
            v.extend(["--out-dir", &out_dir, "-L", &l, "--extern", &unseen]);
            let mut unit = unit_in(&w, &v, &[("CARGO_MANIFEST_DIR", w.to_str().unwrap())]);
            if linux {
                unit.args.target_cfg = Some(std::sync::Arc::new(
                    crate::toolchain::TargetCfg::parse("target_os=\"linux\"\n").unwrap(),
                ));
            }
            let p = prepare(
                &unit,
                None,
                &tc(),
                &HashCache::new(),
                Some(&link()),
                &[],
                1 << 30,
            )
            .unwrap();
            assert_eq!(p.spec.links, unit.args.links_executable());
            assert_eq!(p.spec.link.is_some(), p.spec.links);
            for i in &p.spec.inputs {
                assert_eq!(p.sources[&i.digest], PathBuf::from(&i.path));
            }
            let sizes: u64 = p
                .spec
                .inputs
                .iter()
                .map(|i| std::fs::metadata(&i.path).unwrap().len())
                .sum();
            assert_eq!(p.ship_bytes, sizes);
            let mut files: Vec<String> = p
                .spec
                .inputs
                .iter()
                .filter_map(|i| i.path.strip_prefix(&format!("{out_dir}/")))
                .map(str::to_string)
                .collect();
            files.sort();
            files
        };
        let shipped = |argv: &[&str]| shipped_on(argv, false);
        let lib = shipped(&["--crate-name", "x", "src/lib.rs", "--crate-type", "lib"]);
        assert_eq!(
            lib,
            ["liba-1.rmeta", "libb-2.rlib", "libm-3.dylib", "n-4.dll"]
        );
        let bin = shipped(&["--crate-name", "x", "src/main.rs", "--crate-type", "bin"]);
        assert_eq!(
            bin,
            ["liba-1.rlib", "libb-2.rlib", "libm-3.dylib", "n-4.dll"]
        );
        // A staticlib bundles its dependencies' objects: their rlibs.
        let staticlib = shipped(&[
            "--crate-name",
            "x",
            "src/lib.rs",
            "--crate-type",
            "staticlib",
        ]);
        assert_eq!(
            staticlib,
            ["liba-1.rlib", "libb-2.rlib", "libm-3.dylib", "n-4.dll"]
        );
        // A unit's own previous outputs are never shipped.
        let own = shipped(&[
            "--crate-name",
            "a",
            "src/lib.rs",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "-C",
            "extra-filename=-1",
        ]);
        assert_eq!(own, ["libb-2.rlib", "libm-3.dylib", "n-4.dll"]);
        // A proc-macro is eligible for a Linux peer only: its own `.so` stays.
        std::fs::write(deps.join("libm-3.so"), "its own previous build").unwrap();
        let own_macro = shipped_on(
            &[
                "--crate-name",
                "m",
                "src/lib.rs",
                "--crate-type",
                "proc-macro",
                "-C",
                "extra-filename=-3",
            ],
            true,
        );
        assert_eq!(
            own_macro,
            ["liba-1.rlib", "libb-2.rlib", "libm-3.dylib", "n-4.dll"]
        );
    }

    /// A unit that links nothing reads only the `static` libraries it bundles;
    /// a linking unit gets every candidate of each `-l`.
    #[cfg(unix)]
    #[test]
    fn native_libs_shipped_only_where_read() {
        let (_td, w, t) = layout();
        let native = t.join("debug/build/sys-1/out");
        std::fs::create_dir_all(&native).unwrap();
        for name in [
            "libfoo.a",
            "foo.lib",
            "libbar.a",
            "libbar.so",
            "libbar.dylib",
            "libbaz.so",
            "baz.dll.lib",
        ] {
            std::fs::write(native.join(name), name).unwrap();
        }
        let out_dir = s(&t.join("debug/deps"));
        let nat = format!("native={}", s(&native));
        let shipped = |kind: &str, main: &str| -> Vec<String> {
            let argv = [
                "--crate-name",
                "x",
                main,
                "--crate-type",
                kind,
                "--out-dir",
                &out_dir,
                "-L",
                &nat,
                "-l",
                "static=foo",
                "-l",
                "bar",
                "-l",
                "dylib=baz",
            ];
            let unit = unit_in(&w, &argv, &[("CARGO_MANIFEST_DIR", w.to_str().unwrap())]);
            let p = prepare(
                &unit,
                None,
                &tc(),
                &HashCache::new(),
                Some(&link()),
                &[],
                1 << 30,
            )
            .unwrap();
            let mut v: Vec<String> = (p.spec.inputs.iter())
                .filter_map(|i| i.path.strip_prefix(&format!("{}/", s(&native))))
                .map(str::to_string)
                .collect();
            v.sort();
            v
        };
        assert_eq!(shipped("lib", "src/lib.rs"), ["foo.lib", "libfoo.a"]);
        assert_eq!(shipped("staticlib", "src/lib.rs"), ["foo.lib", "libfoo.a"]);
        assert_eq!(
            shipped("bin", "src/main.rs"),
            [
                "baz.dll.lib",
                "foo.lib",
                "libbar.a",
                "libbar.dylib",
                "libbar.so",
                "libbaz.so",
                "libfoo.a"
            ]
        );
    }

    /// A library a link arg asks for (`-lqux`) in a search dir outside the target and working
    /// dirs ships with a linking unit.
    #[cfg(unix)]
    #[test]
    fn link_arg_libraries_shipped() {
        let (td, w, t) = layout();
        let ext = td.path().canonicalize().unwrap().join("ext/lib");
        std::fs::create_dir_all(&ext).unwrap();
        std::fs::write(ext.join("libqux.a"), "qux").unwrap();
        std::fs::write(ext.join("other.a"), "other").unwrap();
        let out_dir = s(&t.join("debug/deps"));
        let nat = format!("native={}", s(&ext));
        let argv = [
            "--crate-name",
            "x",
            "src/main.rs",
            "--crate-type",
            "bin",
            "--out-dir",
            &out_dir,
            "-L",
            &nat,
            "-Clink-arg=-lqux",
        ];
        let unit = unit_in(&w, &argv, &[("CARGO_MANIFEST_DIR", w.to_str().unwrap())]);
        let p = prepare(
            &unit,
            None,
            &tc(),
            &HashCache::new(),
            Some(&link()),
            &[],
            1 << 30,
        )
        .unwrap();
        let shipped: Vec<&str> = (p.spec.inputs.iter())
            .filter_map(|i| i.path.strip_prefix(&format!("{}/", s(&ext))))
            .collect();
        assert_eq!(shipped, ["libqux.a"]);
    }

    /// What the key holds of a link and its command line doesn't name file by file ships too: the
    /// libraries of a `-L` given as two arguments and of `LIBRARY_PATH`, scripts in the working
    /// dir, the file of an MSVC option. Each dir is a root, one without libraries too: the peer
    /// looks in the job's, never in its own.
    #[cfg(unix)]
    #[test]
    fn link_files_the_key_holds_shipped() {
        let (td, w, t) = layout();
        let root = td.path().canonicalize().unwrap();
        let (one, two, bare) = (root.join("one"), root.join("two"), root.join("bare"));
        for d in [&one, &two, &bare] {
            std::fs::create_dir_all(d).unwrap();
        }
        let files = [
            one.join("liba.a"),
            one.join("extra.ld"),
            two.join("libb.a"),
            w.join("memory.x"),
            w.join("exports.def"),
        ];
        for f in &files {
            std::fs::write(f, s(f)).unwrap();
        }
        std::fs::write(bare.join("notes.txt"), "").unwrap();
        let (out_dir, dir) = (s(&t.join("debug/deps")), format!("link-arg={}", s(&one)));
        let unit = |env: &[(&str, &str)]| {
            let argv = [
                "--crate-name",
                "x",
                "src/main.rs",
                "--crate-type",
                "bin",
                "--out-dir",
                &out_dir,
                "-Clink-arg=-L",
                "-C",
                &dir,
                "-Clink-arg=-DEF:exports.def",
            ];
            unit_in(&w, &argv, env)
        };
        let prep = |u: &Unit| {
            let hc = HashCache::new();
            prepare(u, None, &tc(), &hc, Some(&link()), &[], 1 << 30).unwrap()
        };
        let has = |p: &Prepared, f: &Path| p.spec.inputs.iter().any(|i| i.path == s(f));
        let path = format!("{}:{}", s(&two), s(&bare));
        let p = prep(&unit(&[("LIBRARY_PATH", &path)]));
        for f in &files {
            assert!(has(&p, f), "{}", f.display());
        }
        assert!(!has(&p, &bare.join("notes.txt")));
        for d in [&one, &two, &bare] {
            assert!(p.spec.roots.contains(&s(d)), "{}", d.display());
        }
        assert!(!has(&prep(&unit(&[])), &two.join("libb.a")));
    }

    /// The peer moves a path into the job only where it stands alone: a link arg that joins one to
    /// its option, or a response file, keeps a linking unit here, not the build's others. rustc's
    /// own `-L/x` is split.
    #[cfg(unix)]
    #[test]
    fn joined_link_arg_paths_keep_the_link_here() {
        let (_td, w, t) = layout();
        std::fs::write(w.join("args.rsp"), "l/a.o").unwrap();
        let out_dir = s(&t.join("debug/deps"));
        let unit = |ty: &str, extra: &[&str], env: &[(&str, &str)]| {
            let mut argv = vec!["--crate-name", "x", "src/main.rs", "--crate-type", ty];
            argv.extend(["--out-dir", &out_dir]);
            argv.extend(extra);
            unit_in(&w, &argv, env)
        };
        let check = |ty: &str, extra: &[&str]| eligible(&unit(ty, extra, &[]), &tc());
        for bad in [
            "-Clink-args=-Xlinker -L/ext/lib",
            "-Clink-arg=-F/ext",
            r"-Clink-arg=/DEF:C:\x\a.def",
            r"-Clink-arg=/ORDER:@C:\x\a.txt",
            "-Clink-arg=@/ext/args.rsp",
            "-Clink-arg=@args.rsp",
        ] {
            assert!(check("bin", &[bad]).is_err(), "{bad}");
            assert_eq!(check("lib", &[bad]), Ok(()), "{bad} is not read");
        }
        for ok in [
            "-Clink-arg=-L/ext/lib",
            "-Clink-args=-lz -L/ext/lib",
            "-Clink-arg=-Wl,-L/ext/lib",
            "-Clink-arg=-T/ext/link.x",
            "-Clink-args=-L /ext/lib",
            "-Clink-arg=-Tlink.x",
            "-Clink-arg=-Wl,-rpath,@loader_path/../lib",
            "-Clink-arg=-Wl,-install_name,@rpath/libx.dylib",
            "-Clink-arg=-Wl,--version-script=/ext/x.map",
            "-Clink-arg=/STACK:8388608",
        ] {
            assert_eq!(check("bin", &[ok]), Ok(()), "{ok}");
        }
        // lld-link, which an UEFI target links with, reads these; no other linker here does.
        let link = [("LINK", "/DEBUG")];
        let uefi = ["--target", "x86_64-unknown-uefi"];
        assert_eq!(check("bin", &uefi), Ok(()));
        assert_eq!(
            eligible(&unit("bin", &uefi, &link), &tc()),
            Err(NotEligible("a link with LINK or _LINK_ set"))
        );
        assert_eq!(eligible(&unit("bin", &[], &link), &tc()), Ok(()));

        let argv = ["-L/ext/lib", "-L", "/b", "-Lnative=/c", "-Lrel"].map(String::from);
        let split = ["-L", "/ext/lib", "-L", "/b", "-Lnative=/c", "-Lrel"];
        assert_eq!(args_for_peer(&argv), split);
    }

    /// A dir outside the job that a link arg has the linker read, however it is spelled, keeps
    /// the link here: its files don't ship, and the peer's linker would read its own dir of that
    /// name. One in the checkout goes, and so does a dir only named (an rpath).
    #[cfg(unix)]
    #[test]
    fn framework_dirs_and_sysroots_of_link_args_keep_the_link_here() {
        let (td, w, t) = layout();
        let root = td.path().canonicalize().unwrap();
        let (ext, own) = (s(&root.join("ext")), s(&w.join("own")));
        for d in [&ext, &own] {
            std::fs::create_dir_all(d).unwrap();
        }
        let out_dir = s(&t.join("debug/deps"));
        let sent = |extra: &[String]| {
            let mut argv = vec!["--crate-name", "x", "src/main.rs", "--crate-type", "bin"];
            argv.extend(["--out-dir", &out_dir]);
            argv.extend(extra.iter().map(String::as_str));
            let unit = unit_in(&w, &argv, &[("CARGO_MANIFEST_DIR", w.to_str().unwrap())]);
            let hc = HashCache::new();
            prepare(&unit, None, &tc(), &hc, Some(&link()), &[], 1 << 30).map(|_| ())
        };
        for spelled in [
            &["-Clink-arg=-Wl,-F,DIR"][..],
            &["-Clink-args=-F DIR"],
            &["-Clink-arg=-F", "-Clink-arg=DIR"],
            &["-Clink-args=-Xlinker -F -Xlinker DIR"],
            &["-Clink-args=-iframework DIR"],
            &["-Clink-arg=-Wl,-syslibroot,DIR"],
            &["-Clink-args=-isysroot DIR"],
            &["-Clink-arg=--sysroot=DIR"],
        ] {
            let with = |dir: &str| -> Vec<String> {
                spelled.iter().map(|a| a.replace("DIR", dir)).collect()
            };
            assert!(sent(&with(&ext)).is_err(), "{spelled:?}");
            assert_eq!(sent(&with(&own)), Ok(()), "{spelled:?}");
        }
        assert_eq!(sent(&[format!("-Clink-arg=-Wl,-rpath,{ext}")]), Ok(()));
    }

    /// A path joined to `-L` or `-T` of a linker argument goes as an argument of its own, in
    /// every spelling; what follows `-Xlinker` is one argument, and stays.
    #[test]
    fn joined_link_arg_paths_are_split_for_the_peer() {
        let split = |argv: &[&str]| {
            let argv: Vec<String> = argv.iter().map(|a| a.to_string()).collect();
            args_for_peer(&argv).join(" ; ")
        };
        for (argv, want) in [
            (&["-Clink-arg=-L/e"][..], "-Clink-arg=-L ; -Clink-arg=/e"),
            (
                &["-C", "link-arg=-T/e/l.x", "m.rs"],
                "-C ; link-arg=-T ; -C ; link-arg=/e/l.x ; m.rs",
            ),
            (
                &["--codegen=link-arg=-L/e"],
                "--codegen=link-arg=-L ; --codegen=link-arg=/e",
            ),
            (
                &["-Zpre-link-arg=-L/e"],
                "-Zpre-link-arg=-L ; -Zpre-link-arg=/e",
            ),
            (
                &["-Clink-args=-lz  -L/e -Wl,-L/f,-T/g.x"],
                "-Clink-args=-lz -L /e -Wl,-L,/f,-T,/g.x",
            ),
            (
                &["-Clink-arg=-Xlinker", "-Clink-arg=-L/e", "-Clink-arg=-L/f"],
                "-Clink-arg=-Xlinker ; -Clink-arg=-L/e ; -Clink-arg=-L ; -Clink-arg=/f",
            ),
            (
                &["-Clink-arg=-Lrel", "-Copt-level=3"],
                "-Clink-arg=-Lrel ; -Copt-level=3",
            ),
        ] {
            assert_eq!(split(argv), want);
        }
    }

    /// A file an option names ships under the name it has there; named by its whole path it
    /// keeps the unit here. The linker's plugin counts only where a linker runs.
    #[test]
    fn files_named_by_options() {
        let (_td, w, t) = layout();
        let list = w.join("lists/skip.txt");
        std::fs::create_dir_all(list.parent().unwrap()).unwrap();
        std::fs::write(&list, "src:*\n").unwrap();
        let manifest = DepInfo {
            files: vec![w.join("src/lib.rs")],
            env: vec![],
        };
        let shipped = |opt: &str| {
            let (unit, _, _) = lib_unit(&w, &t, &[opt]);
            let hc = HashCache::new();
            prepare(&unit, Some(&manifest), &tc(), &hc, None, &[], 1 << 30)
                .map(|p| p.spec.inputs.iter().any(|i| Path::new(&i.path) == list))
        };
        assert_eq!(shipped("-Zsanitizer-ignorelist=lists/skip.txt"), Ok(true));
        assert_eq!(shipped("-Zsanitizer=address"), Ok(false));
        let whole = format!("-Zsanitizer-ignorelist={}", s(&list));
        assert_eq!(
            shipped(&whole),
            Err(NotEligible("an option that names a file by its whole path"))
        );
        let plugin = format!("-Clinker-plugin-lto={}", s(&list));
        assert_eq!(shipped(&plugin), Ok(false));
    }

    /// A linking unit ships the libraries in its search dirs outside the target and working
    /// dirs that its dependencies' `-l` (recorded in their rlibs, not on its command line) may
    /// resolve to: on the peer the linker finds them where it does here. Past
    /// [`MAX_OUTSIDE_LIBRARIES`], or with a framework dir there, it links here.
    #[cfg(unix)]
    #[test]
    fn dependency_libraries_in_outside_search_dirs_shipped() {
        let (td, w, t) = layout();
        let ext = td.path().canonicalize().unwrap().join("ffmpeg/lib");
        std::fs::create_dir_all(ext.join("pkgconfig")).unwrap();
        for name in [
            "libavformat.dylib",
            "libavutil.a",
            "README",
            "pkgconfig/x.pc",
        ] {
            std::fs::write(ext.join(name), name).unwrap();
        }
        let out_dir = s(&t.join("debug/deps"));
        let nat = format!("native={}", s(&ext));
        let unit = |kind: &str, main: &str, search: &str| {
            let argv = [
                "--crate-name",
                "x",
                main,
                "--crate-type",
                kind,
                "--out-dir",
                &out_dir,
                "-L",
                search,
            ];
            unit_in(&w, &argv, &[("CARGO_MANIFEST_DIR", w.to_str().unwrap())])
        };
        let prep = |u: &Unit| {
            prepare(
                u,
                None,
                &tc(),
                &HashCache::new(),
                Some(&link()),
                &[],
                1 << 30,
            )
        };
        let shipped = |p: &Prepared| -> Vec<String> {
            let mut v: Vec<String> = (p.spec.inputs.iter())
                .filter_map(|i| i.path.strip_prefix(&format!("{}/", s(&ext))))
                .map(str::to_string)
                .collect();
            v.sort();
            v
        };
        let bin = prep(&unit("bin", "src/main.rs", &nat)).unwrap();
        assert_eq!(shipped(&bin), ["libavformat.dylib", "libavutil.a"]);
        // A unit that links nothing reads none of them.
        let lib = prep(&unit("lib", "src/lib.rs", &nat)).unwrap();
        assert!(shipped(&lib).is_empty());
        // A framework dir out there keeps it here.
        let fw = format!("framework={}", s(&ext));
        assert!(prep(&unit("bin", "src/main.rs", &fw)).is_err());
        // So do libraries over the cap.
        let big = std::fs::File::create(ext.join("libhuge.dylib")).unwrap();
        big.set_len(MAX_OUTSIDE_LIBRARIES + 1).unwrap();
        assert!(prep(&unit("bin", "src/main.rs", &nat)).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn prepare_walks_manifest_dir_roots_longest_first() {
        let (_td, w, t) = layout();
        std::fs::create_dir_all(w.join("target/debug")).unwrap();
        std::fs::create_dir_all(w.join(".git")).unwrap();
        std::fs::write(w.join("Cargo.toml"), "[package]\n").unwrap();
        std::fs::write(w.join("target/debug/junk"), "x").unwrap();
        std::fs::write(w.join(".git/HEAD"), "x").unwrap();
        let out_dir = t.join("debug/deps");
        let unit = unit_in(
            &w,
            &[
                "--crate-name",
                "x",
                "src/lib.rs",
                "--crate-type",
                "lib",
                "--out-dir",
                out_dir.to_str().unwrap(),
            ],
            &[("CARGO_MANIFEST_DIR", w.to_str().unwrap())],
        );
        let p = prepare(&unit, None, &tc(), &HashCache::new(), None, &[], 1 << 30).unwrap();
        let ws = w.to_str().unwrap();
        let mut paths: Vec<&str> = p.spec.inputs.iter().map(|i| i.path.as_str()).collect();
        paths.sort_unstable();
        assert_eq!(
            paths,
            [
                format!("{ws}/Cargo.toml"),
                format!("{ws}/src/lib.rs"),
                format!("{ws}/src/main.rs")
            ]
        );
        let lens: Vec<usize> = p.spec.roots.iter().map(String::len).collect();
        assert!(lens.windows(2).all(|l| l[0] >= l[1]), "{:?}", p.spec.roots);
        for r in [ws.to_string(), format!("{ws}/src"), s(&t), s(&out_dir)] {
            assert!(p.spec.roots.contains(&r), "{r} in {:?}", p.spec.roots);
            assert!(p.spec.dirs.contains(&r), "{r} in {:?}", p.spec.dirs);
        }
        assert!(!p.spec.links && p.spec.link.is_none());
        assert_eq!(p.spec.toolchain, [1; 32]);
        assert_eq!(p.spec.toolchain_id, tc().id());
        assert_eq!(p.spec.cwd, ws);
        assert_eq!(
            p.max_ship,
            1 << 30,
            "checked by run, against what the peer needs"
        );
    }

    /// A registry crate built with `CARGO_HOME` a link to the real one (a pool slot's): cargo
    /// names its crate root through the link, and rustc's working dir is the package's real
    /// dir (the link resolved). The wrapper remaps both, so the unit ships, the working dir
    /// a root of the job.
    #[cfg(unix)]
    #[test]
    fn registry_crate_under_a_linked_cargo_home_ships() {
        let (td, _w, t) = layout();
        let root = td.path().canonicalize().unwrap();
        let real = root.join("home/.cargo");
        let pkg = real.join("registry/src/index-1/dep-1.0.0");
        std::fs::create_dir_all(pkg.join("src")).unwrap();
        std::fs::write(pkg.join("src/lib.rs"), "pub fn d() {}\n").unwrap();
        std::fs::write(pkg.join("Cargo.toml"), "[package]\n").unwrap();
        let link = root.join("pool/slot-0.cargo-home");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let via_link = link.join("registry/src/index-1/dep-1.0.0");
        let out_dir = t.join("debug/deps");
        let unit = unit_in(
            &pkg,
            &[
                "--crate-name",
                "dep",
                &s(&via_link.join("src/lib.rs")),
                "--crate-type",
                "lib",
                "--out-dir",
                &s(&out_dir),
            ],
            &[
                ("CARGO_HOME", &s(&link)),
                (crate::key::REAL_CARGO_HOME_VAR, &s(&real)),
                ("CARGO_MANIFEST_DIR", &s(&via_link)),
            ],
        );
        assert_eq!(eligible(&unit, &tc()), Ok(()));
        let p = prepare(&unit, None, &tc(), &HashCache::new(), None, &[], 1 << 30).unwrap();
        let paths: Vec<&str> = p.spec.inputs.iter().map(|i| i.path.as_str()).collect();
        assert!(
            paths.contains(&s(&via_link.join("src/lib.rs")).as_str()),
            "{paths:?}"
        );
        assert!(p.spec.roots.contains(&s(&pkg)), "{:?}", p.spec.roots);
    }

    /// A first compile (no manifest yet) ships what the build script set for rustc
    /// (`cargo:rustc-env`), so an `env!` of it reads the same there; a variable it set that
    /// cargo did not pass on is not invented.
    #[test]
    fn prepare_ships_build_script_env_first_time() {
        let (_td, w, t) = layout();
        std::fs::write(w.join("Cargo.toml"), "[package]\n").unwrap();
        let build = t.join("debug/build/x-1a2b");
        std::fs::create_dir_all(build.join("out")).unwrap();
        std::fs::write(
            build.join("output"),
            b"warning: caf\xe9\ncargo:rustc-env=BUILD_TRIPLE=aarch64-apple-darwin\n\
              cargo:rustc-env=NOT_PASSED=1\n",
        )
        .unwrap();
        let out_dir = t.join("debug/deps");
        let unit = unit_in(
            &w,
            &[
                "--crate-name",
                "x",
                "src/lib.rs",
                "--crate-type",
                "lib",
                "--out-dir",
                out_dir.to_str().unwrap(),
            ],
            &[
                ("CARGO_MANIFEST_DIR", w.to_str().unwrap()),
                ("OUT_DIR", build.join("out").to_str().unwrap()),
                ("BUILD_TRIPLE", "aarch64-apple-darwin"),
                ("SECRET_TOKEN", "t"),
            ],
        );
        let p = prepare(&unit, None, &tc(), &HashCache::new(), None, &[], 1 << 30).unwrap();
        let names: Vec<&str> = p.spec.env.iter().map(|(k, _)| k.as_str()).collect();
        assert!(names.contains(&"BUILD_TRIPLE"), "{names:?}");
        assert!(!names.contains(&"NOT_PASSED"), "{names:?}");
        assert!(!names.contains(&"SECRET_TOKEN"), "{names:?}");
    }

    /// A clippy unit ships the clippy config its key hashed (a workspace
    /// member's is often the workspace root's, outside `CARGO_MANIFEST_DIR`), manifest or no
    /// manifest: the peer's clippy-driver finds it where this one does. One it can't ship
    /// (outside the checkout, target dir and `CARGO_HOME`), or `CLIPPY_CONF_DIR`, keeps the
    /// unit here.
    #[test]
    fn clippy_ships_its_config() {
        let (td, w, t) = layout();
        let member = w.join("crates/a");
        std::fs::create_dir_all(member.join("src")).unwrap();
        std::fs::write(member.join("src/lib.rs"), "pub fn a() {}\n").unwrap();
        std::fs::write(w.join("clippy.toml"), "disallowed-methods = []\n").unwrap();
        let out_dir = s(&t.join("debug/deps"));
        let clippy_unit = |extra: &[(&str, &str)]| {
            let mut env = vec![
                ("CARGO_MANIFEST_DIR", member.to_str().unwrap()),
                ("CLIPPY_ARGS", ""),
            ];
            env.extend_from_slice(extra);
            let argv = [
                "--crate-name",
                "a",
                "crates/a/src/lib.rs",
                "--crate-type",
                "lib",
                "--emit=dep-info,metadata",
                "--out-dir",
                &out_dir,
            ];
            let mut u = unit_in(&w, &argv, &env);
            u.tools = vec![PathBuf::from("clippy-driver"), PathBuf::from("rustc")];
            u
        };
        let conf = s(&w.join("clippy.toml"));
        let shipped = |u: &Unit, m: Option<&DepInfo>| {
            prepare(u, m, &tc(), &HashCache::new(), None, &[], 1 << 30)
                .map(|p| p.spec.inputs.iter().any(|i| i.path == conf))
        };
        let unit = clippy_unit(&[]);
        assert_eq!(shipped(&unit, None), Ok(true), "without a manifest");
        let manifest = DepInfo {
            files: vec![member.join("src/lib.rs")],
            env: vec![],
        };
        assert_eq!(shipped(&unit, Some(&manifest)), Ok(true), "with one");
        // A plain rustc unit reads no clippy config.
        let mut plain = clippy_unit(&[]);
        plain.tools = vec![PathBuf::from("rustc")];
        assert_eq!(shipped(&plain, Some(&manifest)), Ok(false));
        let dir = s(&w);
        assert_eq!(
            shipped(&clippy_unit(&[("CLIPPY_CONF_DIR", &dir)]), None),
            Err(NotEligible("CLIPPY_CONF_DIR"))
        );
        // The config the key finds lies above the checkout: it can't ship.
        std::fs::remove_file(w.join("clippy.toml")).unwrap();
        let above = td.path().canonicalize().unwrap().join(".clippy.toml");
        std::fs::write(&above, "").unwrap();
        assert_eq!(shipped(&clippy_unit(&[]), None), Err(CLIPPY_CONF_OUTSIDE));
        std::fs::remove_file(&above).unwrap();
        assert_eq!(shipped(&clippy_unit(&[]), None), Ok(false), "none at all");
    }

    /// What a [`RemoteSink`] was given.
    #[derive(Default)]
    struct Taken {
        rmeta: Vec<PathBuf>,
    }

    impl RemoteSink for Taken {
        fn rmeta(&mut self, path: &Path, _: &[u8], _: &[u8]) -> io::Result<()> {
            self.rmeta.push(path.to_path_buf());
            Ok(())
        }
        fn output_line(&mut self, _: bool, _: Vec<u8>) {}
        fn progress(&mut self) {}
    }

    /// A peer printing more than [`MAX_REMOTE_OUTPUT`] fails the job, so the unit is built
    /// here, and its output is taken no further.
    #[cfg(unix)]
    #[test]
    fn remote_output_past_its_cap_fails_the_job() {
        #[derive(Default)]
        struct Counted(u64);
        impl RemoteSink for Counted {
            fn rmeta(&mut self, _: &Path, _: &[u8], _: &[u8]) -> io::Result<()> {
                Ok(())
            }
            fn output_line(&mut self, _: bool, b: Vec<u8>) {
                self.0 += b.len() as u64;
            }
            fn progress(&mut self) {}
        }
        let (td, w, t) = layout();
        let (unit, _, _) = lib_unit(&w, &t, &[]);
        let p = prepare(&unit, None, &tc(), &HashCache::new(), None, &[], 1 << 30).unwrap();
        let store = Store::open(&td.path().join("store"), u64::MAX).unwrap();
        let line = vec![b'w'; 1 << 20];
        // The last line takes it past the cap; the peer writes nothing after it.
        let lines = (MAX_REMOTE_OUTPUT >> 20) as usize + 1;
        let mut replies = vec![PeerReply::Stdout(line.clone())];
        replies.extend((1..lines).map(|_| PeerReply::Stderr(line.clone())));
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let peer = fake_peer(b, replies, HashMap::new());
        let mut session = crate::remote::transport::Session::over(a);
        let mut sink = Counted::default();
        let r = run(&mut session, &p, &store, Duration::from_secs(10), &mut sink);
        drop(session);
        peer.join().unwrap();
        match r {
            RemoteResult::Failed(FallbackReason::Transfer, text) => {
                assert!(text.contains("printed over"), "{text}");
            }
            other => panic!("{other:?}"),
        }
        assert!(sink.0 <= MAX_REMOTE_OUTPUT, "{} bytes taken", sink.0);
    }

    /// A peer on `stream` that takes the job, needs nothing, says `Ready`, sends `replies`
    /// (an empty `Pushed` after `Outputs` when the job asks for pushes), then serves pulls of
    /// `blobs` until the client is done.
    fn fake_peer(
        stream: crate::sys::net::UnixStream,
        replies: Vec<PeerReply>,
        blobs: HashMap<Digest, Vec<u8>>,
    ) -> std::thread::JoinHandle<Vec<Digest>> {
        use crate::protocol::{read_frame, write_frame};
        std::thread::spawn(move || {
            let mut pulled = Vec::new();
            let mut s = &stream;
            let Ok(PeerMsg::Job(spec)) = read_frame::<_, PeerMsg>(&mut s) else {
                return pulled;
            };
            let mut all = vec![PeerReply::Need(vec![]), PeerReply::Ready { queued_us: 0 }];
            for r in replies {
                let outputs = matches!(r, PeerReply::Outputs(_));
                all.push(r);
                if outputs && spec.push {
                    all.push(PeerReply::Pushed(Vec::new()));
                }
            }
            for r in &all {
                if write_frame(&mut s, r).is_err() {
                    return pulled;
                }
            }
            while let Ok(PeerMsg::Pull { list, .. }) = read_frame::<_, PeerMsg>(&mut s) {
                for (d, _) in list {
                    pulled.push(d);
                    let data = blobs.get(&d).cloned().unwrap_or_default();
                    let blob = PeerReply::Blob {
                        digest: d,
                        offset: 0,
                        enc: crate::remote::proto::Enc::Raw,
                        data,
                        last: true,
                    };
                    if write_frame(&mut s, &blob).is_err() {
                        return pulled;
                    }
                }
            }
            pulled
        })
    }

    /// A lib unit `a` in [`layout`]'s checkout, its outputs in the target's deps dir, with
    /// `extra` args; its `.d` and rmeta paths.
    fn lib_unit(w: &Path, t: &Path, extra: &[&str]) -> (Unit, PathBuf, PathBuf) {
        let out_dir = s(&t.join("debug/deps"));
        let mut argv = vec![
            "--crate-name",
            "a",
            "src/lib.rs",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata",
            "--out-dir",
            &out_dir,
        ];
        argv.extend_from_slice(extra);
        let unit = unit_in(w, &argv, &[("CARGO_MANIFEST_DIR", w.to_str().unwrap())]);
        let d = crate::daemon::ingest::dep_info_path(&unit.args).unwrap();
        let rmeta = crate::daemon::ingest::rmeta_path(&unit.args).unwrap();
        (unit, d, rmeta)
    }

    /// Run `p` against a [`fake_peer`] that succeeds with a `.d` of `dep` and an rmeta (streamed
    /// first if `stream`): the result, the rmetas published, and the digests pulled.
    fn run_fake(
        p: &Prepared,
        store: &Store,
        (d_path, rmeta_path): (&Path, &Path),
        dep: Vec<u8>,
        stream: bool,
    ) -> (RemoteResult, usize, Vec<Digest>) {
        let digest = |b: &[u8]| *blake3::hash(b).as_bytes();
        let rmeta = b"rmeta bytes".to_vec();
        let mut replies = Vec::new();
        if stream {
            replies.push(PeerReply::Rmeta {
                path: s(rmeta_path),
                dep_info: dep.clone(),
                size: rmeta.len() as u64,
                enc: crate::remote::proto::Enc::Raw,
                data: rmeta.clone(),
            });
        }
        let out = |path: &Path, data: &[u8]| RemoteOutput {
            path: s(path),
            digest: digest(data),
            executable: false,
            size: data.len() as u64,
            within: None,
        };
        replies.push(PeerReply::Exit { code: 0 });
        replies.push(PeerReply::Outputs(vec![
            out(d_path, &dep),
            out(rmeta_path, &rmeta),
        ]));
        let blobs = HashMap::from([(digest(&dep), dep.clone()), (digest(&rmeta), rmeta)]);
        let (a, b) = crate::sys::net::UnixStream::pair().unwrap();
        let peer = fake_peer(b, replies, blobs);
        let mut session = crate::remote::transport::Session::over(a);
        let mut sink = Taken::default();
        let r = run(&mut session, p, store, Duration::from_secs(10), &mut sink);
        drop(session);
        (r, sink.rmeta.len(), peer.join().unwrap())
    }

    /// A file the peer's compile read past the job's roots (its `.d` names it:
    /// a profile or an `include_bytes!` of an absolute path no manifest named yet) was the
    /// peer's own, not this machine's: the result is discarded, its rmeta never published.
    #[test]
    fn peer_read_of_a_file_not_shipped_is_discarded() {
        let (td, w, t) = layout();
        let (unit, d_path, rmeta_path) = lib_unit(&w, &t, &[]);
        let p = prepare(&unit, None, &tc(), &HashCache::new(), None, &[], 1 << 30).unwrap();
        let store = Store::open(&td.path().join("store"), u64::MAX).unwrap();
        let src = s(&w.join("src/lib.rs"));
        let dep = |extra: &str| format!("{}: {src}{extra}\n\n{src}:\n", s(&d_path)).into_bytes();
        let elsewhere = td.path().join("pgo/merged.profdata");
        for stream in [true, false] {
            let read = format!(" {}", s(&elsewhere));
            let (r, published, _) =
                run_fake(&p, &store, (&d_path, &rmeta_path), dep(&read), stream);
            match r {
                RemoteResult::Failed(FallbackReason::Scan, text) => {
                    assert!(text.contains("merged.profdata"), "{text}");
                    assert_eq!(told_reason(FallbackReason::Scan, &text), "scan");
                }
                other => panic!("streamed {stream}: {other:?}"),
            }
            assert_eq!(published, 0, "never published");
        }
        // Inside the roots (relative to the working dir too): taken.
        let inside = format!(" {} src/lib.rs", s(&t.join("debug/deps/x.txt")));
        let (r, published, _) = run_fake(&p, &store, (&d_path, &rmeta_path), dep(&inside), true);
        assert!(matches!(r, RemoteResult::Success { .. }), "{r:?}");
        assert_eq!(published, 1);
    }

    /// An input named as Windows can't name a file keeps its unit off a Windows peer, not off
    /// others.
    #[test]
    fn inputs_windows_cannot_write_stay_off_its_peers() {
        for ok in ["/w/src/lib.rs", "/w/../a b/com10.rs", "/w/auxiliary/x.y"] {
            assert!(windows_writes(ok), "{ok}");
        }
        for bad in [
            "/w/src/aux.rs",
            "/w/CON/x.rs",
            "/w/lpt1",
            "/w/a:b.rs",
            "/w/end./x",
        ] {
            assert!(!windows_writes(bad), "{bad}");
        }
        let (_td, w, t) = layout();
        std::fs::write(w.join("src/aux.rs"), "").unwrap();
        let (unit, _, _) = lib_unit(&w, &t, &[]);
        let p = prepare(&unit, None, &tc(), &HashCache::new(), None, &[], 1 << 30).unwrap();
        let there = unwritable_there(&p, "x86_64-pc-windows-msvc");
        if !cfg!(windows) {
            assert!(
                there.is_some_and(|f| f.ends_with("src/aux.rs")),
                "{there:?}"
            );
        }
        assert_eq!(unwritable_there(&p, &p.spec.toolchain_id.host), None);
    }

    /// The peer goes away once every output is here, before it is told so: the job is done.
    #[test]
    fn a_session_that_breaks_after_the_last_output_fails_nothing() {
        use crate::protocol::{read_frame, write_frame};
        struct Joins(Option<std::thread::JoinHandle<()>>);
        impl RemoteSink for Joins {
            fn rmeta(&mut self, _: &Path, _: &[u8], _: &[u8]) -> io::Result<()> {
                Ok(())
            }
            fn output_line(&mut self, _: bool, _: Vec<u8>) {}
            fn progress(&mut self) {}
            fn exited(&mut self) {
                self.0.take().unwrap().join().unwrap();
            }
        }
        let (td, w, t) = layout();
        let (unit, d_path, rmeta_path) = lib_unit(&w, &t, &[]);
        let p = prepare(&unit, None, &tc(), &HashCache::new(), None, &[], 1 << 30).unwrap();
        let store = Store::open(&td.path().join("store"), u64::MAX).unwrap();
        let src = s(&w.join("src/lib.rs"));
        let dep = format!("{}: {src}\n\n{src}:\n", s(&d_path)).into_bytes();
        let mut outs = Vec::new();
        for (path, data) in [(&d_path, dep), (&rmeta_path, b"rmeta".to_vec())] {
            let digest = *blake3::hash(&data).as_bytes();
            let mut blob = store.blob_writer(digest).unwrap();
            blob.write(&data).unwrap();
            blob.finish().unwrap();
            outs.push(RemoteOutput {
                path: s(path),
                digest,
                executable: false,
                size: data.len() as u64,
                within: None,
            });
        }
        let (a, b) = crate::sys::net::UnixStream::pair().unwrap();
        let peer = std::thread::spawn(move || {
            let mut s = &b;
            let _: PeerMsg = read_frame(&mut s).unwrap();
            for reply in [
                PeerReply::Need(vec![]),
                PeerReply::Ready { queued_us: 0 },
                PeerReply::Exit { code: 0 },
                PeerReply::Outputs(outs),
                PeerReply::Pushed(vec![]),
            ] {
                write_frame(&mut s, &reply).unwrap();
            }
        });
        let mut session = crate::remote::transport::Session::over(a);
        let mut sink = Joins(Some(peer));
        let got = run(&mut session, &p, &store, Duration::from_secs(10), &mut sink);
        assert!(matches!(got, RemoteResult::Success { .. }), "{got:?}");
    }

    /// An MSVC linker's options start with `/` and are no paths; the values they give are, and
    /// so is a drive path.
    #[test]
    fn link_arg_paths_of_an_msvc_linker() {
        let paths = |env: &str, arg: &str| {
            let argv = ["src/main.rs", "-C", &format!("link-arg={arg}")].map(Into::into);
            let crate::args::Parsed::Args(mut a) = crate::args::parse(&argv, Path::new("/w"))
            else {
                panic!("unparsed");
            };
            a.target_cfg = Some(Arc::new(crate::toolchain::TargetCfg {
                env: env.into(),
                ..Default::default()
            }));
            // One in a `-Wl,` list is read twice.
            let mut all = link_arg_paths(&a);
            all.dedup();
            all
        };
        let none: Vec<PathBuf> = Vec::new();
        assert_eq!(paths("msvc", "/STACK:8388608"), none);
        assert_eq!(paths("msvc", "/NOLOGO"), none);
        assert_eq!(
            paths("msvc", r"/PDB:C:\out\a.pdb"),
            [PathBuf::from(r"C:\out\a.pdb")]
        );
        assert_eq!(paths("msvc", r"D:\a.res"), [PathBuf::from(r"D:\a.res")]);
        assert_eq!(
            paths("gnu", r"-Wl,-Map=C:\a.map"),
            [PathBuf::from(r"C:\a.map")]
        );
        assert_eq!(
            paths("", "-Wl,-map,/abs/a.txt"),
            [PathBuf::from("/abs/a.txt")]
        );
    }

    /// A job lists the libraries its unit's dependencies lead to, not every one in its deps
    /// dir, when each of those was asked of this daemon; else all of them.
    #[test]
    fn a_job_lists_its_own_dependencies_only() {
        let (_td, w, t) = layout();
        let deps = t.join("debug/deps");
        let out = s(&deps);
        for i in 0..500 {
            std::fs::write(deps.join(format!("libstale{i}-1.rmeta")), i.to_string()).unwrap();
        }
        for f in [
            "libmacs-1.so",
            "libtop-1.rmeta",
            "libleaf-1.rmeta",
            "libother-1.so",
        ] {
            std::fs::write(deps.join(f), f).unwrap();
        }
        let ext = |name: &str, file: &str| format!("{name}={}", s(&deps.join(file)));
        let asked = |name: &str, kind: &str, emit: &str, extra: &[&str]| {
            let mut v = vec![
                "--crate-name",
                name,
                "src/lib.rs",
                "--crate-type",
                kind,
                emit,
            ];
            v.extend(["--out-dir", &out, "-C", "extra-filename=-1"]);
            v.extend(extra);
            let mut a = unit_in(&w, &v, &[]).args;
            a.target_cfg = Some(Arc::new(crate::toolchain::TargetCfg {
                os: "linux".into(),
                family: "unix".into(),
                ..Default::default()
            }));
            note_unit(&a);
        };
        let dep = format!("dependency={out}");
        let top = ext("top", "libtop-1.rmeta");
        let listed = || {
            let (unit, _, _) = lib_unit(&w, &t, &["-L", &dep, "--extern", &top]);
            let started = std::time::Instant::now();
            let p = prepare(&unit, None, &tc(), &HashCache::new(), None, &[], 1 << 30).unwrap();
            let took = started.elapsed();
            let mut names: Vec<String> = (p.spec.inputs.iter())
                .filter_map(|i| {
                    Some(
                        i.path
                            .strip_prefix(&out)?
                            .trim_start_matches(['/', '\\'])
                            .into(),
                    )
                })
                .collect();
            names.sort();
            println!("{} libraries listed in {took:?}", names.len());
            names
        };
        let lib = "--emit=metadata";
        asked("macs", "proc-macro", "--emit=link", &[]);
        let (leaf, macs) = (ext("leaf", "libleaf-1.rmeta"), ext("macs", "libmacs-1.so"));
        asked("top", "lib", lib, &["--extern", &leaf, "--extern", &macs]);
        assert_eq!(listed().len(), 504, "leaf was never asked for");
        asked("leaf", "lib", lib, &[]);
        assert_eq!(
            listed(),
            ["libleaf-1.rmeta", "libmacs-1.so", "libtop-1.rmeta"]
        );
        // One of them isn't there: nothing is left out on a guess.
        std::fs::remove_file(deps.join("libleaf-1.rmeta")).unwrap();
        assert_eq!(listed().len(), 503);
    }

    /// A streamed rmeta's part that brings nothing fails the job, first or later: a peer sending
    /// them would keep it going for good. An empty rmeta is one empty part.
    #[test]
    fn an_empty_part_of_a_streamed_rmeta_is_refused() {
        let (td, w, t) = layout();
        let (unit, d_path, _) = lib_unit(&w, &t, &[]);
        let p = prepare(&unit, None, &tc(), &HashCache::new(), None, &[], 1 << 30).unwrap();
        let store = Store::open(&td.path().join("store"), u64::MAX).unwrap();
        let src = s(&w.join("src/lib.rs"));
        let dep = format!("{}: {src}\n\n{src}:\n", s(&d_path)).into_bytes();
        // Whether each part of an rmeta of `size` bytes is taken, and whether it is whole then.
        let take = |size: u64, parts: &[&[u8]]| -> (Vec<bool>, bool) {
            let mut got = Got {
                streaming: Some(("x.rmeta".into(), dep.clone(), size, Vec::new())),
                ..Got::default()
            };
            let (mut sink, mut phases) = (Taken::default(), Phases::default());
            let mut part = |b: &[u8]| {
                let data = b.to_vec();
                rmeta_part(&p, &store, &mut sink, &mut phases, &mut got, Enc::Raw, data).is_ok()
            };
            let taken = parts.iter().map(|b| part(b)).collect();
            (taken, got.rmeta)
        };
        assert_eq!(take(4, &[b""]), (vec![false], false));
        assert_eq!(take(4, &[b"ab", b""]), (vec![true, false], false));
        assert_eq!(take(4, &[b"ab", b"cd"]), (vec![true, true], true));
        assert_eq!(take(0, &[b""]), (vec![true], true));
    }

    /// The rmeta the peer streamed is stored from the bytes it came with
    /// (checked against its digest), not pulled a second time.
    #[test]
    fn streamed_rmeta_not_pulled_again() {
        let (td, w, t) = layout();
        let (unit, d_path, rmeta_path) = lib_unit(&w, &t, &[]);
        let p = prepare(&unit, None, &tc(), &HashCache::new(), None, &[], 1 << 30).unwrap();
        let store = Store::open(&td.path().join("store"), u64::MAX).unwrap();
        let src = s(&w.join("src/lib.rs"));
        let dep = format!("{}: {src}\n\n{src}:\n", s(&d_path)).into_bytes();
        let rmeta = *blake3::hash(b"rmeta bytes").as_bytes();
        let (r, published, pulled) =
            run_fake(&p, &store, (&d_path, &rmeta_path), dep.clone(), true);
        assert!(matches!(r, RemoteResult::Success { .. }), "{r:?}");
        assert_eq!(published, 1);
        assert_eq!(pulled, vec![*blake3::hash(&dep).as_bytes()], "only the .d");
        assert!(store.has_blob(&rmeta), "stored from the streamed bytes");
    }

    /// A profile-guided compile's profile is an input: shipped under the roots
    /// (cargo-pgo's `<target>/pgo-profiles`), the unit kept here past them.
    #[test]
    fn profile_shipped_or_kept_here() {
        let (td, w, t) = layout();
        let inside = t.join("pgo-profiles/merged.profdata");
        let outside = td
            .path()
            .canonicalize()
            .unwrap()
            .join("pgo/merged.profdata");
        for f in [&inside, &outside] {
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, "profile").unwrap();
        }
        for (opt, flag) in [
            ("-C", "profile-use"),
            ("-C", "profile-sample-use"),
            ("-Z", "profile-sample-use"),
        ] {
            let spelled = |f: &Path| {
                [
                    vec![opt.to_string(), format!("{flag}={}", s(f))],
                    vec![format!("{opt}{flag}={}", s(f))],
                ]
            };
            for v in spelled(&inside) {
                let extra: Vec<&str> = v.iter().map(String::as_str).collect();
                let (unit, _, _) = lib_unit(&w, &t, &extra);
                let p = prepare(&unit, None, &tc(), &HashCache::new(), None, &[], 1 << 30).unwrap();
                assert!(
                    p.spec.inputs.iter().any(|i| i.path == s(&inside)),
                    "{v:?} ships the profile"
                );
            }
            for v in spelled(&outside) {
                let extra: Vec<&str> = v.iter().map(String::as_str).collect();
                let (unit, _, _) = lib_unit(&w, &t, &extra);
                let r = prepare(&unit, None, &tc(), &HashCache::new(), None, &[], 1 << 30);
                assert_eq!(r.unwrap_err(), OUTSIDE, "{v:?}");
            }
        }
    }

    /// The peer prefixes only the job's roots; an output named past them, or a
    /// path a linking unit's link args name that is no input there, would be written to the
    /// peer's own file. Such a unit stays here.
    #[cfg(unix)]
    #[test]
    fn outputs_outside_the_roots_kept_here() {
        let (td, w, t) = layout();
        let elsewhere = td.path().canonicalize().unwrap().join("elsewhere");
        let prep = |extra: &[&str], link: Option<&LinkIdentity>| {
            let (unit, _, _) = lib_unit(&w, &t, extra);
            prepare(&unit, None, &tc(), &HashCache::new(), link, &[], 1 << 30).map(|_| ())
        };
        assert_eq!(prep(&[], None), Ok(()));
        let asm_out = format!("--emit=asm={}", s(&elsewhere.join("x.s")));
        assert_eq!(prep(&[&asm_out], None), Err(OUTPUT_OUTSIDE));
        let asm_in = format!("--emit=asm={}", s(&t.join("debug/x.s")));
        assert_eq!(prep(&[&asm_in], None), Ok(()), "under the target dir");

        let bin = |extra: &[&str]| {
            let out_dir = s(&t.join("debug/deps"));
            let mut argv = vec![
                "--crate-name",
                "app",
                "src/main.rs",
                "--crate-type",
                "bin",
                "--emit=dep-info,link",
                "--out-dir",
                &out_dir,
            ];
            argv.extend_from_slice(extra);
            let unit = unit_in(&w, &argv, &[("CARGO_MANIFEST_DIR", w.to_str().unwrap())]);
            prepare(
                &unit,
                None,
                &tc(),
                &HashCache::new(),
                Some(&link()),
                &[],
                1 << 30,
            )
            .map(|_| ())
        };
        assert_eq!(bin(&[]), Ok(()));
        let tool = s(&elsewhere.join("bin/tool"));
        assert_eq!(
            bin(&["-o", &tool]),
            Err(OUTPUT_OUTSIDE),
            "-o past the roots"
        );
        let in_target = s(&t.join("debug/tool"));
        assert_eq!(bin(&["-o", &in_target]), Ok(()));
        let map = format!("link-arg=-Wl,-map,{}", s(&elsewhere.join("map.txt")));
        assert_eq!(bin(&["-C", &map]), Err(OUTPUT_OUTSIDE), "a linker map");
        let map_in = format!("link-arg=-Wl,-map,{}", s(&t.join("debug/map.txt")));
        assert_eq!(bin(&["-C", &map_in]), Ok(()));
        // A dir (an rpath) is read, never written: no reason to stay.
        std::fs::create_dir_all(&elsewhere).unwrap();
        let rpath = format!("link-arg=-Wl,-rpath,{}", s(&elsewhere));
        assert_eq!(bin(&["-C", &rpath]), Ok(()));
    }

    /// A variable the compile read (`# env-dep:`) must have had on the peer the
    /// value it has here, set or unset: an `option_env!` of a variable that was not shipped
    /// compiles there with it unset and would be stored under this machine's value. Such a
    /// result is discarded (its streamed rmeta never published) and the unit compiles here.
    #[test]
    fn env_read_differently_on_the_peer_is_discarded() {
        let (td, w, t) = layout();
        let out_dir = s(&t.join("debug/deps"));
        let argv = [
            "--crate-name",
            "a",
            "src/lib.rs",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata",
            "--out-dir",
            &out_dir,
        ];
        let env = [
            ("CARGO_MANIFEST_DIR", w.to_str().unwrap()),
            ("GIT_HASH", "abc123"),
        ];
        let unit = unit_in(&w, &argv, &env);
        let p = prepare(&unit, None, &tc(), &HashCache::new(), None, &[], 1 << 30).unwrap();
        assert!(
            !p.spec.env.iter().any(|(k, _)| k == "GIT_HASH"),
            "not shipped: no manifest names it"
        );
        let d_path = crate::daemon::ingest::dep_info_path(&unit.args).unwrap();
        let rmeta_path = crate::daemon::ingest::rmeta_path(&unit.args).unwrap();
        let src = s(&w.join("src/lib.rs"));
        let dep = |env_line: &str| {
            format!("{}: {src}\n\n{src}:\n\n{env_line}\n", s(&d_path)).into_bytes()
        };
        let store = Store::open(&td.path().join("store"), u64::MAX).unwrap();
        let run_with = |d: Vec<u8>, stream_rmeta: bool| {
            let (a, b) = crate::sys::net::UnixStream::pair().unwrap();
            let rmeta = b"rmeta".to_vec();
            let digest = |b: &[u8]| *blake3::hash(b).as_bytes();
            let mut replies = Vec::new();
            if stream_rmeta {
                replies.push(PeerReply::Rmeta {
                    path: s(&rmeta_path),
                    dep_info: d.clone(),
                    size: rmeta.len() as u64,
                    enc: crate::remote::proto::Enc::Raw,
                    data: rmeta.clone(),
                });
            }
            let out = |path: &Path, data: &[u8]| RemoteOutput {
                path: s(path),
                digest: digest(data),
                executable: false,
                size: data.len() as u64,
                within: None,
            };
            replies.push(PeerReply::Exit { code: 0 });
            replies.push(PeerReply::Outputs(vec![
                out(&d_path, &d),
                out(&rmeta_path, &rmeta),
            ]));
            let blobs = HashMap::from([(digest(&d), d.clone()), (digest(&rmeta), rmeta)]);
            let peer = fake_peer(b, replies, blobs);
            let mut session = crate::remote::transport::Session::over(a);
            let mut sink = Taken::default();
            let mut held = store.pending(&[]);
            let r = run_held(
                &mut session,
                &p,
                &store,
                &mut held,
                Duration::from_secs(10),
                &mut sink,
                &mut Phases::default(),
            );
            drop(session);
            peer.join().unwrap();
            if let RemoteResult::Success { outputs } = &r {
                // An eviction pass before the entry is stored (the caller drops `held` after
                // that) keeps the pulled outputs.
                store.evict_to(|_| 0).unwrap();
                for o in outputs {
                    assert!(store.has_blob(&o.digest), "{} was evicted", o.path);
                }
            }
            drop(held);
            (r, sink.rmeta.len())
        };
        // Read unset there, set here: the streamed rmeta is refused, and so is the `.d`.
        for streamed in [true, false] {
            let (r, published) = run_with(dep("# env-dep:GIT_HASH"), streamed);
            match r {
                RemoteResult::Failed(FallbackReason::Scan, text) => {
                    assert!(text.contains("GIT_HASH"), "{text}");
                    assert!(!text.contains("abc123"), "no value is logged: {text}");
                    // Told as what it is, counted as a scan.
                    assert_eq!(told_reason(FallbackReason::Scan, &text), "env mismatch");
                }
                other => panic!("streamed {streamed}: {other:?}"),
            }
            assert_eq!(published, 0, "never published");
        }
        assert_eq!(
            told_reason(FallbackReason::Scan, "the peer's outputs lack x"),
            "scan"
        );
        // Read with another value: refused too.
        let (r, _) = run_with(dep("# env-dep:GIT_HASH=zzz"), true);
        assert!(
            matches!(r, RemoteResult::Failed(FallbackReason::Scan, _)),
            "{r:?}"
        );
        // Read as it is here: taken.
        let (r, published) = run_with(dep("# env-dep:GIT_HASH=abc123"), true);
        assert!(matches!(r, RemoteResult::Success { .. }), "{r:?}");
        assert_eq!(published, 1);
    }

    /// A compile nobody wants any more is given up while its outputs are pulled,
    /// as in every other phase: the pull stops at the next frame, and nothing of the blob it
    /// was receiving is stored.
    #[test]
    fn cancelled_while_pulling_outputs() {
        use crate::protocol::{read_frame, write_frame};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let (td, w, t) = layout();
        let out_dir = s(&t.join("debug/deps"));
        let argv = [
            "--crate-name",
            "a",
            "src/lib.rs",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata",
            "--out-dir",
            &out_dir,
        ];
        let unit = unit_in(&w, &argv, &[("CARGO_MANIFEST_DIR", w.to_str().unwrap())]);
        let p = prepare(&unit, None, &tc(), &HashCache::new(), None, &[], 1 << 30).unwrap();
        let d_path = crate::daemon::ingest::dep_info_path(&unit.args).unwrap();
        let rmeta_path = crate::daemon::ingest::rmeta_path(&unit.args).unwrap();
        let src = s(&w.join("src/lib.rs"));
        let dep = format!("{}: {src}\n\n{src}:\n", s(&d_path)).into_bytes();
        let rmeta = vec![7u8; 1 << 20];
        let digest = |b: &[u8]| *blake3::hash(b).as_bytes();
        let out = |path: &Path, data: &[u8]| RemoteOutput {
            path: s(path),
            digest: digest(data),
            executable: false,
            size: data.len() as u64,
            within: None,
        };
        let outputs = vec![out(&rmeta_path, &rmeta), out(&d_path, &dep)];
        let store = Store::open(&td.path().join("store"), u64::MAX).unwrap();
        let unwanted = Arc::new(AtomicBool::new(false));

        struct Cancels(Arc<AtomicBool>);
        impl RemoteSink for Cancels {
            fn rmeta(&mut self, _: &Path, _: &[u8], _: &[u8]) -> io::Result<()> {
                Ok(())
            }
            fn output_line(&mut self, _: bool, _: Vec<u8>) {}
            fn progress(&mut self) {}
            fn cancelled(&mut self) -> bool {
                self.0.load(Ordering::SeqCst)
            }
        }

        let (a, b) = crate::sys::net::UnixStream::pair().unwrap();
        let flag = unwanted.clone();
        let (rm, dp) = (rmeta.clone(), dep.clone());
        let replies = vec![
            PeerReply::Need(vec![]),
            PeerReply::Ready { queued_us: 0 },
            PeerReply::Exit { code: 0 },
            PeerReply::Outputs(outputs),
        ];
        let peer = std::thread::spawn(move || {
            let mut s = &b;
            let Ok(PeerMsg::Job(spec)) = read_frame::<_, PeerMsg>(&mut s) else {
                return;
            };
            for r in &replies {
                write_frame(&mut s, r).unwrap();
            }
            if spec.push {
                write_frame(&mut s, &PeerReply::Pushed(Vec::new())).unwrap();
            }
            let Ok(PeerMsg::Pull { list, .. }) = read_frame::<_, PeerMsg>(&mut s) else {
                return;
            };
            // Whoever wanted the compile goes away as the outputs start to come.
            flag.store(true, Ordering::SeqCst);
            for (d, _) in list {
                let data = if d == digest(&rm) { &rm } else { &dp };
                let chunks: Vec<&[u8]> = data.chunks(4096).collect();
                for (i, c) in chunks.iter().enumerate() {
                    let blob = PeerReply::Blob {
                        digest: d,
                        offset: i as u64 * 4096,
                        enc: crate::remote::proto::Enc::Raw,
                        data: c.to_vec(),
                        last: i + 1 == chunks.len(),
                    };
                    if write_frame(&mut s, &blob).is_err() {
                        return;
                    }
                }
            }
            let _ = read_frame::<_, PeerMsg>(&mut s);
        });
        let mut session = crate::remote::transport::Session::over(a);
        let r = run(
            &mut session,
            &p,
            &store,
            Duration::from_secs(60),
            &mut Cancels(unwanted),
        );
        drop(session);
        peer.join().unwrap();
        assert_eq!(r, RemoteResult::Cancelled);
        assert!(!store.has_blob(&digest(&rmeta)), "the pull stopped");
    }

    /// A variable the manifest says the compile reads and that the peer sets
    /// itself (its `PATH`, `HOME`, ...) or that never ships would always read differently
    /// there: the unit stays here, without a wasted job.
    #[test]
    fn env_the_peer_sets_itself_keeps_the_unit_here() {
        let (_td, w, t) = layout();
        let out_dir = s(&t.join("debug/deps"));
        let argv = [
            "--crate-name",
            "a",
            "src/lib.rs",
            "--crate-type",
            "lib",
            "--out-dir",
            &out_dir,
        ];
        let unit = unit_in(&w, &argv, &[("CARGO_MANIFEST_DIR", w.to_str().unwrap())]);
        let manifest = |name: &str| DepInfo {
            files: vec![w.join("src/lib.rs")],
            env: vec![(name.to_string(), None)],
        };
        let prep =
            |m: &DepInfo| prepare(&unit, Some(m), &tc(), &HashCache::new(), None, &[], 1 << 30);
        for name in ["HOME", "PATH", "TMPDIR", "MMRC_DIR", "CARGO_MAKEFLAGS"] {
            assert_eq!(
                prep(&manifest(name)).map(drop),
                Err(PEER_SETS_ENV),
                "{name}"
            );
        }
        assert!(prep(&manifest("GIT_HASH")).is_ok());
    }

    /// Without a manifest, the walk of `CARGO_MANIFEST_DIR` skips what is no
    /// source of this package: target dirs by their marker (whatever their name), the
    /// package's own top-level `target`, version control, nested repositories and linked
    /// worktrees (agent tools keep them under the checkout). It keeps source dirs whose names
    /// only start with `target`, and submodules.
    #[cfg(unix)]
    #[test]
    fn walk_skips_nested_worktrees_and_target_dirs() {
        let (_td, w, t) = layout();
        let files = [
            "Cargo.toml",
            "src/targets/mod.rs",
            "target_os/x.rs",
            "target/debug/junk",
            "build-out/CACHEDIR.TAG",
            "build-out/debug/junk",
            "out2/.rustc_info.json",
            ".git/HEAD",
            ".claude/worktrees/one/.git",
            ".claude/worktrees/one/src/lib.rs",
            "vendor/clone/.git/HEAD",
            "vendor/clone/src/lib.rs",
            "third_party/sub/.git",
            "third_party/sub/data.txt",
            "src/target/deep.rs",
        ];
        for f in files {
            let p = w.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "x").unwrap();
        }
        std::fs::write(
            w.join(".claude/worktrees/one/.git"),
            "gitdir: /elsewhere/.git/worktrees/one\n",
        )
        .unwrap();
        std::fs::write(
            w.join("third_party/sub/.git"),
            "gitdir: ../../.git/modules/sub\n",
        )
        .unwrap();
        let out_dir = s(&t.join("debug/deps"));
        let argv = [
            "--crate-name",
            "x",
            "src/lib.rs",
            "--crate-type",
            "lib",
            "--out-dir",
            &out_dir,
        ];
        let unit = unit_in(&w, &argv, &[("CARGO_MANIFEST_DIR", w.to_str().unwrap())]);
        let p = prepare(&unit, None, &tc(), &HashCache::new(), None, &[], 1 << 30).unwrap();
        let ws = format!("{}/", s(&w));
        let mut paths: Vec<&str> = (p.spec.inputs.iter())
            .filter_map(|i| i.path.strip_prefix(&ws))
            .collect();
        paths.sort_unstable();
        assert_eq!(
            paths,
            [
                "Cargo.toml",
                "src/lib.rs",
                "src/main.rs",
                "src/target/deep.rs",
                "src/targets/mod.rs",
                "target_os/x.rs",
                "third_party/sub/.git",
                "third_party/sub/data.txt",
            ]
        );
    }

    /// Only the wrapper's own remaps; any other `--remap-path-prefix` keeps the
    /// unit local (rustc applies one remap per path: a user's can't chain with the peer's).
    #[test]
    fn wrapper_prefix_eligible_other_remaps_not() {
        let (td, w, t) = layout();
        let sysroot = td.path().canonicalize().unwrap().join("sysroot");
        std::fs::create_dir_all(sysroot.join("lib/rustlib/src/rust")).unwrap();
        let mut tc = tc();
        tc.commit = "20ddd01716a87c0fcf06ae4752d85a4abc15bcdf".into();
        tc.sysroot = sysroot.clone();
        let out_dir = s(&t.join("debug/deps"));
        let body: Vec<String> = ["--crate-name", "x", "src/lib.rs", "--crate-type", "lib"]
            .iter()
            .map(|a| a.to_string())
            .chain(["--out-dir".to_string(), out_dir.clone()])
            .collect();
        let exact = prefix(&unit_raw(&w, &body, &[]), &tc);
        let rust_src = format!(
            "--remap-path-prefix={}=/rustc/{}",
            s(&sysroot.join("lib/rustlib/src/rust")),
            tc.commit
        );
        let src = format!("--remap-path-prefix={}=/mmrc-src", s(&w));
        let target = format!("--remap-path-prefix={}=/mmrc-target", s(&t));
        assert_eq!(exact, [rust_src.clone(), src.clone(), target.clone()]);
        let with = |before: &[&String], after: &[&str]| {
            let mut v: Vec<String> = before.iter().map(|a| a.to_string()).collect();
            v.extend(body.iter().cloned());
            v.extend(after.iter().map(|a| a.to_string()));
            eligible(&unit_raw(&w, &v, &[]), &tc)
        };
        // The exact prefix: eligible.
        assert_eq!(with(&[&rust_src, &src, &target], &[]), Ok(()));
        let user = Err(NotEligible("a --remap-path-prefix of the user's"));
        // Any other remap touching a root, after the exact prefix or instead of it.
        let mine = format!("--remap-path-prefix={}=/mine", s(&w.join("src")));
        assert_eq!(with(&[&rust_src, &src, &target], &[&mine]), user);
        let parent = format!("--remap-path-prefix={}=/up", s(w.parent().unwrap()));
        assert_eq!(with(&[&rust_src, &src, &target], &[&parent]), user);
        assert_eq!(with(&[&rust_src, &src, &target], &[&target]), user);
        assert_eq!(with(&[], &[&rust_src, &src, &target]), user, "trailing");
        assert_eq!(with(&[&rust_src, &target, &src], &[]), user, "reordered");
        assert_eq!(with(&[&src, &target], &[]), user, "no rust-src remap");
        assert_eq!(with(&[&rust_src, &src], &[]), user, "no target remap");
        assert_eq!(with(&[], &[]), user, "no prefix");
        let other_hash = format!(
            "--remap-path-prefix={}=/rustc/{}",
            s(&sysroot.join("lib/rustlib/src/rust")),
            "1".repeat(40)
        );
        assert_eq!(with(&[&other_hash, &src, &target], &[]), user);
        // A remap beyond the prefix can't chain with the peer's, root or not.
        assert_eq!(
            with(
                &[&rust_src, &src, &target],
                &["--remap-path-prefix", "/h=~"]
            ),
            user
        );
    }

    /// A dynamic library (dylib, cdylib, a proc-macro without an install name) is not
    /// eligible for a macOS peer (the target's cfg, which a peer shares); for a Linux one it
    /// is, and so is an rlib, a bin, or a proc macro with an install name for either.
    #[test]
    fn dylib_not_eligible_on_a_macos_peer() {
        let (_td, w, t) = layout();
        let out_dir = s(&t.join("debug/deps"));
        let linux = std::sync::Arc::new(
            crate::toolchain::TargetCfg::parse("target_os=\"linux\"\ntarget_family=\"unix\"\n")
                .unwrap(),
        );
        let mac = Err(NotEligible("a dynamic library on a macOS peer"));
        // A proc macro with the wrapper's `@rpath` install name links alike there.
        let named = [
            "--crate-name",
            "x",
            "src/lib.rs",
            "--crate-type",
            "proc-macro",
            "--out-dir",
            &out_dir,
            "-C",
            "link-arg=-Wl,-install_name,@rpath/libx.dylib",
        ];
        let unit = unit_in(&w, &named, &[]);
        assert!(unit.args.target_cfg.as_deref().unwrap().is_apple());
        assert_eq!(
            eligible(&unit, &tc()),
            Ok(()),
            "a named proc macro on macOS"
        );
        for (ty, input, on_mac_ok) in [
            ("proc-macro", "src/lib.rs", false),
            ("dylib", "src/lib.rs", false),
            ("cdylib", "src/lib.rs", false),
            ("lib", "src/lib.rs", true),
            ("bin", "src/main.rs", true),
        ] {
            let argv = [
                "--crate-name",
                "x",
                input,
                "--crate-type",
                ty,
                "--out-dir",
                &out_dir,
            ];
            let unit = unit_in(&w, &argv, &[]);
            assert!(unit.args.target_cfg.as_deref().unwrap().is_apple());
            let want = if on_mac_ok { Ok(()) } else { mac };
            assert_eq!(eligible(&unit, &tc()), want, "{ty} on macOS");
            let mut on_linux = unit.clone();
            on_linux.args.target_cfg = Some(linux.clone());
            assert_eq!(eligible(&on_linux, &tc()), Ok(()), "{ty} on Linux");
        }
    }

    /// Roots are compared by their lexical form, so a request whose out dir is spelled
    /// another way (`./`, `//`) with the wrapper's prefix is eligible, and its spelling is a root
    /// the peer prefixes; a root with `..` is eligible where a symlink doesn't redirect it.
    #[cfg(unix)]
    #[test]
    fn root_spellings_eligible_and_shipped_as_roots() {
        let (_td, w, t) = layout();
        // The out dir as cargo spells it, the `-L` dir another way (equal by components):
        // each spelling is a root of its own, so the peer prefixes both texts.
        let out_dir = s(&t.join("debug/deps"));
        let spelled = format!("{}//t/./debug/deps", s(t.parent().unwrap()));
        let l = format!("dependency={spelled}");
        let argv = [
            "--crate-name",
            "x",
            "src/lib.rs",
            "--crate-type",
            "lib",
            "--out-dir",
            &out_dir,
            "-L",
            &l,
        ];
        let unit = unit_in(&w, &argv, &[]);
        assert_eq!(unit.roots.target.as_deref(), Some(t.as_path()));
        assert_eq!(eligible(&unit, &tc()), Ok(()));
        let p = prepare(&unit, None, &tc(), &HashCache::new(), None, &[], 1 << 30).unwrap();
        for root in [&spelled, &out_dir, &s(&t)] {
            assert!(p.spec.roots.contains(root), "{root} in {:?}", p.spec.roots);
        }

        let up = format!("{}/../t/debug/deps", s(&w));
        let argv = [
            "--crate-name",
            "x",
            "src/lib.rs",
            "--crate-type",
            "lib",
            "--out-dir",
            &up,
        ];
        let unit = unit_in(&w, &argv, &[]);
        assert!(unit.roots.has_parent_dir());
        // `<w>/..` is the dir `w` is in, here as on the peer (whose scratch dirs are real).
        assert_eq!(eligible(&unit, &tc()), Ok(()));
        let p = prepare(&unit, None, &tc(), &HashCache::new(), None, &[], 1 << 30).unwrap();
        assert!(p.spec.roots.contains(&up), "{:?}", p.spec.roots);

        // Through a symlink, `..` leaves the dir the link is in: the peer would resolve it
        // lexically, elsewhere. Not eligible.
        let root = w.parent().unwrap();
        std::fs::create_dir_all(root.join("deep/w2")).unwrap();
        std::fs::create_dir_all(root.join("deep/t/debug/deps")).unwrap();
        std::fs::write(root.join("deep/t/.rustc_info.json"), "{}").unwrap();
        crate::sys::fs::symlink(root.join("deep/w2"), root.join("sl")).unwrap();
        let redirected = format!("{}/sl/../t/debug/deps", s(root));
        let argv = [
            "--crate-name",
            "x",
            "src/lib.rs",
            "--crate-type",
            "lib",
            "--out-dir",
            &redirected,
        ];
        let unit = unit_in(&w, &argv, &[]);
        assert_eq!(
            eligible(&unit, &tc()),
            Err(NotEligible("a root whose .. a symlink redirects"))
        );
        // Not a root (no target dir there), it is still a path the job names: not shipped.
        std::fs::remove_file(root.join("deep/t/.rustc_info.json")).unwrap();
        let unit = unit_in(&w, &argv, &[]);
        let p = prepare(&unit, None, &tc(), &HashCache::new(), None, &[], 1 << 30);
        assert_eq!(
            eligible(&unit, &tc()).and(p.map(drop)),
            Err(NotEligible("a path whose .. a symlink redirects"))
        );
    }

    /// rustc maps its working dir last, wherever it is: a peer of the same path style writes what
    /// this machine would. On a Windows peer it would undo the files' Unix names.
    #[cfg(unix)]
    #[test]
    fn remap_cwd_prefix_stays_off_the_other_path_style() {
        let (_td, w, t) = layout();
        let out_dir = s(&t.join("debug/deps"));
        let root = s(&w.join("src/lib.rs"));
        let unit = |extra: &[&str]| {
            let mut argv = vec!["--crate-name", "x", &root, "--crate-type", "lib"];
            argv.extend(["--out-dir", &out_dir]);
            argv.extend(extra);
            unit_in(&w, &argv, &[])
        };
        assert_eq!(crosses_path_style(&unit(&[])), Ok(()));
        let remapped = unit(&["-Zremap-cwd-prefix=/x"]);
        assert_eq!(eligible(&remapped, &tc()), Ok(()));
        assert_eq!(
            crosses_path_style(&remapped),
            Err(NotEligible("a -Z remap-cwd-prefix"))
        );
    }

    /// A peer maps scratch paths back only by remapping them, and rustc records a
    /// remapped path unlike one it didn't remap: a compile whose paths the wrapper doesn't remap
    /// locally (absolute root, its package dir as cwd, outside CARGO_HOME) stays local; under
    /// CARGO_HOME (a registry crate) it may go.
    #[test]
    fn sources_outside_checkout_and_target_not_eligible() {
        let (_td, w, t) = layout();
        let reg = w.parent().unwrap().join("registry/src/reg-1.0");
        std::fs::create_dir_all(reg.join("src")).unwrap();
        std::fs::write(reg.join("src/lib.rs"), "pub fn r() {}\n").unwrap();
        let out_dir = s(&t.join("debug/deps"));
        let root = s(&reg.join("src/lib.rs"));
        let run_in = |cwd: &Path| {
            unit_in(
                cwd,
                &[
                    "--crate-name",
                    "reg",
                    &root,
                    "--crate-type",
                    "lib",
                    "--out-dir",
                    &out_dir,
                ],
                &[("CARGO_MANIFEST_DIR", reg.to_str().unwrap())],
            )
        };
        assert_eq!(eligible(&run_in(&w), &tc()), Err(OUTSIDE));
        // As cargo runs it, in the package's dir, the wrapper remaps that.
        assert_eq!(eligible(&run_in(&reg), &tc()), Ok(()));
        // Under the effective CARGO_HOME (a registry crate), the wrapper remaps it.
        let home = w.parent().unwrap().to_str().unwrap();
        let in_home = |vars: &[(&str, &str)]| {
            let mut env = vec![("CARGO_MANIFEST_DIR", reg.to_str().unwrap())];
            env.extend_from_slice(vars);
            let argv = [
                "--crate-name",
                "reg",
                &root,
                "--crate-type",
                "lib",
                "--out-dir",
                &out_dir,
            ];
            eligible(&unit_in(&reg, &argv, &env), &tc())
        };
        assert_eq!(in_home(&[("CARGO_HOME", home)]), Ok(()));
        // An overlay's paths (the effective CARGO_HOME) are remapped to the real one.
        assert_eq!(
            in_home(&[
                ("CARGO_HOME", home),
                (crate::key::REAL_CARGO_HOME_VAR, "/real")
            ]),
            Ok(())
        );

        // A checkout crate whose manifest names a file outside it.
        let unit = unit_in(
            &w,
            &[
                "--crate-name",
                "x",
                "src/lib.rs",
                "--crate-type",
                "lib",
                "--out-dir",
                &out_dir,
            ],
            &[],
        );
        assert_eq!(eligible(&unit, &tc()), Ok(()));
        let manifest = DepInfo {
            files: vec![
                PathBuf::from("@MMRC_SRC@/src/lib.rs"),
                reg.join("src/lib.rs"),
            ],
            env: vec![],
        };
        assert_eq!(
            prepare(
                &unit,
                Some(&manifest),
                &tc(),
                &HashCache::new(),
                None,
                &[],
                1 << 30
            )
            .unwrap_err(),
            OUTSIDE
        );
    }

    /// A registry crate built in a `CARGO_HOME` overlay is eligible, and the files its
    /// manifest names under the real `CARGO_HOME` ship at the overlay's paths, where rustc reads
    /// them (the overlay links each package to the real one).
    #[test]
    fn overlay_manifest_files_ship_at_overlay_paths() {
        let (_td, w, t) = layout();
        let root = w.parent().unwrap();
        let (real, overlay) = (
            root.join("home/.cargo"),
            root.join("state/cargo-home/1-2-0"),
        );
        let rel = "registry/src/idx/reg-1.0";
        std::fs::create_dir_all(real.join(rel).join("src")).unwrap();
        std::fs::write(real.join(rel).join("src/lib.rs"), "mod m;\n").unwrap();
        std::fs::write(real.join(rel).join("src/m.rs"), "\n").unwrap();
        std::fs::create_dir_all(overlay.join("registry/src/idx")).unwrap();
        crate::sys::fs::symlink(real.join(rel), overlay.join(rel)).unwrap();
        let pkg = overlay.join(rel);
        let lib = s(&pkg.join("src/lib.rs"));
        let out_dir = s(&t.join("debug/deps"));
        let argv = [
            "--crate-name",
            "reg",
            &lib,
            "--crate-type",
            "lib",
            "--out-dir",
            &out_dir,
        ];
        let env = [
            ("CARGO_HOME", overlay.to_str().unwrap()),
            (crate::key::REAL_CARGO_HOME_VAR, real.to_str().unwrap()),
            ("CARGO_MANIFEST_DIR", pkg.to_str().unwrap()),
        ];
        let unit = unit_in(&pkg, &argv, &env);
        assert_eq!(eligible(&unit, &tc()), Ok(()));
        let manifest = DepInfo {
            files: vec![
                real.join(rel).join("src/lib.rs"),
                real.join(rel).join("src/m.rs"),
            ],
            env: vec![],
        };
        let p = prepare(
            &unit,
            Some(&manifest),
            &tc(),
            &HashCache::new(),
            None,
            &[],
            1 << 30,
        )
        .unwrap();
        let shipped: Vec<&str> = p.spec.inputs.iter().map(|i| i.path.as_str()).collect();
        assert_eq!(shipped, [lib.clone(), s(&pkg.join("src/m.rs"))]);
    }

    /// With a manifest, the compile's source trees in its package go whole: a module added
    /// since that compile ships (rustc reads its file there), while what lies elsewhere in the
    /// package ships only if the manifest names it.
    #[test]
    fn manifest_ships_its_source_trees_whole() {
        let (_td, w, t) = layout();
        std::fs::create_dir_all(w.join("src/daemon")).unwrap();
        std::fs::create_dir_all(w.join("docs")).unwrap();
        std::fs::write(w.join("Cargo.toml"), "[package]\n").unwrap();
        std::fs::write(w.join("src/daemon/mod.rs"), "mod budget;\n").unwrap();
        std::fs::write(w.join("src/daemon/budget.rs"), "\n").unwrap();
        std::fs::write(w.join("docs/notes.txt"), "x").unwrap();
        let out_dir = t.join("debug/deps");
        let unit = unit_in(
            &w,
            &[
                "--crate-name",
                "x",
                "src/lib.rs",
                "--crate-type",
                "lib",
                "--out-dir",
                out_dir.to_str().unwrap(),
            ],
            &[("CARGO_MANIFEST_DIR", w.to_str().unwrap())],
        );
        let manifest = DepInfo {
            files: vec![w.join("src/lib.rs"), w.join("src/daemon/mod.rs")],
            env: vec![],
        };
        let p = prepare(
            &unit,
            Some(&manifest),
            &tc(),
            &HashCache::new(),
            None,
            &[],
            1 << 30,
        )
        .unwrap();
        let mut shipped: Vec<&Path> = p.spec.inputs.iter().map(|i| Path::new(&i.path)).collect();
        shipped.sort_unstable();
        assert_eq!(
            shipped,
            [
                w.join("src/daemon/budget.rs"),
                w.join("src/daemon/mod.rs"),
                w.join("src/lib.rs"),
                w.join("src/main.rs"),
            ]
        );
    }

    /// A unit that loads a macro ships its whole package with a manifest too: a macro may read a
    /// package file, or list a dir, and tell rustc nothing. One whose dependencies are all known
    /// to load none ships what the manifest names.
    #[test]
    fn a_unit_with_macros_ships_its_whole_package() {
        let (_td, w, t) = layout();
        let deps = t.join("debug/deps");
        std::fs::create_dir_all(w.join("locales")).unwrap();
        std::fs::write(w.join("Cargo.toml"), "[package]\n").unwrap();
        std::fs::write(w.join("locales/en.ftl"), "a = b\n").unwrap();
        for f in ["libmac-1.so", "libfacade-1.rmeta", "libplain-1.rmeta"] {
            std::fs::write(deps.join(f), "x").unwrap();
        }
        let out_dir = s(&deps);
        let unit = |ext: &str| {
            let argv = [
                "--crate-name",
                "x",
                "src/lib.rs",
                "--crate-type",
                "lib",
                "--out-dir",
                &out_dir,
                "--extern",
                ext,
            ];
            unit_in(&w, &argv, &[("CARGO_MANIFEST_DIR", w.to_str().unwrap())])
        };
        let plain = [
            "--crate-name",
            "plain",
            "src/lib.rs",
            "--crate-type",
            "lib",
            "--emit=metadata",
            "--out-dir",
            &out_dir,
            "-C",
            "extra-filename=-1",
        ];
        note_unit(&unit_in(&w, &plain, &[]).args);
        let manifest = DepInfo {
            files: vec![w.join("src/lib.rs")],
            env: vec![],
        };
        let (tc, hc) = (tc(), HashCache::new());
        for (file, whole) in [
            ("libmac-1.so", true),
            // Never seen by this daemon, so it may re-export a macro.
            ("libfacade-1.rmeta", true),
            ("libplain-1.rmeta", false),
        ] {
            let unit = unit(&format!("d={}", s(&deps.join(file))));
            let p = prepare(&unit, Some(&manifest), &tc, &hc, None, &[], 1 << 30).unwrap();
            let ships = |f: &str| p.spec.inputs.iter().any(|i| i.path == s(&w.join(f)));
            assert_eq!(ships("locales/en.ftl"), whole, "{file}");
            assert_eq!(ships("Cargo.toml"), whole, "{file}");
            assert!(ships("src/lib.rs"));
        }
    }

    /// The inputs of a unit of package `pkg` in checkout `w` that depends on `dep`, a file made in
    /// the deps dir of target dir `t`, with `manifest`.
    fn shipped_with(
        (w, t, pkg): (&Path, &Path, &Path),
        dep: &str,
        manifest: Option<&DepInfo>,
    ) -> Vec<String> {
        let deps = t.join("debug/deps");
        std::fs::write(deps.join(dep), "x").unwrap();
        let (out, input) = (s(&deps), s(&pkg.join("src/lib.rs")));
        let input = input.strip_prefix(&s(w)).unwrap()[1..].to_string();
        let ext = format!("d={}", s(&deps.join(dep)));
        let argv = [
            "--crate-name",
            "x",
            &input,
            "--crate-type",
            "lib",
            "--out-dir",
            &out,
            "--extern",
            &ext,
        ];
        let unit = unit_in(w, &argv, &[("CARGO_MANIFEST_DIR", &s(pkg))]);
        let p = prepare(
            &unit,
            manifest,
            &tc(),
            &HashCache::new(),
            None,
            &[],
            1 << 30,
        )
        .unwrap();
        p.spec.inputs.into_iter().map(|i| i.path).collect()
    }

    /// A macro that lists a dir of its package finds there all it finds here: files over
    /// [`MAX_WALKED_FILE`] and what is behind a link to another dir of the checkout. Links that
    /// lead back, out of the checkout or between a package manager's packages are not followed.
    #[cfg(unix)]
    #[test]
    fn a_macro_finds_big_files_and_linked_dirs_there() {
        use std::os::unix::fs::symlink;
        let (td, w, t) = layout();
        let root = td.path().canonicalize().unwrap();
        for d in ["assets", "node_modules", "common/sub"] {
            std::fs::create_dir_all(w.join(d)).unwrap();
        }
        std::fs::create_dir_all(root.join("elsewhere")).unwrap();
        let big = std::fs::File::create(w.join("assets/big.bin")).unwrap();
        big.set_len(MAX_WALKED_FILE + 1).unwrap();
        std::fs::write(w.join("common/sub/logo.svg"), "x").unwrap();
        std::fs::write(root.join("elsewhere/x"), "x").unwrap();
        symlink("../common", w.join("assets/shared")).unwrap();
        symlink("../../assets", w.join("common/sub/back")).unwrap();
        symlink(root.join("elsewhere"), w.join("assets/out")).unwrap();
        symlink("../common", w.join("node_modules/pkg")).unwrap();
        let ships = |dep: &str| {
            let mut v: Vec<String> = shipped_with((&w, &t, &w), dep, None);
            v.retain(|p| p.starts_with(&s(&w)));
            v.iter_mut()
                .for_each(|p| *p = p[s(&w).len() + 1..].to_string());
            v.sort_unstable();
            v
        };
        let all = [
            "assets/big.bin",
            "assets/shared/sub/logo.svg",
            "common/sub/back/big.bin",
            "common/sub/logo.svg",
            "src/lib.rs",
            "src/main.rs",
        ];
        assert_eq!(ships("libmac-2.so"), all);
        // One known to load no macro reads by name, and fails there on what is missing.
        let out = s(&t.join("debug/deps"));
        let argv = [
            "--crate-name",
            "plain",
            "src/lib.rs",
            "--crate-type",
            "lib",
            "--emit=metadata",
            "--out-dir",
            &out,
            "-C",
            "extra-filename=-2",
        ];
        note_unit(&unit_in(&w, &argv, &[]).args);
        assert_eq!(ships("libplain-2.rmeta"), all[3..]);
    }

    /// A dir beside the package that the last compile read files from (a web build a macro
    /// embeds) ships with what was added since, though the files read then are gone. Neither a
    /// dir that holds the package nor version control's goes whole for one file read from it.
    #[test]
    fn a_macro_finds_what_was_added_to_a_dir_beside_the_package() {
        let (_td, w, t) = layout();
        let pkg = w.join("crates/app");
        for d in ["crates/app/src", "web/dist/assets", ".git"] {
            std::fs::create_dir_all(w.join(d)).unwrap();
        }
        for f in [
            "crates/app/src/lib.rs",
            "web/dist/index.html",
            "web/dist/assets/index-new.js",
            "web/package.json",
            "README.md",
            "notes.txt",
            ".git/HEAD",
            ".git/config",
        ] {
            std::fs::write(w.join(f), "x").unwrap();
        }
        let read = [
            "crates/app/src/lib.rs",
            "web/dist/index.html",
            "web/dist/assets/index-old.js",
            "README.md",
            ".git/HEAD",
        ];
        let manifest = DepInfo {
            files: read.iter().map(|f| w.join(f)).collect(),
            env: vec![],
        };
        let got = shipped_with((&w, &t, &pkg), "libmac-3.so", Some(&manifest));
        let ships = |f: &str| got.contains(&s(&w.join(f)));
        assert!(ships("web/dist/assets/index-new.js"), "{got:?}");
        assert!(ships("web/dist/index.html") && ships("README.md") && ships(".git/HEAD"));
        for f in ["web/package.json", "notes.txt", ".git/config"] {
            assert!(!ships(f), "{f}");
        }
    }

    /// A crate keeps its own dir's name on a peer unless a macro it may call reads that variable:
    /// one of its dependencies or of theirs, never one further down, which rustc only loads. A
    /// dependency this daemon never saw may pass on any.
    #[test]
    fn own_dir_kept_unless_a_macro_in_reach_reads_it() {
        let (_td, w, t) = layout();
        let deps = t.join("debug/deps");
        std::fs::write(deps.join("libmac-1.so"), "env CARGO_MANIFEST_DIR").unwrap();
        for f in ["libfacade-1.rmeta", "libuser-1.rmeta", "libnew-1.rmeta"] {
            std::fs::write(deps.join(f), "x").unwrap();
        }
        let out = s(&deps);
        let unit = |name: &str, kind: &str, emit: &str, needs: &str| {
            let ext = format!("d={}", s(&deps.join(needs)));
            let dep = format!("dependency={out}");
            let mut v = vec![
                "--crate-name",
                name,
                "src/lib.rs",
                "--crate-type",
                kind,
                emit,
            ];
            v.extend(["--out-dir", &out, "-C", "extra-filename=-1", "-L", &dep]);
            if !needs.is_empty() {
                v.extend(["--extern", &ext]);
            }
            unit_in(&w, &v, &[("CARGO_MANIFEST_DIR", w.to_str().unwrap())])
        };
        note_unit(&unit("mac", "proc-macro", "--emit=link", "").args);
        note_unit(&unit("facade", "lib", "--emit=metadata", "libmac-1.so").args);
        note_unit(&unit("user", "lib", "--emit=metadata", "libfacade-1.rmeta").args);
        let hc = HashCache::new();
        let kept = |needs: &str| !own_env(&unit("x", "lib", "--emit=link", needs), &hc).is_empty();
        assert!(!kept("libmac-1.so"), "calls it");
        assert!(!kept("libfacade-1.rmeta"), "may call it through that one");
        assert!(kept("libuser-1.rmeta"), "only loads it");
        assert!(!kept("libnew-1.rmeta"), "never seen");
    }

    /// A unit that may call a macro that asks git about the checkout stays here: directly, through
    /// a crate that passes it on, seen before or not. One that only has such a macro in its deps
    /// dir goes.
    #[test]
    fn a_macro_that_asks_git_keeps_its_unit_here() {
        let (_td, w, t) = layout();
        let deps = t.join("debug/deps");
        for (f, text) in [
            ("libgitver_macro-4.so", "git\0rev-parse--git-dir"),
            ("libgitver-4.rmeta", "deps: core gitver_macro"),
            ("libother-4.rmeta", "deps: core"),
        ] {
            std::fs::write(deps.join(f), text).unwrap();
        }
        let out = s(&deps);
        let dep = format!("dependency={out}");
        let unit = |name: &str, needs: &str| {
            let ext = format!("d={}", s(&deps.join(needs)));
            let argv = [
                "--crate-name",
                name,
                "src/lib.rs",
                "--crate-type",
                "lib",
                "--emit=metadata",
                "--out-dir",
                &out,
                "-C",
                "extra-filename=-4",
                "-L",
                &dep,
                "--extern",
                &ext,
            ];
            unit_in(&w, &argv, &[("CARGO_MANIFEST_DIR", w.to_str().unwrap())])
        };
        let (tc, hc) = (tc(), HashCache::new());
        let stays = |needs: &str| {
            let p = prepare(&unit("x", needs), None, &tc, &hc, None, &[], 1 << 30);
            p.err().map(|e| e.0) == Some(ASKS_GIT.0)
        };
        assert!(stays("libgitver_macro-4.so"));
        assert!(stays("libgitver-4.rmeta"), "never seen, names it");
        assert!(!stays("libother-4.rmeta"));
        note_unit(&unit("gitver", "libgitver_macro-4.so").args);
        assert!(stays("libgitver-4.rmeta"), "seen");
    }

    /// A package dir of more files than the walk takes isn't sent before a compile here gave
    /// its manifest; then it goes with what that names.
    #[test]
    fn a_huge_package_is_not_walked_whole() {
        let (_td, w, t) = layout();
        std::fs::create_dir_all(w.join("node_modules")).unwrap();
        for i in 0..12 {
            std::fs::write(w.join(format!("node_modules/{i}.js")), "x").unwrap();
        }
        let mut files = BTreeSet::new();
        assert!(!walk_package(&w, None, None, &mut files, 10, u64::MAX));
        let mut files = BTreeSet::new();
        assert!(!walk_package(&w, None, None, &mut files, 100, 10));
        let mut files = BTreeSet::new();
        assert!(walk_package(&w, Some(&t), None, &mut files, 100, 1 << 20));
        assert_eq!(files.len(), 14);
    }

    /// The source trees are the top dirs below the package holding the crate root or a `.rs`
    /// file it read; the package dir itself and other packages' dirs are not among them.
    #[test]
    fn source_trees_below_the_package() {
        let pkg = Path::new("/w/crates/app");
        let listed = [
            PathBuf::from("/w/crates/app/src/a/mod.rs"),
            PathBuf::from("/w/crates/app/src/a/b.rs"),
            PathBuf::from("/w/crates/app/build.rs"),
            PathBuf::from("/w/crates/app/data/x.json"),
            PathBuf::from("/w/crates/app/tests/../../other/src/lib.rs"),
            PathBuf::from("/w/crates/app/benches/b.rs"),
        ];
        assert_eq!(
            source_trees(&listed, Some(Path::new("/w/crates/app/src/lib.rs")), pkg),
            [
                PathBuf::from("/w/crates/app/benches"),
                PathBuf::from("/w/crates/app/src"),
            ]
        );
        assert!(source_trees(&[], None, pkg).is_empty());
    }

    /// The config's `env_extra` is keyed, so it goes to the peer.
    #[test]
    fn env_allow_ships_env_extra() {
        let cfg = crate::config::Config {
            env_extra: vec!["MY_FLAG".into()],
            remote_env_allow: vec!["DATABASE_URL".into(), "MY_FLAG".into()],
            ..crate::config::Config::default()
        };
        let allow = env_allow(&cfg);
        assert_eq!(allow, ["MY_FLAG", "DATABASE_URL"]);
        let env = vars(&[("MY_FLAG", "1"), ("OTHER", "2")]);
        assert_eq!(
            env_for_peer(&env, &[], &allow, &[]),
            vars(&[("MY_FLAG", "1")])
        );
    }

    fn s(p: &Path) -> String {
        p.to_str().unwrap().to_string()
    }
}
