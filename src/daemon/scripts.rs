//! Build-script runs answered from the store ([`crate::scripts`]): `ScriptLookup` restores a
//! stored run into the script's `OUT_DIR` (from this machine's store, else a peer's), and
//! `ScriptStore` stores a run that exited 0.
//!
//! A run is served only once two runs in different `OUT_DIR`s gave the same result: the first
//! is stored as a candidate, the second, if equal, as trusted. A run that differs from either
//! refuses its key for good, as does one whose output can't be moved to another `OUT_DIR` (a
//! binary naming it) or that names a path outside its package, target dir and `CARGO_HOME`.

use crate::Digest;
use crate::daemon::conn::Conn;
use crate::daemon::state::State;
use crate::daemon::stats::Stats;
use crate::depinfo::DepInfo;
use crate::envutil;
use crate::key::Roots;
use crate::protocol::{ScriptCounts, ScriptRun, ServerMsg};
use crate::scripts::{self, Meta, Place};
use crate::search_dirs::{Kind, Walked};
use crate::store::{Entry, Occurrence, OutputRef, PendingGuard, Store};
use crate::sys::fs::PermissionsExt;
use std::collections::HashMap;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// `status`'s build-script counts.
pub(crate) fn counts(s: &Stats) -> ScriptCounts {
    ScriptCounts {
        hits: s.script_hits.load(Ordering::Relaxed),
        remote_hits: s.script_remote_hits.load(Ordering::Relaxed),
        misses: s.script_misses.load(Ordering::Relaxed),
        verified: s.script_verified.load(Ordering::Relaxed),
    }
}

/// A run as the store sees it.
struct Run<'a> {
    place: Place,
    roots: Roots,
    store: Arc<Store>,
    prekey: Digest,
    env: &'a [(String, String)],
}

/// Whether the run's package is in the config's `local_only`, by its name or its crate's.
fn local_only(local_only: &[String], env: &[(String, String)]) -> bool {
    envutil::lookup(env, "CARGO_PKG_NAME")
        .is_some_and(|p| (local_only.iter()).any(|l| l == p || *l == p.replace('-', "_")))
}

/// The run `r` keyed, if it may be stored: `cache_build_scripts` on, a registry or git
/// package ([`scripts::place`]) not in `local_only`, its store open and its pre-key computed
/// (`ran`: to store it).
fn keyed<'a>(st: &State, r: &'a ScriptRun, ran: bool) -> Option<Run<'a>> {
    let cfg = st.cfg();
    if !cfg.cache_build_scripts()
        || st.stores.storage_missing().is_some()
        || local_only(&cfg.local_only, &r.env)
    {
        return None;
    }
    let place = scripts::place(&r.env)?;
    let roots = scripts::roots(&place, &r.env);
    let store = st.stores.store_for(Some(&place.target)).ok()?;
    let prekey = prekey(st, r, &roots, &cfg.env_extra, ran).ok()?;
    Some(Run {
        place,
        roots,
        store,
        prekey,
        env: &r.env,
    })
}

/// How long what a large search dir holds is remembered for the next lookups, while no dir in it
/// changes: a build starts many scripts at once, and all of a package manager's headers take a
/// while to look at.
const SEARCHED_FOR: Duration = Duration::from_secs(1);

/// The large search dirs looked at lately: what each held, when, and the dirs in it.
type Searched = HashMap<(Kind, PathBuf), (Instant, String, Arc<Walked>)>;

fn searched() -> MutexGuard<'static, Option<Searched>> {
    static SEARCHED: Mutex<Option<Searched>> = Mutex::new(None);
    SEARCHED.lock().unwrap_or_else(|p| p.into_inner())
}

/// (name, identity) of each dir the environment of `r` tells C compilers and linkers to look in
/// ([`crate::search_dirs`]); `ran`: as it is now, not as remembered. An error if one can't be
/// told: the run is not kept.
fn search_dirs(st: &State, r: &ScriptRun, ran: bool) -> io::Result<Vec<(String, String)>> {
    let named = crate::search_dirs::named(&r.env, Path::new(&r.cwd));
    let mut out = Vec::with_capacity(named.len());
    for (i, at) in named.into_iter().enumerate() {
        // The dir's own name is in the variable, which is keyed.
        let name = format!("search dir {i} {:?}", at.0);
        let known = (searched().as_ref())
            .and_then(|m| m.get(&at))
            .filter(|(when, ..)| !ran && when.elapsed() < SEARCHED_FOR)
            .map(|(_, id, walked)| (id.clone(), walked.clone()));
        let id = match known {
            Some((id, walked)) if crate::search_dirs::unchanged(&walked) => id,
            _ => {
                let when = Instant::now();
                let (id, walked) = crate::search_dirs::identity(at.0, &at.1, &st.hc)?;
                let mut g = searched();
                let map = g.get_or_insert_default();
                map.retain(|_, (when, ..)| when.elapsed() < SEARCHED_FOR);
                match walked {
                    Some(w) => map.insert(at, (when, id.clone(), Arc::new(w))),
                    None => map.remove(&at),
                };
                id
            }
        };
        out.push((name, id));
    }
    Ok(out)
}

/// The pre-key of run `r` ([`scripts::prekey`]), with the variables `env_extra` names; `ran`: it
/// is to be stored.
fn prekey(
    st: &State,
    r: &ScriptRun,
    roots: &Roots,
    env_extra: &[String],
    ran: bool,
) -> io::Result<Digest> {
    let script = Path::new(&r.script);
    if !script.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "relative script",
        ));
    }
    let digest = st.hc.hash_file(script)?;
    let (rustc, cpu_features) = match envutil::lookup(&r.env, "RUSTC") {
        Some(p) => {
            let p = crate::toolchain::resolve(Path::new(p), &r.env, Path::new(&r.cwd));
            let id = match crate::toolchain::toolchain_id(&p) {
                Ok(id) => format!("{} {} {}", id.release, id.commit, id.host),
                Err(e) => format!("unknown ({:?})", e.kind()),
            };
            // Not known: the run is not stored, so no machine that lacks one gets it.
            (id, crate::toolchain::host_features(&p, &r.env)?)
        }
        // Never so under cargo.
        None => ("unset".to_string(), Arc::default()),
    };
    let mut tools = tool_ids(&st.link, &r.env, Path::new(&r.cwd));
    tools.extend(msvc_tools(&r.env));
    tools.extend(search_dirs(st, r, ran)?);
    let host = st.link.host_link_info(&r.env);
    Ok(scripts::prekey(&scripts::PrekeyInputs {
        script: digest,
        env: &r.env,
        env_extra,
        roots,
        rustc,
        cpu_features: &cpu_features,
        tools: &tools,
        sdk_version: &host.sdk_version,
        os_build: &host.os_build,
    }))
}

/// (name, identity) of the MSVC tools and Windows SDK a script finds by itself, as they are
/// normally not on `PATH`: their versions, for the run's target and host.
#[cfg(windows)]
fn msvc_tools(env: &[(String, String)]) -> Vec<(String, String)> {
    ["TARGET", "HOST"]
        .iter()
        .filter_map(|k| envutil::lookup(env, k))
        .filter(|t| t.ends_with("-windows-msvc"))
        .map(|t| {
            let id = crate::sys::msvc_link(t).map_or_else(
                || "absent".to_string(),
                |m| format!("{} {}", m.tools_version, m.sdk_version),
            );
            (format!("msvc {t}"), id)
        })
        .collect()
}

#[cfg(not(windows))]
fn msvc_tools(_env: &[(String, String)]) -> Vec<(String, String)> {
    Vec::new()
}

/// Variables that name a program scripts run, besides the C toolchain's.
const PROGRAM_VARS: [&str; 6] = [
    "CLANG_PATH",
    "CMAKE",
    "LLVM_CONFIG_PATH",
    "NVCC",
    "PKG_CONFIG",
    "PROTOC",
];

/// The programs the value `v` of a tool variable names, for a script run in `cwd`: all of it if
/// that is a file (a path with spaces), as the `cc` crate reads it, else its first word and each
/// later one that is no option (`ccache clang`: the first runs the second).
fn programs(v: &str, cwd: &Path) -> Vec<String> {
    let v = v.trim();
    if crate::sys::fs::exe_path(&cwd.join(v)).is_file() {
        return vec![v.to_string()];
    }
    (v.split_whitespace().enumerate())
        .filter(|(i, w)| *i == 0 || !w.starts_with('-'))
        .map(|(_, w)| w.to_string())
        .collect()
}

/// The names in dir `dir` that end as a C tool for another platform does, remembered while the
/// dir stays as it was.
fn dashed_names(dir: &Path) -> Arc<Vec<String>> {
    type Known = HashMap<PathBuf, (std::time::SystemTime, Arc<Vec<String>>)>;
    static KNOWN: Mutex<Option<Known>> = Mutex::new(None);
    let known = || KNOWN.lock().unwrap_or_else(|p| p.into_inner());
    let changed = std::fs::metadata(dir).and_then(|m| m.modified()).ok();
    let same = |(at, names): &(std::time::SystemTime, Arc<Vec<String>>)| {
        (Some(*at) == changed).then(|| names.clone())
    };
    if let Some(names) = (known().as_ref()).and_then(|m| m.get(dir).and_then(same)) {
        return names;
    }
    let mut names: Vec<String> = (std::fs::read_dir(dir).into_iter().flatten())
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| scripts::may_be_cross_tool(crate::sys::fs::tool_name(n)))
        .collect();
    names.sort();
    let names = Arc::new(names);
    // One changed just now may change again within the same tick of its clock.
    let settled =
        |at: &std::time::SystemTime| at.elapsed().is_ok_and(|e| e > Duration::from_secs(3));
    if let Some(at) = changed.filter(settled) {
        let mut g = known();
        let map = g.get_or_insert_default();
        if map.len() >= 512 {
            map.clear();
        }
        map.insert(dir.to_path_buf(), (at, names.clone()));
    }
    names
}

/// The C tools that may build for the target of a script run with `env`, where that is another
/// platform's: those in `dirs` by their names ([`scripts::cross_tool`]), all of them, as one may
/// only start the next (ccache's links); those a prefix names; and what tells the version of an
/// SDK.
fn cross_tools(env: &[(String, String)], dirs: &[PathBuf]) -> Vec<String> {
    let Some(target) = scripts::cross_target(env) else {
        return Vec::new();
    };
    let mut out = scripts::prefixed_tools(env);
    let marks = scripts::sdk_marks(env).into_iter();
    out.extend(marks.filter_map(|p| p.into_os_string().into_string().ok()));
    for d in dirs {
        for n in dashed_names(d).iter() {
            if scripts::cross_tool(crate::sys::fs::tool_name(n), target)
                && let Ok(p) = d.join(n).into_os_string().into_string()
            {
                out.push(p);
            }
        }
    }
    out
}

/// (name, identity) of each of [`scripts::HOST_TOOLS`], of each program the C toolchain
/// variables and [`PROGRAM_VARS`] name, and of the [`cross_tools`], as a script run in `cwd` with
/// `env` finds it: its path, size and mtime, and for a compiler its `--version` (memoized,
/// [`crate::key::LinkMemo::linker_version`]).
fn tool_ids(
    link: &crate::key::LinkMemo,
    env: &[(String, String)],
    cwd: &Path,
) -> Vec<(String, String)> {
    let mut named: Vec<(String, bool)> = scripts::HOST_TOOLS
        .iter()
        .map(|t| (t.to_string(), scripts::COMPILERS.contains(t)))
        .collect();
    let mut vars: Vec<&(String, String)> = env
        .iter()
        .filter(|(k, _)| {
            scripts::tool_var(k) && !k.contains("FLAGS") && !k.contains("STDLIB")
                || PROGRAM_VARS.contains(&k.as_str())
        })
        .collect();
    vars.sort();
    for (k, v) in vars {
        let base = k
            .strip_prefix("HOST_")
            .or_else(|| k.strip_prefix("TARGET_"))
            .unwrap_or(k);
        let compiler = base.starts_with("CC") || base.starts_with("CXX");
        // Only the first is asked its version: a later word may be anything.
        let words = programs(v, cwd).into_iter().enumerate();
        named.extend(words.map(|(i, prog)| (prog, compiler && i == 0)));
    }
    let developer = crate::key::developer_stamp(env);
    let dirs = crate::toolchain::path_dirs(env, cwd);
    named.extend(cross_tools(env, &dirs).into_iter().map(|t| (t, false)));
    named
        .into_iter()
        .map(|(name, compiler)| {
            let tool = Path::new(&name);
            let path = match tool.components().count() {
                1 => crate::toolchain::resolve_in(tool, dirs.iter().cloned()),
                _ => crate::sys::fs::exe_path(&cwd.join(tool)),
            };
            let id = match std::fs::metadata(&path) {
                Ok(m) if m.is_file() => {
                    let canon = path.canonicalize().unwrap_or_else(|_| path.clone());
                    let mtime = m
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or(0, |d| d.as_nanos());
                    let version = if compiler {
                        link.linker_version_at(&path, env, &developer)
                            .unwrap_or_default()
                    } else {
                        String::new()
                    };
                    format!("{} {} {mtime}\n{version}", canon.display(), m.len())
                }
                _ => "absent".to_string(),
            };
            (name, id)
        })
        .collect()
}

/// What a lookup found.
enum Found {
    /// A trusted run; from a peer's store.
    Entry(Box<Entry>, bool),
    /// The key is refused: run, and store nothing.
    Refused,
    None,
}

/// What [`lookup`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Looked {
    /// The run is restored: what it printed; restored from a peer's store.
    Hit { stdout: Vec<u8>, remote: bool },
    /// Nothing restored. `store`: the run may be stored ([`store`]).
    Miss { store: bool },
}

/// How many runs of a script at once are enough: a run is served once two agree ([`ingest`]).
const ENOUGH: usize = 2;

/// Once this many runs of a script ended and none can be served, more don't help: every
/// other one runs.
const NO_HELP: usize = 4;

/// How long what is known of a script's runs is kept after it was last asked for.
const TURNS_KEPT: Duration = Duration::from_secs(600);

/// A process: its pid and when it started.
type Who = (crate::sys::Pid, Option<u64>);

/// Who runs the scripts that have no stored run yet: of many builds that start the same script
/// at once (after its result was dropped, or in a row of new checkouts) [`ENOUGH`] run it, and
/// the others are served what those give.
#[derive(Debug, Default)]
pub struct Turns(Mutex<HashMap<Digest, Turn>>);

#[derive(Debug)]
struct Turn {
    /// The processes that run it, or wait for a slot to.
    runs: Vec<Who>,
    /// How many of them ended so far.
    ended: usize,
    asked: Instant,
}

impl Turns {
    /// Whether `who` is to run the script keyed `key`: else enough others do now. `alive`
    /// tells whether a process still runs.
    fn take(&self, key: &Digest, who: Who, alive: &dyn Fn(Who) -> bool) -> bool {
        let now = Instant::now();
        let mut g = self.0.lock().unwrap_or_else(|p| p.into_inner());
        g.retain(|k, t| k == key || now.saturating_duration_since(t.asked) < TURNS_KEPT);
        let t = g.entry(*key).or_insert_with(|| Turn {
            runs: Vec::new(),
            ended: 0,
            asked: now,
        });
        t.asked = now;
        let before = t.runs.len();
        t.runs.retain(|&w| w == who || alive(w));
        t.ended += before - t.runs.len();
        if t.runs.contains(&who) {
            return true;
        }
        let run = t.runs.len() < ENOUGH || t.ended >= NO_HELP;
        if run {
            t.runs.push(who);
        }
        run
    }
}

/// `ScriptLookup` from `peer`: [`lookup`], answered `ScriptHit` or `ScriptMiss`.
pub(crate) fn lookup_run(
    st: &State,
    conn: Conn,
    peer: Option<crate::daemon::procwatch::Peer>,
    r: ScriptRun,
    again: bool,
) -> anyhow::Result<()> {
    let progress = || conn.progress();
    let (looked, key) = look(st, &r, again, &progress);
    let reply = match looked {
        Looked::Hit { stdout, .. } => ServerMsg::ScriptHit { stdout },
        Looked::Miss { store } => {
            let who = peer
                .filter(|p| store && p.pid > 1)
                .map(|p| (p.pid, p.start));
            let runs = |(pid, start)| {
                let now = crate::daemon::procwatch::start_time(pid);
                now.is_some() && now == start
            };
            let wait = (who.zip(key)).is_some_and(|(w, k)| !st.script_turns.take(&k, w, &runs));
            ServerMsg::ScriptMiss { store, wait }
        }
    };
    conn.send_final(&reply)?;
    Ok(())
}

/// Restore a stored run of `r` into its `OUT_DIR` (from this machine's store, else a peer's),
/// calling `progress` as it goes.
pub fn lookup(st: &State, r: &ScriptRun, progress: &dyn Fn()) -> Looked {
    look(st, r, false, progress).0
}

/// [`lookup`]; `again`: a run asked for before, which another's result may answer by now, as
/// [`ClientMsg::ScriptLookup`](crate::protocol::ClientMsg::ScriptLookup) says. With the run's
/// pre-key, if it has one.
fn look(st: &State, r: &ScriptRun, again: bool, progress: &dyn Fn()) -> (Looked, Option<Digest>) {
    let since = Instant::now();
    let Some(run) = keyed(st, r, false) else {
        return (Looked::Miss { store: false }, None);
    };
    let looked = look_for(st, &run, since, again, progress);
    (looked, Some(run.prekey))
}

/// [`look`] for the keyed `run`, asked for at `since`.
fn look_for(st: &State, run: &Run<'_>, since: Instant, again: bool, progress: &dyn Fn()) -> Looked {
    progress();
    let miss = |store: bool| {
        if !again {
            st.stats.script_misses.fetch_add(1, Ordering::Relaxed);
        }
        Looked::Miss { store }
    };
    let (entry, remote) = match find(st, run, !again) {
        Found::Entry(e, remote) => (*e, remote),
        Found::Refused => return miss(false),
        Found::None => return miss(true),
    };
    progress();
    let Some(meta) = scripts::decode_meta(&entry.stderr) else {
        return miss(true);
    };
    if let Err(e) = restore(st, run, &entry, &meta, progress) {
        crate::log::limited("script_restore", |n| {
            tracing::warn!(
                "restoring the build script run of {}: {e}{}",
                meta.package,
                crate::log::more(n)
            )
        });
        return miss(true);
    }
    let counter = if remote {
        &st.stats.script_remote_hits
    } else {
        &st.stats.script_hits
    };
    counter.fetch_add(1, Ordering::Relaxed);
    let saved = crate::daemon::saved::hit(entry.compile_ms, since.elapsed());
    st.stats.script_ms_saved.fetch_add(saved, Ordering::Relaxed);
    st.saved.add(saved);
    Looked::Hit {
        stdout: run.roots.denormalize_bytes(&entry.stdout),
        remote,
    }
}

/// The trusted run for `run`'s key in its store, else (`peers`) on a connected peer.
fn find(st: &State, run: &Run<'_>, peers: bool) -> Found {
    for m in run.store.manifests(&run.prekey) {
        let Ok(fk) = full_key(st, run, &m) else {
            continue;
        };
        if run.store.get(&scripts::refused_key(&fk)).is_some() {
            return Found::Refused;
        }
        if let Some(e) = run.store.get(&scripts::trusted_key(&fk)) {
            if marks_refused(&e) {
                return Found::Refused;
            }
            return Found::Entry(Box::new(e), false);
        }
    }
    if peers {
        from_peers(st, run)
    } else {
        Found::None
    }
}

/// Whether `e` marks a refused key ([`mark_refused`]) and is no run.
fn marks_refused(e: &Entry) -> bool {
    scripts::decode_meta(&e.stderr).is_some_and(|m| m.why.is_some())
}

fn full_key(st: &State, run: &Run<'_>, m: &DepInfo) -> io::Result<Digest> {
    scripts::full_key(&run.prekey, m, run.env, &st.hc, &run.roots)
}

/// A trusted run for `run`'s key on a connected peer: its blobs pulled into the store and the
/// entry stored here as trusted ([`accept`]).
fn from_peers(st: &State, run: &Run<'_>) -> Found {
    let peers = st.peers.connected();
    if peers.is_empty() || !st.stores.store_has_room(&run.store) {
        return Found::None;
    }
    let store = &run.store;
    for h in &peers {
        let Ok(list) = h.lookup(&run.prekey) else {
            continue;
        };
        for m in list {
            let Ok(fk) = full_key(st, run, &m) else {
                continue;
            };
            let Ok(Some(mut e)) = h.get(&scripts::trusted_key(&fk)) else {
                continue;
            };
            if scripts::decode_meta(&e.stderr).is_none() || marks_refused(&e) {
                continue;
            }
            let blobs: Vec<Digest> = e.outputs.iter().map(|o| o.digest).collect();
            let _held = store.pending(&blobs);
            let mut missing: Vec<(Digest, u64)> = (e.outputs.iter())
                .filter(|o| !store.has_blob_sized(&o.digest, o.size))
                .map(|o| (o.digest, o.size))
                .collect();
            missing.sort_unstable();
            missing.dedup_by_key(|(d, _)| *d);
            if !missing.is_empty() && h.pull(&missing, store).is_err() {
                continue;
            }
            e.remote = true;
            e.prekey = Some(run.prekey);
            return accept(st, run, &fk, &m, e);
        }
    }
    Found::None
}

/// Store run `e` of a peer, whose blobs are here, as the trusted one of full key `fk` (manifest
/// `m`), unless this machine refused the key, or its own candidate differs: what made the runs
/// differ is not in the key, so it is refused here.
fn accept(st: &State, run: &Run<'_>, fk: &Digest, m: &DepInfo, e: Entry) -> Found {
    let store = &run.store;
    let _deciding = DECIDING.lock().unwrap_or_else(|p| p.into_inner());
    if store.get(&scripts::refused_key(fk)).is_some() {
        return Found::Refused;
    }
    let result =
        |e: &Entry| scripts::decode_meta(&e.stderr).map(|meta| scripts::fingerprint(e, &meta));
    if let Some(own) = store.get(&scripts::candidate_key(fk))
        && result(&own) != result(&e)
    {
        st.stats
            .script_nondeterministic
            .fetch_add(1, Ordering::Relaxed);
        let meta = scripts::decode_meta(&own.stderr).unwrap_or_default();
        tracing::info!(
            "build script of {}: a peer's run differs: not taken",
            meta.package
        );
        if let Err(e) = mark_refused(store, run, fk, m, &meta, "a peer's run differs".into()) {
            tracing::debug!("refusing a build script run: {e}");
        }
        return Found::Refused;
    }
    let put = store
        .put(&scripts::trusted_key(fk), &e)
        .and_then(|()| store.add_manifest(&run.prekey, m));
    if put.is_err() {
        return Found::None;
    }
    st.stores.after_store_write(store);
    Found::Entry(Box::new(e), true)
}

/// Stored path `s` resolved under `run`'s `OUT_DIR`: `None` for one outside it.
fn out_path(run: &Run<'_>, s: &str) -> Option<PathBuf> {
    let p = run.roots.resolve(s)?;
    let inside = p.starts_with(&run.place.out_dir)
        && p.components().all(|c| c != Component::ParentDir)
        && s.starts_with(crate::key::TARGET_PLACEHOLDER);
    inside.then_some(p)
}

/// Put `entry`'s files into `run`'s `OUT_DIR`: its directories, its outputs (cloned; text
/// stored normalized is written with this `OUT_DIR` and target dir put back), each with the
/// time now. What each holds is remembered: the crates that link them hash them next.
fn restore(
    st: &State,
    run: &Run<'_>,
    entry: &Entry,
    meta: &Meta,
    progress: &dyn Fn(),
) -> io::Result<()> {
    let bad = |s: &str| io::Error::new(io::ErrorKind::InvalidData, format!("stored path {s}"));
    for d in &meta.dirs {
        let p = out_path(run, d).ok_or_else(|| bad(d))?;
        std::fs::create_dir_all(p)?;
    }
    let text: std::collections::HashSet<&str> = meta.text.iter().map(String::as_str).collect();
    // The dir made last.
    let mut made: Option<PathBuf> = None;
    for o in &entry.outputs {
        let dst = out_path(run, &o.path).ok_or_else(|| bad(&o.path))?;
        if let Some(parent) = dst.parent().filter(|p| made.as_deref() != Some(*p)) {
            std::fs::create_dir_all(parent)?;
            made = Some(parent.to_path_buf());
        }
        let digest = if text.contains(o.path.as_str()) {
            let b = crate::daemon::ingest::read_normalized(&run.store, &o.digest, &dst, progress)?;
            let mode = if o.exec { 0o755 } else { 0o644 };
            let b = run.roots.denormalize_bytes(&b);
            crate::daemon::ingest::write_atomic(&dst, &b, mode)?;
            crate::hashcache::hash_bytes(&b)
        } else {
            run.store
                .restore_blob_with_progress(&o.digest, &dst, o.exec, progress)?;
            o.digest
        };
        // Only this run's cargo uses its `OUT_DIR`, and it waits for the answer.
        let _ = st.hc.record(&dst, digest);
        progress();
    }
    Ok(())
}

/// `ScriptStore`: [`store`], then `IngestAck`.
pub(crate) fn store_run(
    st: &State,
    conn: Conn,
    r: ScriptRun,
    stdout: Vec<u8>,
    ms: u64,
    fresh: bool,
) -> anyhow::Result<()> {
    let progress = || conn.progress();
    store(st, &r, &stdout, ms, fresh, &progress);
    conn.send_final(&ServerMsg::IngestAck)?;
    Ok(())
}

/// Store the run `r`, which exited 0 after `ms` printing `stdout`, if its `OUT_DIR` was empty
/// when it started (`fresh`) and it may be stored ([`ingest`]).
pub fn store(st: &State, r: &ScriptRun, stdout: &[u8], ms: u64, fresh: bool, progress: &dyn Fn()) {
    let Some(run) = keyed(st, r, true).filter(|_| fresh) else {
        return;
    };
    if let Err(e) = ingest(st, &run, stdout, ms, progress) {
        crate::log::limited("script_store", |n| {
            tracing::warn!("storing a build script run: {e}{}", crate::log::more(n))
        });
    }
}

/// One decision about stored runs at a time.
static DECIDING: Mutex<()> = Mutex::new(());

/// The package of a run, as `<name> <version>`.
fn package(env: &[(String, String)]) -> String {
    format!(
        "{} {}",
        envutil::lookup(env, "CARGO_PKG_NAME").unwrap_or("?"),
        envutil::lookup(env, "CARGO_PKG_VERSION").unwrap_or("?")
    )
}

/// Store a run of `run` that printed `stdout` in `ms`: refused if its output can't be stored
/// or differs from a stored run of its key, else a candidate, or trusted when it equals a
/// candidate made in another `OUT_DIR`.
fn ingest(
    st: &State,
    run: &Run<'_>,
    stdout: &[u8],
    ms: u64,
    progress: &dyn Fn(),
) -> io::Result<()> {
    let store = &run.store;
    if !st.stores.store_has_room(store) {
        return Ok(());
    }
    let d = scripts::directives(stdout, &scripts::allowed(&run.place));
    let manifest = scripts::manifest(&d, &run.place, &run.roots);
    let fk = full_key(st, run, &manifest)?;
    if store.get(&scripts::refused_key(&fk)).is_some() {
        return Ok(());
    }
    let mut meta = Meta {
        made_in: scripts::made_in(&run.place.out_dir),
        package: package(run.env),
        ..Meta::default()
    };
    let refuse = |why: String, meta: &Meta| -> io::Result<()> {
        st.stats.script_unstorable.fetch_add(1, Ordering::Relaxed);
        tracing::info!("build script of {}: not stored: {why}", meta.package);
        mark_refused(store, run, &fk, &manifest, meta, why)
    };
    if let Some(p) = &d.outside {
        return refuse(format!("it names {p}"), &meta);
    }
    let needles = run.roots.needles();
    if scripts::names_root(stdout, &run.roots, &needles) {
        return refuse("its stdout names its OUT_DIR".into(), &meta);
    }
    let mut held = store.pending(&[]);
    let outputs = match collect(store, &mut held, run, &needles, &mut meta, progress)? {
        Ok(o) => o,
        Err(why) => return refuse(why, &meta),
    };
    let entry = Entry {
        outputs,
        stdout: run.roots.normalize_text_bytes(stdout),
        stderr: scripts::encode_meta(&meta),
        manifest: manifest.clone(),
        dir_bound: false,
        compile_ms: ms,
        prekey: Some(run.prekey),
        unit: None,
        remote: false,
    };
    let ours = scripts::fingerprint(&entry, &meta);
    let differs = |e: &Entry| {
        scripts::decode_meta(&e.stderr).is_none_or(|m| scripts::fingerprint(e, &m) != ours)
    };
    let _deciding = DECIDING.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(t) = store.get(&scripts::trusted_key(&fk)) {
        if differs(&t) {
            st.stats
                .script_nondeterministic
                .fetch_add(1, Ordering::Relaxed);
            return mark_refused(store, run, &fk, &manifest, &meta, "runs differ".into());
        }
        return Ok(());
    }
    match store.get(&scripts::candidate_key(&fk)) {
        Some(c) if differs(&c) => {
            st.stats
                .script_nondeterministic
                .fetch_add(1, Ordering::Relaxed);
            tracing::info!("build script of {}: runs differ: not stored", meta.package);
            mark_refused(store, run, &fk, &manifest, &meta, "runs differ".into())
        }
        Some(c) if scripts::decode_meta(&c.stderr).is_some_and(|m| m.made_in != meta.made_in) => {
            store.put(&scripts::trusted_key(&fk), &entry)?;
            store.add_manifest(&run.prekey, &manifest)?;
            st.stats.script_verified.fetch_add(1, Ordering::Relaxed);
            tracing::info!("build script of {}: verified, stored", meta.package);
            st.stores.after_store_write(store);
            Ok(())
        }
        Some(_) => Ok(()),
        None => {
            store.put(&scripts::candidate_key(&fk), &entry)?;
            store.add_manifest(&run.prekey, &manifest)?;
            st.stats.script_candidates.fetch_add(1, Ordering::Relaxed);
            st.stores.after_store_write(store);
            Ok(())
        }
    }
}

/// Mark full key `fk` refused (an entry without outputs saying `why`): its runs run. The mark
/// replaces a trusted run too, which peers ask for by its own key.
fn mark_refused(
    store: &Store,
    run: &Run<'_>,
    fk: &Digest,
    manifest: &DepInfo,
    meta: &Meta,
    why: String,
) -> io::Result<()> {
    let m = Meta {
        why: Some(why),
        text: Vec::new(),
        dirs: Vec::new(),
        ..meta.clone()
    };
    let e = Entry {
        outputs: Vec::new(),
        stdout: Vec::new(),
        stderr: scripts::encode_meta(&m),
        manifest: manifest.clone(),
        dir_bound: false,
        compile_ms: 0,
        prekey: Some(run.prekey),
        unit: None,
        remote: false,
    };
    store.put(&scripts::refused_key(fk), &e)?;
    if store.get(&scripts::trusted_key(fk)).is_some() {
        store.put(&scripts::trusted_key(fk), &e)?;
    }
    store.add_manifest(&run.prekey, manifest)
}

/// Most files an `OUT_DIR` may hold to be stored.
const MAX_FILES: usize = 50_000;

/// Largest text file normalized.
const MAX_TEXT: u64 = 64 << 20;

/// Put the files of `run`'s `OUT_DIR` in `store` (held by `held`) and list its directories and
/// normalized files in `meta`. A file naming the `OUT_DIR` or target dir is stored normalized
/// if it is text ([`scripts::is_text`]) whose every mention [`Roots::tokens`] takes out; `Err`
/// says why the run can't be stored (such a binary, a symlink, too many files).
fn collect(
    store: &Store,
    held: &mut PendingGuard<'_>,
    run: &Run<'_>,
    needles: &[Vec<u8>],
    meta: &mut Meta,
    progress: &dyn Fn(),
) -> io::Result<Result<Vec<OutputRef>, String>> {
    let out_dir = &run.place.out_dir;
    let mut outputs = Vec::new();
    let mut stack = vec![out_dir.clone()];
    while let Some(dir) = stack.pop() {
        let mut names: Vec<_> = std::fs::read_dir(&dir)?
            .map(|e| e.map(|e| e.path()))
            .collect::<io::Result<_>>()?;
        names.sort();
        for p in names {
            // Two such names could be stored as one.
            let Some(name) = p.to_str() else {
                return Ok(Err("a file name that is not UTF-8".into()));
            };
            let enc = run.roots.normalize_path(name);
            let m = std::fs::symlink_metadata(&p)?;
            if m.is_dir() {
                meta.dirs.push(enc);
                stack.push(p);
                continue;
            }
            if !m.is_file() {
                return Ok(Err(format!("{} is not a file", rel(&p, out_dir))));
            }
            if outputs.len() >= MAX_FILES {
                return Ok(Err("too many files".into()));
            }
            let exec = m.permissions().mode() & 0o111 != 0;
            let occurs = crate::daemon::ingest::scan_with_progress(&p, needles, progress);
            let (digest, size) = if occurs == Occurrence::None {
                (held.put_blob(&p)?, m.len())
            } else {
                let b = (m.len() <= MAX_TEXT)
                    .then(|| std::fs::read(&p))
                    .transpose()?
                    .filter(|b| {
                        scripts::is_text(b) && !scripts::names_root(b, &run.roots, needles)
                    });
                let Some(b) = b else {
                    return Ok(Err(format!("{} names its OUT_DIR", rel(&p, out_dir))));
                };
                meta.text.push(enc.clone());
                let tmp = store.root().join("tmp").join(format!(
                    "script-{}-{}",
                    std::process::id(),
                    TMP.fetch_add(1, Ordering::Relaxed)
                ));
                let norm = run.roots.normalize_text_bytes(&b);
                std::fs::write(&tmp, &norm)?;
                let d = held.put_blob(&tmp);
                let _ = std::fs::remove_file(&tmp);
                (d?, norm.len() as u64)
            };
            outputs.push(OutputRef {
                path: enc,
                digest,
                exec,
                size,
            });
            progress();
        }
    }
    meta.dirs.sort();
    Ok(Ok(outputs))
}

static TMP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `p` relative to `base`, for messages.
fn rel(p: &Path, base: &Path) -> String {
    p.strip_prefix(base).unwrap_or(p).display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tool that a relative `PATH` entry or a C toolchain variable names is the one in the
    /// dir the script runs in, not in the daemon's.
    #[test]
    fn tools_are_looked_for_where_the_script_runs() {
        let td = tempfile::tempdir().unwrap();
        let tool = |n: &str| crate::sys::fs::exe_path(&td.path().join("tools").join(n));
        std::fs::create_dir(td.path().join("tools")).unwrap();
        let put = |text: &str| {
            for n in ["nasm", "own-ar"] {
                std::fs::write(tool(n), text).unwrap();
            }
        };
        let ar = Path::new("tools").join(tool("own-ar").file_name().unwrap());
        let env = [("PATH", "tools"), ("AR", ar.to_str().unwrap())]
            .map(|(k, v)| (k.to_string(), v.to_string()));
        let ids = || tool_ids(&crate::key::LinkMemo::new(), &env, td.path());
        let of = |ids: &[(String, String)], n: &str| {
            ids.iter().find(|(name, _)| name == n).unwrap().1.clone()
        };
        put("v1");
        let before = ids();
        put("v2, longer");
        let after = ids();
        for n in ["nasm", ar.to_str().unwrap()] {
            assert_ne!(of(&before, n), "absent", "{n}");
            assert_ne!(of(&before, n), of(&after, n), "{n}");
        }
        assert_eq!(of(&before, "yasm"), "absent");
    }

    /// The compiler a launcher starts, a program at a path with spaces, and one named by a
    /// variable outside the C toolchain's are each identified.
    /// The `cc` crate picks a compiler for another platform by itself: the run is another one
    /// when that compiler is.
    #[test]
    fn a_compiler_for_another_platform_is_identified() {
        let td = tempfile::tempdir().unwrap();
        let bin = td.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let tool = |n: &str, text: &str| {
            std::fs::write(crate::sys::fs::exe_path(&bin.join(n)), text).unwrap();
        };
        let ids = |target: &str| {
            let env = [
                ("PATH", bin.to_str().unwrap()),
                ("HOST", "x86_64-unknown-linux-gnu"),
                ("TARGET", target),
            ];
            let env = env.map(|(k, v)| (k.to_string(), v.to_string()));
            tool_ids(&Default::default(), &env, td.path())
        };
        let (arm, x86) = ("aarch64-unknown-linux-gnu", "x86_64-unknown-linux-gnu");
        let (none, own) = (ids(arm), ids(x86));
        tool("aarch64-linux-gnu-gcc", "1");
        let first = ids(arm);
        assert_ne!(first, none, "installed");
        tool("aarch64-linux-gnu-gcc", "another");
        assert_ne!(ids(arm), first, "upgraded");
        let first = ids(arm);
        tool("arm-none-eabi-gcc", "1");
        assert_eq!(ids(arm), first, "for another CPU");
        assert_eq!(ids(x86), own, "nothing for this platform itself");
    }

    #[test]
    fn every_program_a_variable_names_is_identified() {
        let td = tempfile::tempdir().unwrap();
        let write = |n: &str, text: &str| {
            std::fs::write(crate::sys::fs::exe_path(&td.path().join(n)), text).unwrap();
        };
        for d in ["t", "my tools"] {
            std::fs::create_dir(td.path().join(d)).unwrap();
        }
        let env = [
            ("AR", "t/launch t/real-ar -t/no"),
            ("RANLIB", "my tools/ranlib"),
            ("PROTOC", "t/protoc"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()));
        let of = |n: &str| {
            let ids = tool_ids(&crate::key::LinkMemo::new(), &env, td.path());
            ids.into_iter()
                .find(|(name, _)| name == n)
                .map_or_else(|| "not looked at".to_string(), |(_, id)| id)
        };
        for n in ["t/launch", "t/real-ar", "my tools/ranlib", "t/protoc"] {
            write(n, "v1");
            let v1 = of(n);
            assert_ne!(v1, "absent", "{n}");
            write(n, "v2, longer");
            assert_ne!(v1, of(n), "{n}");
        }
        assert_eq!(of("-t/no"), "not looked at");
    }

    fn state(dir: &Path) -> State {
        let paths = crate::test_util::state_paths(dir);
        let opts = crate::daemon::server::Options::for_paths(&paths);
        State::new(&paths, crate::config::Config::default(), opts)
    }

    /// A lookup right after another sees a header that changed in between, in a small dir
    /// (written in place, too) and in a large one.
    #[test]
    fn a_header_changed_since_the_last_lookup_counts() {
        let td = tempfile::tempdir().unwrap();
        let st = state(td.path());
        let inc = td.path().join("inc");
        std::fs::create_dir_all(inc.join("sub")).unwrap();
        let r = ScriptRun {
            script: String::new(),
            cwd: td.path().to_str().unwrap().into(),
            env: vec![("CPATH".into(), inc.to_str().unwrap().into())],
        };
        let look = || search_dirs(&st, &r, false).unwrap();
        let header = inc.join("sub/z.h");
        std::fs::write(&header, "1").unwrap();
        let one = look();
        std::fs::write(&header, "22").unwrap();
        assert_ne!(look(), one, "small");
        for i in 0..600 {
            std::fs::write(inc.join(format!("{i}.h")), "x").unwrap();
        }
        let many = look();
        assert_eq!(look(), many);
        std::fs::write(inc.join("new"), "333").unwrap();
        std::fs::rename(inc.join("new"), &header).unwrap();
        assert_ne!(look(), many, "large");
    }

    /// A run in an `OUT_DIR` below `dir`, with a store there.
    fn run_in(dir: &Path) -> Run<'static> {
        let target = dir.join("t");
        let place = Place {
            manifest_dir: dir.join("p"),
            out_dir: target.join("debug/build/p-1/out"),
            target,
            sources: Vec::new(),
        };
        Run {
            roots: scripts::roots(&place, &[]),
            place,
            store: Arc::new(Store::open(&dir.join("store"), u64::MAX).unwrap()),
            prekey: [7; 32],
            env: &[],
        }
    }

    /// A stored run that wrote `outputs` and printed `stdout`.
    fn entry(meta: &Meta, outputs: Vec<OutputRef>, stdout: &[u8]) -> Entry {
        Entry {
            outputs,
            stdout: stdout.to_vec(),
            stderr: scripts::encode_meta(meta),
            manifest: DepInfo::default(),
            dir_bound: false,
            compile_ms: 1,
            prekey: Some([7; 32]),
            unit: None,
            remote: false,
        }
    }

    /// A stored text whose bytes are not what they were (a power cut leaves the size alone) is
    /// not restored.
    /// Of many that start one script at once two run it; once one of them ends unserved another
    /// goes, and after a few that gave nothing to serve nobody waits.
    #[test]
    fn two_runs_of_a_script_are_enough() {
        let turns = Turns::default();
        let (a, b) = ([1; 32], [2; 32]);
        let who = |n: i32| (n as crate::sys::Pid, Some(7));
        let gone = std::cell::RefCell::new(Vec::new());
        let alive = |w: Who| !gone.borrow().contains(&w);
        let take = |k: &Digest, n: i32| turns.take(k, who(n), &alive);
        assert!(take(&a, 10) && take(&a, 11));
        assert!(!take(&a, 12));
        assert!(take(&b, 12), "another script");
        assert!(take(&a, 10), "it has its turn");
        gone.borrow_mut().push(who(10));
        assert!(take(&a, 12));
        assert!(!take(&a, 13));
        gone.borrow_mut().extend([who(11), who(12)]);
        assert!(take(&a, 13) && take(&a, 14));
        assert!(!take(&a, 15));
        gone.borrow_mut().push(who(13));
        assert!((15..30).all(|n| take(&a, n)), "they give nothing to serve");
    }

    #[test]
    fn a_corrupt_text_output_is_not_restored() {
        let td = tempfile::tempdir().unwrap();
        let (st, run) = (state(td.path()), run_in(td.path()));
        let src = td.path().join("gen");
        let text = run.roots.normalize_text_bytes(b"pub const N: u32 = 7;\n");
        std::fs::write(&src, &text).unwrap();
        let digest = run.store.put_blob(&src).unwrap();
        let path = format!("{}/gen.rs", crate::key::TARGET_PLACEHOLDER);
        let meta = Meta {
            text: vec![path.clone()],
            ..Meta::default()
        };
        let out = OutputRef {
            path,
            digest,
            exec: false,
            size: text.len() as u64,
        };
        let e = entry(&meta, vec![out], b"");
        let dst = run.place.out_dir.join("gen.rs");
        restore(&st, &run, &e, &meta, &|| {}).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"pub const N: u32 = 7;\n");
        std::fs::remove_file(&dst).unwrap();
        let blob = run.store.blob_file_for_tests(&digest);
        let mut torn = std::fs::read(&blob).unwrap();
        *torn.last_mut().unwrap() ^= 1;
        crate::sys::fs::remove_file(&blob).unwrap();
        std::fs::write(&blob, torn).unwrap();
        assert!(restore(&st, &run, &e, &meta, &|| {}).is_err());
        assert!(!dst.exists());
    }

    /// A peer's trusted run is taken unless this machine's own run of the key gave another
    /// result: then the key is refused here.
    #[test]
    fn a_peers_run_that_differs_from_ours_is_refused() {
        let td = tempfile::tempdir().unwrap();
        let (st, run) = (state(td.path()), run_in(td.path()));
        let m = DepInfo::default();
        let fk = full_key(&st, &run, &m).unwrap();
        let theirs = || entry(&Meta::default(), Vec::new(), b"cargo:rustc-cfg=a\n");
        let own = |stdout: &[u8]| {
            let e = entry(&Meta::default(), Vec::new(), stdout);
            run.store.put(&scripts::candidate_key(&fk), &e).unwrap();
        };
        own(b"cargo:rustc-cfg=a\n");
        assert!(matches!(
            accept(&st, &run, &fk, &m, theirs()),
            Found::Entry(_, true)
        ));
        assert!(matches!(find(&st, &run, false), Found::Entry(_, false)));
        own(b"cargo:rustc-cfg=b\n");
        assert!(matches!(
            accept(&st, &run, &fk, &m, theirs()),
            Found::Refused
        ));
        assert!(matches!(find(&st, &run, false), Found::Refused));
        // Peers ask for the trusted run by its own key: it is the mark now.
        let served = run.store.get(&scripts::trusted_key(&fk)).unwrap();
        assert!(marks_refused(&served));
    }
}
