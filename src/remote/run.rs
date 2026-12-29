//! Cargo commands that run on another machine of the farm: `cargo test --target <its platform>`
//! typed here, run there on a copy of the checkout, with its own tools and its own mmrc. The
//! files go by content over the farm's connection, only those the other machine lacks; what the
//! command prints comes back as it is printed, and the files a build makes land where a build
//! here would have left them.
//!
//! The copy ([`Tree`]) stays there, so the next command writes only what changed since and cargo
//! rebuilds only that. A copy nobody used for [`KEEP`] goes ([`prune`]).

use crate::Digest;
use crate::away::What;
use crate::daemon::hooks::HookPoint;
use crate::daemon::state::State;
use crate::hashcache::hex;
use crate::remote::proto::{
    Back, NodeId, PeerMsg, PeerReply, Refusal, RemoteOutput, RunFile, RunSpec, Wire,
};
use crate::remote::server::PeerConn;
use crate::remote::xfer::{self, Encoding};
use crate::spawn::{Io, Spec, spawn_long_lived};
use crate::store::Store;
use serde::{Deserialize, Serialize};
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, mpsc};
use std::time::{Duration, Instant, SystemTime};

/// Set for a command that came from another machine: it goes no further.
pub const AWAY_ENV: &str = "MMRC_AWAY";

/// How long a copy of a checkout stays unused.
pub const KEEP: Duration = Duration::from_secs(14 * 24 * 3600);

/// How long one does while the disk is short of space.
pub const KEEP_SHORT: Duration = Duration::from_secs(12 * 3600);

/// Copies of one checkout, for commands on different versions of it at once.
pub(crate) const TREES: usize = 4;

/// How long a command is asked to end before it is made to.
const END_GRACE: Duration = Duration::from_secs(5);

/// How long what a command left running may hold its output open once it ended.
const LEFT_GRACE: Duration = Duration::from_secs(10);

/// The most that is still passed on after that: more than a pipe holds, so all the command
/// itself printed.
const LEFT_MOST: usize = 1 << 20;

/// Pieces of a command's input or output that wait for the other end to take them.
const PIECES: usize = 4;

/// Files that come to more than this are announced before they go.
const SAY_BYTES: u64 = 20_000_000;

/// The directory of the copies, in the jobs' scratch root: on the store's volume, and gone with
/// it when mmrc's storage moves or mmrc is uninstalled.
pub fn trees_dir(scratch_root: &Path) -> PathBuf {
    scratch_root.join("away")
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

// ---- The copy ----

/// A file as the copy got it. `written` is its modification time then: a file with another time
/// or length was changed by a command, and is written again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Laid {
    what: What,
    digest: Digest,
    size: u64,
    written: Option<SystemTime>,
}

/// One copy of a checkout: `<trees>/<client and checkout>/<n>`, its files under `t`.
struct Tree {
    dir: PathBuf,
    /// Held as long as a command uses it: shared by those on the same version.
    lock: File,
}

impl Tree {
    fn files(&self) -> PathBuf {
        self.dir.join("t")
    }

    fn list(&self) -> PathBuf {
        self.dir.join("files")
    }

    /// What it holds; `None` when that isn't known (a sync cut short).
    fn had(&self) -> Option<BTreeMap<String, Laid>> {
        held(&self.list())
    }
}

/// What the copy with the list `list` holds.
fn held(list: &Path) -> Option<BTreeMap<String, Laid>> {
    postcard::from_bytes(&std::fs::read(list).ok()?).ok()
}

/// The files `spec` wants, by path. `Err` for a path or a link that leads out of the copy.
fn wanted(spec: &RunSpec) -> Result<BTreeMap<String, &RunFile>, String> {
    let mut out = BTreeMap::new();
    let dirs = (spec.roots.iter().map(|(r, _)| r)).chain([&spec.cwd]);
    for p in dirs.chain(spec.files.iter().map(|f| &f.path)) {
        if !crate::away::stays_inside(p) {
            return Err(format!("{p:?} is no path a copy may have"));
        }
    }
    for f in &spec.files {
        if let What::Link(to) = &f.what
            && !crate::away::link_stays_inside(&f.path, to)
        {
            return Err(format!(
                "{} links to {to}, outside the files that go",
                f.path
            ));
        }
        out.insert(f.path.clone(), f);
    }
    Ok(out)
}

/// Whether the disk of `trees` ([`trees_dir`], named in small letters) takes names that differ
/// only in case for one.
fn ignores_case(trees: &Path) -> bool {
    let name = trees.file_name().unwrap_or_default();
    trees.with_file_name(name.to_ascii_uppercase()).exists()
}

/// Make `wants` what such a disk can hold: of two files it takes for one that are the same, the
/// first. `Err` names two that are not, or a file and a folder.
fn fold_case(wants: &mut BTreeMap<String, &RunFile>) -> Result<(), (String, String)> {
    let mut seen: HashMap<String, (String, &RunFile)> = HashMap::new();
    let mut twice = Vec::new();
    for (p, f) in wants.iter() {
        match seen.entry(p.to_lowercase()) {
            Entry::Vacant(e) => {
                e.insert((p.clone(), f));
            }
            Entry::Occupied(e) => {
                let (first, o) = e.get();
                if o.digest != f.digest || o.what != f.what {
                    return Err((first.clone(), p.clone()));
                }
                twice.push(p.clone());
            }
        }
    }
    for p in &twice {
        wants.remove(p);
    }
    for p in wants.keys() {
        let low = p.to_lowercase();
        for (end, _) in low.match_indices('/') {
            if let Some((file, _)) = seen.get(&low[..end])
                && !Path::new(p).starts_with(file)
            {
                return Err((file.clone(), p.clone()));
            }
        }
    }
    Ok(())
}

/// Whether a copy with `had` is what `wants` says, as it was written.
fn same(had: &BTreeMap<String, Laid>, wants: &BTreeMap<String, &RunFile>) -> bool {
    had.len() == wants.len()
        && (had.iter().zip(wants)).all(|((a, h), (b, w))| {
            a == b && h.what == w.what && h.digest == w.digest && h.size == w.size
        })
}

/// How many files a copy with `had` lacks or has otherwise than `wants` says.
fn apart(had: &BTreeMap<String, Laid>, wants: &BTreeMap<String, &RunFile>) -> usize {
    let same = |(p, h): &(&String, &Laid)| {
        (wants.get(*p)).is_some_and(|w| h.what == w.what && h.digest == w.digest)
    };
    had.len().max(wants.len()) - had.iter().filter(same).count()
}

/// The files in the copy at `root` that it did not get, with their times. What is built
/// (`target`) is none of the checkout.
fn others(root: &Path, had: &BTreeMap<String, Laid>) -> BTreeMap<String, Option<SystemTime>> {
    let mut out = BTreeMap::new();
    let mut dirs = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, at)) = dirs.pop() {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let Ok(name) = e.file_name().into_string() else {
                continue;
            };
            let path = match at.is_empty() {
                true => name.clone(),
                false => format!("{at}/{name}"),
            };
            match e.file_type() {
                Ok(t) if t.is_dir() => {
                    if name != "target" && name != ".git" {
                        dirs.push((e.path(), path));
                    }
                }
                Ok(_) if !had.contains_key(&path) => {
                    out.insert(path, e.metadata().and_then(|m| m.modified()).ok());
                }
                _ => {}
            }
        }
    }
    out
}

/// A copy before a command runs in it, to tell what that changes.
struct Before {
    had: BTreeMap<String, Laid>,
    others: BTreeMap<String, Option<SystemTime>>,
}

impl Before {
    fn of(tree: &Tree) -> Before {
        let had = tree.had().unwrap_or_default();
        let others = others(&tree.files(), &had);
        Before { had, others }
    }

    /// The files of the copy at `root` that are not as they were.
    fn changed(&self, root: &Path) -> Vec<String> {
        let gone = |p: &&String| root.join(p.as_str()).symlink_metadata().is_err();
        let now = others(root, &self.had);
        let mut out: Vec<String> = (self.had.iter())
            .filter(|(p, h)| !untouched(&root.join(p.as_str()), h))
            .map(|(p, _)| p.clone())
            .chain(self.others.keys().filter(gone).cloned())
            .chain(
                (now.iter())
                    .filter(|(p, t)| self.others.get(*p) != Some(t))
                    .map(|(p, _)| p.clone()),
            )
            .collect();
        out.sort();
        out
    }
}

/// A copy to run on, of those under `base`: one nobody uses (`true`), else one in use with
/// exactly the files wanted, else (`None`) none yet.
fn free_tree(base: &Path, wants: &BTreeMap<String, &RunFile>) -> io::Result<Option<(Tree, bool)>> {
    // The copy that differs least first: several branches may share them. One that is mostly
    // something else is taken over only once there are no new ones.
    let mut order: Vec<(u8, usize, usize)> = (0..TREES)
        .map(|n| match held(&base.join(n.to_string()).join("files")) {
            None => (1, 0, n),
            Some(h) => {
                let d = apart(&h, wants);
                let other = d * 2 > h.len().max(wants.len());
                (if other { 2 } else { 0 }, d, n)
            }
        })
        .collect();
    order.sort_unstable();
    for (_, _, n) in order {
        let dir = base.join(n.to_string());
        crate::sys::fs::create_private(&dir)?;
        let lock = crate::pool::open_lock(&dir.join("lock"))?;
        let tree = Tree { dir, lock };
        if crate::pool::flock(&tree.lock, crate::sys::LOCK_EX | crate::sys::LOCK_NB) {
            return Ok(Some((tree, true)));
        }
        if crate::pool::flock(&tree.lock, crate::sys::LOCK_SH | crate::sys::LOCK_NB)
            && tree.had().is_some_and(|h| same(&h, wants))
        {
            return Ok(Some((tree, false)));
        }
    }
    Ok(None)
}

/// Make `tree`, held alone, what `wants` says, from the blobs in `store`: only what differs is
/// written, so the rest keeps the times cargo goes by.
fn lay(tree: &Tree, wants: &BTreeMap<String, &RunFile>, store: &Store) -> io::Result<()> {
    let root = tree.files();
    let had = tree.had();
    // From here on until it is whole, what it holds isn't known.
    let _ = std::fs::remove_file(tree.list());
    let mut had = match had {
        Some(h) => h,
        None => {
            remove(&root)?;
            BTreeMap::new()
        }
    };
    std::fs::create_dir_all(&root)?;
    had.retain(|p, h| {
        let at = root.join(p);
        let kept = (wants.get(p))
            .is_some_and(|w| h.what == w.what && h.digest == w.digest && untouched(&at, h));
        if !kept {
            let _ = remove(&at);
            // Its folders too, once empty.
            let mut up = Path::new(p.as_str()).parent();
            while let Some(d) = up.filter(|d| !d.as_os_str().is_empty()) {
                if std::fs::remove_dir(root.join(d)).is_err() {
                    break;
                }
                up = d.parent();
            }
        }
        kept
    });
    for (p, w) in wants {
        if had.contains_key(p) {
            continue;
        }
        let at = root.join(p);
        // A folder or file a command left in its way.
        remove(&at)?;
        if let Some(dir) = at.parent() {
            make_dirs(&root, dir)?;
        }
        let written = match &w.what {
            What::Link(to) => {
                crate::sys::fs::symlink(to, &at)?;
                None
            }
            What::File { executable } => {
                store.restore_blob(&w.digest, &at, *executable)?;
                std::fs::metadata(&at)?.modified().ok()
            }
        };
        let laid = Laid {
            what: w.what.clone(),
            digest: w.digest,
            size: w.size,
            written,
        };
        had.insert(p.clone(), laid);
    }
    let bytes = postcard::to_stdvec(&had).map_err(io::Error::other)?;
    let tmp = tree.dir.join("files.new");
    std::fs::write(&tmp, bytes)?;
    crate::sys::fs::rename(&tmp, &tree.list())
}

/// Make `dir` under `root`, a file in place of one of its folders removed.
fn make_dirs(root: &Path, dir: &Path) -> io::Result<()> {
    if std::fs::create_dir_all(dir).is_ok() {
        return Ok(());
    }
    for d in dir.ancestors().take_while(|d| *d != root) {
        if d.symlink_metadata().is_ok_and(|m| !m.is_dir()) {
            std::fs::remove_file(d)?;
        }
    }
    std::fs::create_dir_all(dir)
}

fn remove(p: &Path) -> io::Result<()> {
    let r = match p.symlink_metadata() {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(p),
        Ok(_) => std::fs::remove_file(p),
        Err(e) => Err(e),
    };
    match r {
        Err(e)
            if !matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Err(e)
        }
        _ => Ok(()),
    }
}

fn untouched(at: &Path, h: &Laid) -> bool {
    match (&h.what, at.symlink_metadata()) {
        (What::Link(to), Ok(_)) => std::fs::read_link(at).is_ok_and(|t| t == Path::new(to)),
        (What::File { .. }, Ok(m)) => {
            m.is_file() && m.len() == h.size && m.modified().ok() == h.written
        }
        _ => false,
    }
}

/// Remove the copies under `trees` nobody used for `keep`; their pools go with them
/// ([`crate::pool::reclaim_stale`]). Returns how many went.
pub fn prune(trees: &Path, keep: Duration) -> usize {
    let dirs = |d: &Path| -> Vec<PathBuf> {
        (std::fs::read_dir(d).into_iter().flatten().flatten())
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect()
    };
    let mut n = 0;
    for base in dirs(trees) {
        for dir in dirs(&base) {
            let Ok(lock) = crate::pool::open_lock(&dir.join("lock")) else {
                continue;
            };
            // One no command came to use (its files were cut short) is as old as its lock.
            let used = std::fs::metadata(dir.join("used")).or_else(|_| lock.metadata());
            let old = (used.and_then(|m| m.modified()))
                .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > keep));
            if old && crate::pool::flock(&lock, crate::sys::LOCK_EX | crate::sys::LOCK_NB) {
                // Its list first: a removal cut short leaves a copy that is written anew.
                let _ = std::fs::remove_file(dir.join("files"));
                n += usize::from(std::fs::remove_dir_all(&dir).is_ok());
            }
        }
        // Only an empty one goes.
        let _ = std::fs::remove_dir(&base);
    }
    n
}

// ---- What is printed ----

/// The client's own paths in place of the copy's, in output that comes in pieces.
struct Relabel {
    /// A directory of the copy, and what the client calls it.
    pairs: Vec<(Vec<u8>, Vec<u8>)>,
    /// Both as JSON writes them, for lines of it.
    in_json: Vec<(Vec<u8>, Vec<u8>)>,
    held: Vec<u8>,
    /// Whether the line under way is one of JSON; `None` at its start.
    json: Option<bool>,
}

impl Relabel {
    fn new(root: &Path, roots: &[(String, String)]) -> Relabel {
        // A program told its directory by the system names it without links.
        #[cfg(unix)]
        let canonical = root.canonicalize().ok().filter(|r| r != root);
        #[cfg(not(unix))]
        let canonical: Option<PathBuf> = None;
        let mut pairs = Vec::new();
        for (there, theirs) in roots {
            for root in std::iter::once(root).chain(canonical.as_deref()) {
                // With this system's separators throughout.
                let at: PathBuf = root.join(there).components().collect();
                let at = at.display().to_string();
                if cfg!(windows) {
                    pairs.push((at.replace('\\', "/"), theirs.clone()));
                }
                pairs.push((at, theirs.clone()));
            }
        }
        // A root inside another goes first.
        pairs.sort_by_key(|(at, _)| std::cmp::Reverse(at.len()));
        let json = |s: &str| {
            let s = serde_json::Value::from(s).to_string();
            s.as_bytes()[1..s.len() - 1].to_vec()
        };
        Relabel {
            in_json: pairs.iter().map(|(a, t)| (json(a), json(t))).collect(),
            pairs: (pairs.into_iter())
                .map(|(a, t)| (a.into_bytes(), t.into_bytes()))
                .collect(),
            held: Vec::new(),
            json: None,
        }
    }

    /// `piece` as the client sees it, but an end that may be the beginning of a path.
    fn push(&mut self, piece: &[u8]) -> Vec<u8> {
        self.held.extend_from_slice(piece);
        let begun = |at: &[u8]| {
            let most = at.len().min(self.held.len());
            (1..=most).rev().find(|n| self.held.ends_with(&at[..*n]))
        };
        let keep = (self.pairs.iter().chain(&self.in_json))
            .filter_map(|(at, _)| begun(at))
            .max()
            .unwrap_or(0);
        let rest = self.held.split_off(self.held.len() - keep);
        let out = std::mem::replace(&mut self.held, rest);
        self.relabel(out)
    }

    fn end(&mut self) -> Vec<u8> {
        let out = std::mem::take(&mut self.held);
        self.relabel(out)
    }

    fn relabel(&mut self, b: Vec<u8>) -> Vec<u8> {
        let name = |c: &u8| c.is_ascii_alphanumeric() || b"_-.".contains(c) || !c.is_ascii();
        let mut out = Vec::with_capacity(b.len());
        let mut rest = b.as_slice();
        while !rest.is_empty() {
            let json = *self.json.get_or_insert(rest[0] == b'{');
            let pairs = if json { &self.in_json } else { &self.pairs };
            // Not a directory whose name only begins so.
            let hit = (pairs.iter())
                .find(|(at, _)| rest.starts_with(at) && !rest.get(at.len()).is_some_and(name));
            match hit {
                Some((at, theirs)) => {
                    out.extend_from_slice(theirs);
                    rest = &rest[at.len()..];
                }
                None => {
                    if rest[0] == b'\n' {
                        self.json = None;
                    }
                    out.push(rest[0]);
                    rest = &rest[1..];
                }
            }
        }
        out
    }
}

/// The files a line of cargo's JSON messages names that the client gets: those in the profile's
/// dir of `target` and its examples, and test binaries. Each with its place under the client's
/// dir of that target.
fn built(line: &[u8], target: &str) -> Vec<(PathBuf, String)> {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(line) else {
        return Vec::new();
    };
    if v["reason"] != "compiler-artifact" {
        return Vec::new();
    }
    let exe = v["executable"].as_str();
    let names = (v["filenames"].as_array().into_iter().flatten()).filter_map(|f| f.as_str());
    let mut out: Vec<(PathBuf, String)> = Vec::new();
    for f in names.chain(exe) {
        let slashed = f.replace('\\', "/");
        let Some((_, rel)) = slashed.rsplit_once(&format!("/{target}/")) else {
            continue;
        };
        let parts: Vec<&str> = rel.split('/').collect();
        let place = match parts.as_slice() {
            [_, _] | [_, "examples", _] => rel.to_string(),
            [profile, .., name] if v["profile"]["test"] == true && Some(f) == exe => {
                format!("{profile}/deps/{name}")
            }
            _ => continue,
        };
        if !out.iter().any(|(_, p)| *p == place) {
            out.push((PathBuf::from(f), place));
        }
    }
    out
}

/// A line of cargo's JSON messages with the files it says were built where the client gets
/// them, under its target dir `dir`; as it is when it names none.
fn built_there(line: &[u8], target: &str, dir: &str) -> Vec<u8> {
    let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(line) else {
        return line.to_vec();
    };
    if v["reason"] != "compiler-artifact" {
        return line.to_vec();
    }
    let places = built(line, target);
    let moved = |f: &mut serde_json::Value| {
        let Some(s) = f.as_str() else { return };
        let slashed = s.replace('\\', "/");
        let known = places.iter().find(|(at, _)| at == Path::new(s));
        let rel = known.map(|(_, p)| p.as_str()).or_else(|| {
            let (_, rel) = slashed.rsplit_once(&format!("/{target}/"))?;
            Some(rel)
        });
        if let Some(rel) = rel {
            *f = format!("{dir}/{target}/{rel}").into();
        }
    };
    let files = v["filenames"].as_array_mut().into_iter().flatten();
    files.for_each(moved);
    moved(&mut v["executable"]);
    let mut out = v.to_string().into_bytes();
    out.push(b'\n');
    out
}

/// The files at `at`: itself, or all in it (a `.dSYM`), each with its place.
fn files_at(at: &Path, place: &str, out: &mut Vec<(PathBuf, String)>) {
    if !at.is_dir() {
        out.push((at.to_path_buf(), place.to_string()));
        return;
    }
    for e in std::fs::read_dir(at).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        files_at(&e.path(), &format!("{place}/{name}"), out);
    }
}

// ---- The machine it runs on ----

/// Serve a run session of member `client`, whose first frame is `first`.
pub fn serve(
    state: &State,
    mut conn: PeerConn,
    client: NodeId,
    first: PeerMsg,
) -> anyhow::Result<()> {
    let r = serve_on(state, &mut conn, client, first);
    if let Err(e) = &r {
        // Why its command ends here; nothing, if the client is gone.
        let why = format!("{}: {e:#}", state.membership.name());
        let _ = conn.send(&PeerReply::Refuse(Refusal::Farm(why)));
    }
    r
}

fn serve_on(
    state: &State,
    conn: &mut PeerConn,
    client: NodeId,
    first: PeerMsg,
) -> anyhow::Result<()> {
    let PeerMsg::Run(spec) = first else {
        anyhow::bail!("run session opened with {first:?}");
    };
    let refuse = |conn: &PeerConn, why: String| -> anyhow::Result<()> {
        tracing::info!("refused to run a command: {why}");
        conn.send(&PeerReply::Refuse(Refusal::Farm(why)))?;
        Ok(())
    };
    let cfg = state.cfg();
    let me = state.membership.name().to_string();
    if !cfg.accept_commands() {
        let why = format!("{me} runs no commands of other machines (accept_commands is off there)");
        return refuse(conn, why);
    }
    if let Some(why) = state.stores.drive_hangs() {
        return refuse(conn, format!("{me}: {why}"));
    }
    if crate::remote::server::store_full(state) {
        return refuse(conn, format!("{me} is short of disk space"));
    }
    let mut wants = match wanted(&spec) {
        Ok(w) => w,
        Err(why) => return refuse(conn, why),
    };
    let trees = trees_dir(&state.opts.scratch_root);
    crate::sys::fs::create_private(&trees)?;
    if ignores_case(&trees)
        && let Err((a, b)) = fold_case(&mut wants)
    {
        let why = format!("{me}'s disk cannot hold both {a} and {b}: they differ only in case");
        return refuse(conn, why);
    }
    prune(&trees, KEEP);
    let store = state.stores.store_at(&state.opts.store_root)?;
    let mut seen = HashSet::new();
    let blobs: Vec<(Digest, u64)> = (wants.values())
        .filter(|f| matches!(f.what, What::File { .. }) && seen.insert(f.digest))
        .map(|f| (f.digest, f.size))
        .collect();
    let digests: Vec<Digest> = blobs.iter().map(|(d, _)| *d).collect();
    let pending = store.pending(&digests);
    conn.beating(true);
    if !super::job_server::receive_missing(state, conn, &store, client, &blobs)? {
        return Ok(());
    }

    conn.waiting(true);
    let id = tree_name(&client, &spec);
    let base = trees.join(&id);
    let tree = loop {
        if conn.dead() {
            return Ok(());
        }
        let Some((tree, alone)) = free_tree(&base, &wants)? else {
            std::thread::sleep(Duration::from_millis(500));
            continue;
        };
        if alone {
            lay(&tree, &wants, &store)?;
            // Not one step on every system: another command may take it in between.
            crate::pool::flock(&tree.lock, crate::sys::LOCK_SH);
            if !tree.had().is_some_and(|h| same(&h, &wants)) {
                continue;
            }
        }
        break tree;
    };
    drop(pending);
    let used = || {
        let _ = std::fs::write(tree.dir.join("used"), b"");
    };
    used();
    let root = tree.files();
    // It may hold no file.
    std::fs::create_dir_all(root.join(&spec.cwd))?;
    let env = match environment(state, &spec, &root) {
        Ok(e) => e,
        Err(why) => return refuse(conn, why),
    };
    let args = (std::iter::once("cargo")).chain(spec.args.iter().map(String::as_str));
    let run = Spec {
        // Elsewhere than on Windows (whose daemon runs from a copy) the binary may have been
        // replaced since this daemon started.
        program: if cfg!(windows) {
            std::env::current_exe()?
        } else {
            crate::service::daemon_exe()?
        },
        args: args.map(Into::into).collect(),
        env,
        cwd: Some(root.join(&spec.cwd)),
    };
    let from = state.peers.host_of(&client);
    tracing::info!(
        "runs `cargo {}` for {} in {id}",
        spec.args.first().map_or("", |a| a),
        from.as_deref().unwrap_or("a member"),
    );
    let before = (spec.back == Back::Changed).then(|| Before::of(&tree));
    let done = command(state, conn, &spec, &root, &run, before.as_ref());
    used();
    done
}

/// The name of the copies of `spec`'s checkout, `client`'s.
fn tree_name(client: &NodeId, spec: &RunSpec) -> String {
    let mut h = blake3::Hasher::new();
    h.update(client);
    h.update(spec.roots.first().map_or("", |(r, _)| r).as_bytes());
    hex(h.finalize().as_bytes())[..16].to_string()
}

fn set(env: &mut Vec<(OsString, OsString)>, k: &str, v: &str) {
    env.retain(|(have, _)| have.as_os_str() != k);
    env.push((k.into(), v.into()));
}

/// The environment of the command: this machine's login shell's, what the client sent, and its
/// toolchain, installed first if this machine lacks it. `Err` says what is missing, with its fix.
fn environment(
    state: &State,
    spec: &RunSpec,
    root: &Path,
) -> Result<Vec<(OsString, OsString)>, String> {
    let mut env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    let login = crate::setup::login_shell_env();
    for (k, v) in login.iter().chain(&spec.env) {
        set(&mut env, k, v);
    }
    set(&mut env, AWAY_ENV, "1");
    // The tools mmrc installed here, after the user's own.
    let more = crate::buildtools::download::dirs();
    if !more.is_empty() {
        let had = (env.iter().find(|(k, _)| crate::extras::is_path(k))).map(|(_, v)| v.clone());
        let had = had.unwrap_or_default();
        if let Ok(path) = std::env::join_paths(std::env::split_paths(&had).chain(more)) {
            env.retain(|(k, _)| !crate::extras::is_path(k));
            env.push(("PATH".into(), path));
        }
    }
    if let Some((k, v)) = crate::sys::emulated_libs() {
        set(&mut env, k, &v.to_string_lossy());
    }
    if let Some((want, components)) = &spec.toolchain {
        let name = toolchain(
            state,
            want,
            components.as_deref(),
            &spec.commit,
            &spec.target,
        )?;
        set(&mut env, "RUSTUP_TOOLCHAIN", &name);
    }
    let args: Vec<OsString> = spec.args.iter().map(Into::into).collect();
    let sub = crate::fetch::subcommand(&args).map(|(_, s)| s);
    if let Some(e) = sub.and_then(crate::extras::for_subcommand) {
        subcommand_program(state, &e)?;
    }
    // The project may name a cross linker for this target, which its own platform needs none of.
    let host = crate::remote::server::host_triple();
    if cfg!(unix) && crate::platforms::runs_natively(&host, &spec.target) {
        let path = env.iter().find(|(k, _)| k == "PATH");
        let dirs: Vec<PathBuf> = path
            .map(|(_, v)| std::env::split_paths(v).collect())
            .unwrap_or_default();
        let named = crate::cargo_config::target_key(&root.join(&spec.cwd), &spec.target, "linker");
        if named.is_some_and(|l| !l.contains('/') && !dirs.iter().any(|d| d.join(&l).is_file())) {
            let var = crate::cargo_config::target_var(&spec.target, "LINKER");
            set(&mut env, &var, "cc");
        }
    }
    Ok(env)
}

/// Have `e`, the program of the command's subcommand, here: installed as a toolchain it needs is,
/// unless `auto_install` is off.
fn subcommand_program(state: &State, e: &crate::extras::Extra) -> Result<(), String> {
    let me = state.membership.name();
    let cfg = state.cfg();
    if !(cfg.auto_install).unwrap_or_else(|| cfg.accept_toolchain_installs()) {
        return Err(format!(
            "{me} has no {} (`mmrc farm install {me}` adds it)",
            e.name
        ));
    }
    tracing::info!("installing {} for a member's command", e.name);
    crate::extras::install(e, false, &|step| tracing::info!("{step}"))
        .map_err(|why| format!("{me} has no {}, and {why}", e.name))
}

/// Whether toolchain `want` of machine `me`, whose rustc is of commit `theirs`, is the client's,
/// of commit `ours`; `Err` says how to make it so. One that names no commit counts as the same.
fn same_commit(me: &str, want: &str, theirs: &str, ours: &str) -> Result<(), String> {
    let known = |c: &str| crate::toolchain::is_commit_hash(c);
    if theirs == ours || !known(theirs) || !known(ours) {
        return Ok(());
    }
    let short = |c: &str| c[..c.len().min(9)].to_string();
    Err(format!(
        "rust {want} on {me} is another one ({}, here {}): `rustup update {want}` on both, or \
         name one by its date (`nightly-2026-01-01`) in rust-toolchain.toml",
        short(theirs),
        short(ours)
    ))
}

/// A rustup toolchain of this machine.
struct Installed {
    name: String,
    commit: String,
    sysroot: PathBuf,
}

/// Which of `have` is `want` by another name: `stable` for `1.95.0`, its rustc of the same known
/// `commit` and nothing of `components` missing.
fn same_by_another_name<'a>(
    have: &'a [Installed],
    commit: &str,
    components: Option<&[String]>,
) -> Option<&'a Installed> {
    have.iter().find(|t| {
        let known = crate::toolchain::is_commit_hash(commit) && t.commit == commit;
        let has = || crate::setup::wanted_components(&t.sysroot);
        known && components.is_none_or(|w| has().is_some_and(|h| w.iter().all(|c| h.contains(c))))
    })
}

/// Have rustup toolchain `want`, whose rustc is of `commit`, here with `components` and the std
/// for `target`. Returns its name here.
fn toolchain(
    state: &State,
    want: &str,
    components: Option<&[String]>,
    commit: &str,
    target: &str,
) -> Result<String, String> {
    use crate::toolchain::ToolchainOrigin::Rustup;
    let full = format!("{want}-{}", crate::remote::server::host_triple());
    let have = || -> Vec<Installed> {
        (crate::setup::local_toolchains().into_iter())
            .filter_map(|(info, rustc)| {
                let Rustup { toolchain } = info.origin else {
                    return None;
                };
                Some(Installed {
                    name: toolchain,
                    commit: info.id.commit,
                    sysroot: rustc.parent()?.parent()?.to_path_buf(),
                })
            })
            .collect()
    };
    let sysroot = || {
        let it = (have().into_iter()).find(|t| t.name == want || t.name == full);
        it.map(|t| (t.sysroot, t.commit))
    };
    let me = state.membership.name();
    let has_std = |s: &Path| s.join("lib/rustlib").join(target).join("lib").is_dir();
    if let Some((dir, theirs)) = sysroot() {
        same_commit(me, want, &theirs, commit)?;
        if has_std(&dir) {
            return Ok(want.to_string());
        }
    } else if let Some(t) = same_by_another_name(&have(), commit, components)
        && has_std(&t.sysroot)
    {
        return Ok(t.name.clone());
    }
    if !state.cfg().accept_toolchain_installs() {
        return Err(format!(
            "{me} lacks rust {want} for {target} and installs none for other machines: \
             `rustup toolchain install {want} --target {target}` there"
        ));
    }
    let _one = lock(&super::install::ONE);
    if sysroot().is_none() {
        crate::setup::install_toolchain_here(me, want, components)?;
    }
    let Some((dir, theirs)) = sysroot() else {
        crate::setup::add_target_here(me, want, target)?;
        return Ok(want.to_string());
    };
    same_commit(me, want, &theirs, commit)?;
    if !has_std(&dir) {
        crate::setup::add_target_here(me, want, target)?;
    }
    Ok(want.to_string())
}

/// Run `run` and pass on what it prints, then its exit code and the files it built.
fn command(
    state: &State,
    conn: &PeerConn,
    spec: &RunSpec,
    root: &Path,
    run: &Spec,
    before: Option<&Before>,
) -> anyhow::Result<()> {
    // This thread and its helpers send; the reader below receives.
    let mut incoming = conn.stream()?;
    super::transport::timeout_set(incoming.set_read_timeout(None))?;
    // A client may take its output slowly (a pager holds it): the command waits, as it would
    // there. One that is gone ends the connection, and the write with it.
    conn.patient()?;
    let mut child = spawn_long_lived(run, [Io::Pipe, Io::Pipe, Io::Pipe], &[], true)?;
    let pid = child.id() as crate::sys::Pid;
    let pipes = (|| -> io::Result<_> {
        let input = feeder(child.stdin.take())?;
        Ok((
            input,
            pump(child.stdout.take())?,
            pump(child.stderr.take())?,
        ))
    })();
    let (input, stdout, stderr) = match pipes {
        Ok(p) => p,
        Err(e) => {
            crate::sys::signal(pid, crate::sys::SIGKILL, true);
            let _ = child.wait();
            return Err(e.into());
        }
    };
    conn.waiting(true);
    // Until it is reaped: its pid is signalled only while no other process can have it.
    let running = Mutex::new(true);
    let ended = std::sync::Condvar::new();
    // When it exited.
    let exited = OnceLock::<Instant>::new();
    let (frames, asks) = mpsc::channel::<PeerMsg>();
    let files = Mutex::new(Vec::<(PathBuf, String)>::new());
    std::thread::scope(|s| -> anyhow::Result<()> {
        let (running, ended, exited, files) = (&running, &ended, &exited, &files);
        // What the client sends: its stdin; its leaving, which ends the command.
        s.spawn(move || {
            use crate::remote::proto::{PEER_MAX_DECODED, PEER_MAX_FRAME};
            let mut input = Some(input);
            loop {
                let m: io::Result<PeerMsg> = crate::protocol::read_frame_bounded(
                    &mut incoming,
                    PEER_MAX_FRAME,
                    PEER_MAX_DECODED,
                );
                match m {
                    Ok(PeerMsg::Stdin(b)) => {
                        if !feed(&mut input, b, &|| exited.get().is_some(), &|| conn.dead()) {
                            break;
                        }
                    }
                    Ok(PeerMsg::Cancel | PeerMsg::Done) | Err(_) => break,
                    Ok(m) => {
                        let _ = frames.send(m);
                    }
                }
            }
            drop((input, frames));
            // Nor is anything more for the client.
            crate::sys::net::end(&incoming);
            let g = lock(running);
            if *g {
                crate::sys::signal(pid, crate::sys::SIGTERM, true);
                let (g, _) = (ended.wait_timeout_while(g, END_GRACE, |r| *r))
                    .unwrap_or_else(|p| p.into_inner());
                if *g {
                    crate::sys::signal(pid, crate::sys::SIGKILL, true);
                }
            }
        });
        // A client that left meanwhile shows in the reader, which ends the command.
        let _ = conn.send(&PeerReply::Ready { queued_us: 0 });
        let printed = |from| Printed {
            from,
            exited,
            grace: LEFT_GRACE,
            all: false,
            past: 0,
        };
        let (out_from, err_from) = (printed(stdout), printed(stderr));
        // Dropped by each of the two once all is passed on.
        let (out_open, open) = mpsc::channel::<()>();
        let err_open = out_open.clone();
        let out = s.spawn(move || {
            let _open = out_open;
            let line = |l: &[u8], json: bool| {
                lock(files).extend(built(l, &spec.target));
                match json {
                    true => built_there(l, &spec.target, &spec.target_dir),
                    false if l.starts_with(b"{\"reason\":") => Vec::new(),
                    false => l.to_vec(),
                }
            };
            let labels = Relabel::new(root, &spec.roots);
            let send = |b| conn.send(&PeerReply::Stdout(b));
            match spec.back {
                Back::Nothing | Back::Changed => relay(out_from, labels, None, send),
                Back::Built { json } => relay(out_from, labels, Some(&|l| line(l, json)), send),
            }
        });
        let err = s.spawn(move || {
            let _open = err_open;
            let labels = Relabel::new(root, &spec.roots);
            relay(err_from, labels, None, |b| conn.send(&PeerReply::Stderr(b)));
        });
        #[cfg(unix)]
        crate::pool::wait_exited(pid);
        #[cfg(not(unix))]
        let _ = child.wait();
        let _ = exited.set(Instant::now());
        // What it left running holds its output open: not for good.
        if open.recv_timeout(LEFT_GRACE) == Err(mpsc::RecvTimeoutError::Timeout) {
            #[cfg(unix)]
            crate::sys::signal(pid, crate::sys::SIGKILL, true);
        }
        let _ = (out.join(), err.join());
        let status = {
            let mut g = lock(running);
            *g = false;
            ended.notify_all();
            child.wait()
        };
        let sent = (|| -> anyhow::Result<()> {
            let code = code_of(status?);
            conn.send(&PeerReply::Exit { code })?;
            if let Some(b) = before {
                let named = |path| RemoteOutput {
                    path,
                    digest: [0; 32],
                    executable: false,
                    size: 0,
                    within: None,
                };
                let changed = b.changed(root).into_iter().map(named).collect();
                conn.send(&PeerReply::Outputs(changed))?;
                // Until it has read them.
                while asks.recv().is_ok() {}
                return Ok(());
            }
            let found = if code == 0 {
                std::mem::take(&mut *lock(files))
            } else {
                Vec::new()
            };
            give_back(state, conn, found, &asks)
        })();
        if let Err(e) = &sent {
            let _ = conn.send(&PeerReply::Refuse(Refusal::Farm(format!("{e:#}"))));
        }
        // The reader's end too.
        if let Ok(s) = conn.stream() {
            crate::sys::net::end(&s);
        }
        sent
    })
}

#[cfg(unix)]
fn code_of(st: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    st.code().unwrap_or_else(|| 128 + st.signal().unwrap_or(1))
}

#[cfg(not(unix))]
fn code_of(st: std::process::ExitStatus) -> i32 {
    st.code().unwrap_or(1)
}

/// What is passed on for a line.
type ByLine<'a> = dyn Fn(&[u8]) -> Vec<u8> + 'a;

/// Write what is sent into the returned end to `to`, on a thread of its own that nothing waits
/// for: what a command left running may hold its input open and never read it.
fn feeder(to: Option<File>) -> io::Result<mpsc::SyncSender<Vec<u8>>> {
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(PIECES);
    std::thread::Builder::new()
        .name("mmrc-run-stdin".into())
        .spawn(move || {
            let Some(mut to) = to else { return };
            while let Ok(b) = rx.recv() {
                if to.write_all(&b).is_err() {
                    return;
                }
            }
        })?;
    Ok(tx)
}

/// What comes from `from`, read on a thread of its own that nothing waits for: what a command
/// left running may hold its output open and never write to it.
fn pump(from: Option<File>) -> io::Result<mpsc::Receiver<Vec<u8>>> {
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(PIECES);
    std::thread::Builder::new()
        .name("mmrc-run-output".into())
        .spawn(move || {
            let Some(mut from) = from else { return };
            let mut chunk = vec![0; 64 << 10];
            loop {
                match from.read(&mut chunk) {
                    Ok(0) => return,
                    Ok(n) => {
                        if tx.send(chunk[..n].to_vec()).is_err() {
                            return;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => return,
                }
            }
        })?;
    Ok(rx)
}

/// Give `b` to the command's `input` (closed by an empty one), waiting as long as it reads
/// none, unless it `ended`. False once the client is `gone`: a command that reads nothing keeps
/// what the client sent last, and so its end, from being read.
fn feed(
    input: &mut Option<mpsc::SyncSender<Vec<u8>>>,
    b: Vec<u8>,
    ended: &dyn Fn() -> bool,
    gone: &dyn Fn() -> bool,
) -> bool {
    if b.is_empty() {
        *input = None;
    }
    let Some(to) = input.as_ref() else {
        return true;
    };
    let (mut b, mut wait) = (b, Duration::from_millis(1));
    loop {
        b = match to.try_send(b) {
            Ok(()) => return true,
            Err(mpsc::TrySendError::Full(b)) => b,
            // It reads no more.
            Err(mpsc::TrySendError::Disconnected(_)) => break,
        };
        if gone() {
            return false;
        }
        if ended() {
            break;
        }
        std::thread::sleep(wait);
        wait = (wait * 2).min(Duration::from_millis(100));
    }
    *input = None;
    true
}

/// What a command prints, piece by piece. It ends with the command's output; or, where
/// something the command left running holds that open, `grace` after the command `exited` once
/// all it printed itself was read.
struct Printed<'a> {
    from: mpsc::Receiver<Vec<u8>>,
    exited: &'a OnceLock<Instant>,
    grace: Duration,
    /// Nothing waited to be read since it exited.
    all: bool,
    /// The bytes that came after the grace.
    past: usize,
}

impl Printed<'_> {
    fn next(&mut self) -> Option<Vec<u8>> {
        loop {
            let exited = self.exited.get();
            let over = exited.is_some_and(|t| t.elapsed() >= self.grace);
            if over && (self.all || self.past >= LEFT_MOST) {
                return None;
            }
            let look = match exited {
                Some(_) => Duration::from_millis(100),
                None => Duration::from_millis(500),
            };
            match self.from.recv_timeout(look) {
                Ok(b) => {
                    self.past += if over { b.len() } else { 0 };
                    return Some(b);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => self.all |= exited.is_some(),
                Err(mpsc::RecvTimeoutError::Disconnected) => return None,
            }
        }
    }
}

/// Pass on what comes `from` a command until its end, through `labels`: as it comes, or with
/// `by_line` what that makes of each whole line.
fn relay(
    mut from: Printed,
    mut labels: Relabel,
    by_line: Option<&ByLine>,
    send: impl Fn(Vec<u8>) -> io::Result<()>,
) {
    let mut whole = Vec::new();
    loop {
        let chunk = from.next().unwrap_or_default();
        let n = chunk.len();
        let mut show = Vec::new();
        match by_line {
            None => show = labels.push(&chunk),
            Some(line) => {
                whole.extend_from_slice(&chunk);
                while let Some(end) = whole.iter().position(|b| *b == b'\n') {
                    let rest = whole.split_off(end + 1);
                    let l = std::mem::replace(&mut whole, rest);
                    show.extend(labels.push(&line(&l)));
                }
                if n == 0 {
                    show.extend(labels.push(&whole));
                }
            }
        }
        if n == 0 {
            show.extend(labels.end());
        }
        // Read on when the client is gone: the command must not block before it is ended.
        if !show.is_empty() {
            let _ = send(show);
        }
        if n == 0 {
            return;
        }
    }
}

/// Tell the client the files `found` and send those it asks for.
fn give_back(
    state: &State,
    conn: &PeerConn,
    found: Vec<(PathBuf, String)>,
    asks: &mpsc::Receiver<PeerMsg>,
) -> anyhow::Result<()> {
    let mut files = Vec::new();
    for (at, place) in found {
        files_at(&at, &place, &mut files);
    }
    let mut from = HashMap::new();
    let mut outputs = Vec::new();
    for (at, path) in files {
        let digest = state.hc.hash_file(&at)?;
        outputs.push(RemoteOutput {
            path,
            digest,
            executable: crate::sys::fs::is_executable(&at),
            size: std::fs::metadata(&at)?.len(),
            within: None,
        });
        from.insert(digest, at);
    }
    conn.send(&PeerReply::Outputs(outputs))?;
    loop {
        let m = match asks.recv_timeout(state.opts.remote_silence) {
            Ok(m) => m,
            // It hashes the files it has from before, however long that takes.
            Err(mpsc::RecvTimeoutError::Timeout) if !conn.dead() => continue,
            Err(_) => return Ok(()),
        };
        let PeerMsg::Pull { list, wire } = m else {
            continue;
        };
        let level = |_| wire.level.clamp(0, xfer::LEVEL_MAX);
        let enc = Encoding {
            level: &level,
            threads: crate::remote::server::send_threads(state, wire.threads),
            bases: None,
        };
        let mut open = |i: usize| match from.get(&list[i].0) {
            Some(p) => Ok(Some(Box::new(File::open(p)?) as Box<dyn Read>)),
            None => Ok(None),
        };
        xfer::send(&list, &mut open, true, &enc, &mut |f| {
            conn.send(&PeerReply::of_frame(f))
        })
        .map_err(io::Error::from)?;
        conn.progress();
    }
}

// ---- The machine it was typed on ----

/// A command to run on another machine, as `mmrc` asks its daemon.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRequest {
    /// The machine's name.
    pub to: String,
    /// The command. Its files have no digest yet.
    pub spec: RunSpec,
    /// Where each of its files is, in order.
    pub sources: Vec<PathBuf>,
    /// Where the files it builds go.
    pub target_dir: PathBuf,
}

/// How a command that ran elsewhere, or was to, came out.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunEnd {
    /// It ran and exited so.
    Exit(i32),
    /// The machine didn't start it: why.
    NotStarted(String),
    /// It started, and the machine was lost: why.
    Lost(String),
    /// It ran, changed these files of the checkout there ([`Back::Changed`]), and exited so.
    Wrote(Vec<String>, i32),
    /// It was not sent: the drive of the storage here hangs, and with it most likely what reads
    /// the checkout. How long it has not answered.
    Unread(String),
}

/// How often the files of a command are read as one of them changes or goes while they are sent,
/// before the command is left where it was typed.
const LISTS: usize = 5;

/// How often a command that has not started yet looks whether the storage's drive still answers.
const LOOK: Duration = Duration::from_millis(500);

/// Run `r` on its machine, passing on to `conn` what it prints and from it what it reads. While
/// it has not started there, a drive here that hangs ends the wait for it, though not the read
/// that hangs with the drive.
pub(crate) fn ask(
    state: &State,
    conn: crate::daemon::conn::Conn,
    r: RunRequest,
) -> anyhow::Result<()> {
    let copy = r.spec.roots.first().map_or("", |(c, _)| c);
    let _runs = (r.spec.back == Back::Changed).then(|| state.offloaded.begin(&r.to, copy));
    if let Some(why) = state.stores.drive_hangs() {
        conn.send_final(&crate::protocol::ServerMsg::RunEnd(RunEnd::Unread(why)))?;
        return Ok(());
    }
    let given_up = AtomicBool::new(false);
    let (starting, over) = mpsc::channel::<()>();
    std::thread::scope(|sc| {
        let (conn, given_up) = (&conn, &given_up);
        sc.spawn(move || {
            while let Err(mpsc::RecvTimeoutError::Timeout) = over.recv_timeout(LOOK) {
                if let Some(why) = state.stores.drive_hangs() {
                    given_up.store(true, Ordering::Relaxed);
                    let end = crate::protocol::ServerMsg::RunEnd(RunEnd::Unread(why));
                    let _ = conn.send_final(&end);
                    conn.shutdown_read();
                    return;
                }
            }
        });
        ask_there(state, conn, r, starting, given_up)
    })
}

/// [`ask`], which waits for it no more once it `given_up`; `starting` is dropped as the command
/// starts.
fn ask_there(
    state: &State,
    conn: &crate::daemon::conn::Conn,
    mut r: RunRequest,
    starting: mpsc::Sender<()>,
    given_up: &AtomicBool,
) -> anyhow::Result<()> {
    use crate::protocol::{ClientMsg, ServerMsg};
    let mut starting = Some(starting);
    conn.set_beating(true);
    // However long the command says nothing: a peer that is gone shows in its silence.
    conn.waiting(true);
    let not = |why: String| -> anyhow::Result<()> {
        conn.send_final(&ServerMsg::RunEnd(RunEnd::NotStarted(why)))?;
        Ok(())
    };
    let to = r.to.clone();
    let Some(peer) = (state.peers.sessions().into_iter()).find(|h| h.host() == to) else {
        return not(format!("{to} is not connected"));
    };
    state.opts.hooks.fire(HookPoint::BeforeRunRead);
    let read = digest_all(state, &mut r);
    if given_up.load(Ordering::Relaxed) {
        return Ok(());
    }
    if let Err(e) = read {
        return not(e);
    }
    let mut s = match peer.open_run() {
        Ok(s) => s,
        Err(e) => return not(format!("{to}: {e}")),
    };
    state.opts.hooks.fire(HookPoint::BeforeRunSend);
    let mut sources = by_digest(&r);
    let store = state.stores.store_at(&state.opts.store_root)?;
    // The session its stdin goes to; none once the `mmrc` that asked is gone.
    let there = Mutex::new(Some(s.try_clone()?));
    let mut reader = conn.reader()?;
    // An `mmrc` may take the output slowly (a pager holds it): the command waits, as it would
    // here. One that is gone closes its end.
    conn.patient()?;
    let silence = peer.silence();
    // Its stdin goes from another thread, and never inside another frame.
    let sending = Mutex::new(());
    std::thread::scope(|sc| {
        let (sending, there) = (&sending, &there);
        sc.spawn(move || {
            while let Ok(ClientMsg::Stdin(b)) = crate::protocol::read_frame(&mut reader) {
                let _g = lock(sending);
                // Its stdin comes once it started: this is the last session by then.
                let mut there = lock(there);
                let Some(to_stdin) = there.as_mut() else {
                    break;
                };
                // The command reads its stdin when it gets to it.
                let patient = to_stdin.patient();
                if (patient.and_then(|()| to_stdin.send(&PeerMsg::Stdin(b)))).is_err() {
                    break;
                }
            }
            // The end of the `mmrc` that asked ends the command there.
            if let Some(s) = lock(there).take() {
                s.shutdown();
            }
        });
        let (mut started, mut exit) = (false, None);
        let mut wrote = Vec::new();
        let copy = (r.spec.roots.first()).map_or(String::new(), |(c, _)| c.clone());
        let mut lists = 1;
        let res = (|| -> io::Result<()> {
            s.send(&PeerMsg::Run(r.spec.clone()))?;
            loop {
                match s.recv(silence)? {
                    // Its stdin may wait there to be read, and its end behind it.
                    PeerReply::Heartbeat if conn.dead() => {
                        return Err(io::Error::from(io::ErrorKind::BrokenPipe));
                    }
                    PeerReply::Heartbeat => {}
                    PeerReply::Need(list) => {
                        let sizes = list.iter().filter_map(|(d, _)| sources.get(d));
                        let bytes: u64 = sizes.map(|(_, n)| n).sum();
                        if bytes > SAY_BYTES {
                            let (n, mb) = (list.len(), bytes / 1_000_000);
                            let l =
                                format!("mmrc: sending {to} the {n} files it lacks ({mb} MB)\n");
                            conn.send(&ServerMsg::Stderr(l.into_bytes()))?;
                        }
                        let why = match send_files(&peer, &mut s, &list, &sources) {
                            Ok(()) => continue,
                            Err(Unsent::Other(e)) => return Err(e),
                            Err(Unsent::Moved(why)) => why,
                        };
                        if lists == LISTS {
                            let why = format!("{why} each time its files were sent");
                            return Err(io::Error::other(why));
                        }
                        lists += 1;
                        tracing::info!("{why} as it went to {to}: the files are read again");
                        s.shutdown();
                        digest_all(state, &mut r).map_err(io::Error::other)?;
                        state.opts.hooks.fire(HookPoint::BeforeRunSend);
                        sources = by_digest(&r);
                        let next = peer.open_run().map_err(io::Error::other)?;
                        match &mut *lock(there) {
                            Some(t) => *t = next.try_clone()?,
                            None => return Err(io::Error::from(io::ErrorKind::BrokenPipe)),
                        }
                        s = next;
                        s.send(&PeerMsg::Run(r.spec.clone()))?;
                    }
                    PeerReply::Ready { .. } => {
                        drop(starting.take());
                        if given_up.load(Ordering::Relaxed) {
                            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
                        }
                        started = true;
                        conn.send(&ServerMsg::Remote { host: to.clone() })?;
                    }
                    PeerReply::Stdout(b) => conn.send(&ServerMsg::Stdout(b))?,
                    PeerReply::Stderr(b) => conn.send(&ServerMsg::Stderr(b))?,
                    PeerReply::Exit { code } => exit = Some(exit_code(code)),
                    PeerReply::Outputs(list) if r.spec.back == Back::Changed => {
                        let inside = |p: &str| match p.strip_prefix(copy.as_str()) {
                            Some(rest) => rest.trim_start_matches('/').to_string(),
                            None => p.to_string(),
                        };
                        wrote.extend(list.iter().map(|o| inside(&o.path)));
                        let _g = lock(sending);
                        let _ = s.send(&PeerMsg::Done);
                        return Ok(());
                    }
                    PeerReply::Outputs(list) => {
                        let wire = peer.wire(s.at(), 1);
                        let _g = lock(sending);
                        for l in take_back(state, &mut s, &store, &r, list, wire, silence)? {
                            conn.send(&ServerMsg::Stderr(l.into_bytes()))?;
                        }
                        let _ = s.send(&PeerMsg::Done);
                        return Ok(());
                    }
                    PeerReply::Refuse(why) => return Err(io::Error::other(why.to_string())),
                    other => return Err(io::Error::other(format!("unexpected {other:?}"))),
                }
            }
        })();
        let end = match (exit, res) {
            (Some(code), Ok(())) if !wrote.is_empty() => RunEnd::Wrote(wrote, code),
            (Some(code), Ok(())) => RunEnd::Exit(code),
            // It failed there: there is nothing to bring back.
            (Some(code), Err(_)) if code != 0 => RunEnd::Exit(code),
            (_, Err(e)) if started => RunEnd::Lost(format!("{to}: {e}")),
            (_, Err(e)) => RunEnd::NotStarted(e.to_string()),
            (None, Ok(())) => RunEnd::Lost(format!("{to} gave no exit code")),
        };
        let _ = conn.send_final(&ServerMsg::RunEnd(end));
        s.shutdown();
        // The reader's end too.
        conn.shutdown_read();
    });
    Ok(())
}

/// `code`, as a process of this system can exit with it: Unix keeps its low byte, and one of
/// Windows that failed may have none (`0xC0000100`), which would read as success.
fn exit_code(code: i32) -> i32 {
    match cfg!(unix) && code != 0 && code & 0xff == 0 {
        true => 1,
        false => code,
    }
}

/// Where the content of each file of `r` is, and its length.
fn by_digest(r: &RunRequest) -> HashMap<Digest, (PathBuf, u64)> {
    (r.spec.files.iter().zip(&r.sources))
        .filter(|(f, _)| matches!(f.what, What::File { .. }))
        .map(|(f, p)| (f.digest, (p.clone(), f.size)))
        .collect()
}

/// Hash the files of `r`, several at once: the first time a checkout goes none is known. One that
/// is gone since it was listed (what an editor or a test writes for a moment) goes from `r` too.
fn digest_all(state: &State, r: &mut RunRequest) -> Result<(), String> {
    if r.spec.files.len() != r.sources.len() {
        return Err("a file without its place".into());
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let done = Mutex::new(Ok(Vec::with_capacity(r.sources.len())));
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    let (files, sources) = (&r.spec.files, &r.sources);
    let work = || {
        loop {
            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let Some(p) = sources.get(i) else { return };
            if !matches!(files[i].what, What::File { .. }) {
                continue;
            }
            let got = (state.hc.hash_file(p)).and_then(|d| Ok((d, std::fs::metadata(p)?.len())));
            let mut g = lock(&done);
            match (got, &mut *g) {
                (Ok((d, n)), Ok(all)) => all.push((i, Some((d, n)))),
                (Err(e), Ok(all)) if e.kind() == io::ErrorKind::NotFound => all.push((i, None)),
                (Err(e), all) => *all = Err(format!("{}: {e}", p.display())),
                (Ok(_), Err(_)) => return,
            }
        }
    };
    std::thread::scope(|s| {
        for _ in 0..threads.min(8) {
            s.spawn(work);
        }
    });
    let mut gone = Vec::new();
    for (i, is) in done.into_inner().unwrap_or_else(|p| p.into_inner())? {
        match is {
            Some((d, size)) => {
                r.spec.files[i].digest = d;
                r.spec.files[i].size = size;
            }
            None => gone.push(i),
        }
    }
    gone.sort_unstable();
    for i in gone.into_iter().rev() {
        r.spec.files.swap_remove(i);
        r.sources.swap_remove(i);
    }
    Ok(())
}

/// Why files did not go.
enum Unsent {
    /// One of them is not what it was as they were listed: which, and what became of it.
    Moved(String),
    Other(io::Error),
}

/// Send the machine the files it lacks, each read again and checked: one saved meanwhile is an
/// error, not a mix of two versions.
fn send_files(
    peer: &crate::remote::peers::PeerHandle,
    s: &mut crate::remote::transport::Session,
    list: &[(Digest, u64)],
    sources: &HashMap<Digest, (PathBuf, u64)>,
) -> Result<(), Unsent> {
    let p = peer.policy(s.at(), 1, peer.spare());
    let level = |profile| xfer::choose_level_here(&p, profile);
    let enc = Encoding {
        level: &level,
        threads: 2,
        bases: None,
    };
    let mut open = |i: usize| match sources.get(&list[i].0) {
        Some((p, _)) => Ok(Some(Box::new(File::open(p)?) as Box<dyn Read>)),
        None => Err(io::Error::other("it asked for a file it was not told of")),
    };
    let sent = xfer::send(
        list,
        &mut open,
        true,
        &enc,
        &mut |f| match PeerMsg::of_frame(f) {
            Some(m) => s.send(&m),
            None => Err(io::Error::other("a file went missing")),
        },
    );
    let at = |d: &Digest| match sources.get(d) {
        Some((p, _)) => p.display().to_string(),
        None => format!("file {}", hex(d)),
    };
    match sent {
        Ok(_) => Ok(()),
        Err(xfer::SendError::Changed(d)) => Err(Unsent::Moved(format!("{} changed", at(&d)))),
        Err(xfer::SendError::Read(d, e)) if e.kind() == io::ErrorKind::NotFound => {
            Err(Unsent::Moved(format!("{} is gone", at(&d))))
        }
        Err(xfer::SendError::Read(d, e)) => {
            let why = format!("{}: {e}", at(&d));
            Err(Unsent::Other(io::Error::new(e.kind(), why)))
        }
        Err(e) => Err(Unsent::Other(e.into())),
    }
}

/// How much may come back to a drive of `volume` bytes with `free` bytes free: what leaves it
/// as much as mmrc keeps free, or a quarter of what is.
fn room_for(free: u64, volume: u64) -> u64 {
    let kept = volume / 100 * crate::daemon::budget::LOW_PERCENT;
    free.saturating_sub(kept).max(free / 4)
}

/// Whether `path`, in the target dir, is a test program.
fn is_test(path: &str) -> bool {
    path.split('/').nth(1) == Some("deps")
}

/// Take the test programs out of `put` where all of it is more than `room`: how many, and
/// their bytes. `cargo build --all-targets` of a large workspace makes hundreds.
fn leave_tests(put: &mut Vec<(PathBuf, RemoteOutput)>, room: u64) -> (usize, u64) {
    if put.iter().map(|(_, o)| o.size).sum::<u64>() <= room {
        return (0, 0);
    }
    let (n, all) = (put.len(), std::mem::take(put));
    let mut bytes = 0;
    put.extend(all.into_iter().filter(|(_, o)| {
        let test = is_test(&o.path);
        bytes += if test { o.size } else { 0 };
        !test
    }));
    (n - put.len(), bytes)
}

/// Put the files of `list` that differ from those here in the target dir. Returns a line for
/// each test binary, as cargo prints it.
fn take_back(
    state: &State,
    s: &mut crate::remote::transport::Session,
    store: &Store,
    r: &RunRequest,
    list: Vec<RemoteOutput>,
    wire: Wire,
    silence: Duration,
) -> io::Result<Vec<String>> {
    let base = r.target_dir.join(&r.spec.target);
    let mut lines = Vec::new();
    let mut put = Vec::new();
    for o in list {
        if !crate::away::stays_inside(&o.path) {
            let why = format!("{:?} is no place for a file", o.path);
            return Err(io::Error::other(why));
        }
        let at = base.join(&o.path);
        if is_test(&o.path) && r.spec.back == (Back::Built { json: false }) {
            lines.push(format!("  Executable {}\n", at.display()));
        }
        if !state.hc.hash_file(&at).is_ok_and(|d| d == o.digest) {
            put.push((at, o));
        }
    }
    let room = (crate::store::free_bytes(store.root()))
        .zip(crate::store::volume_bytes(store.root()))
        .map_or(u64::MAX, |(free, volume)| room_for(free, volume));
    let (n, bytes) = leave_tests(&mut put, room);
    if n > 0 {
        lines.clear();
        lines.push(format!(
            "mmrc: {n} test programs ({:.1} GB) stay on {}: this drive is nearly full\n",
            bytes as f64 / 1e9,
            r.to
        ));
    }
    // A part at a time: all of them may be more than the store holds.
    for part in parts(put, store.cap_bytes() / 4) {
        let digests: Vec<Digest> = part.iter().map(|(_, o)| o.digest).collect();
        let _pending = store.pending(&digests);
        let mut seen = HashSet::new();
        let pull: Vec<(Digest, u64)> = (part.iter())
            .filter(|(_, o)| !store.has_blob_sized(&o.digest, o.size) && seen.insert(o.digest))
            .map(|(_, o)| (o.digest, o.size))
            .collect();
        if !pull.is_empty() {
            crate::remote::transport::pull_asked(s, &pull, store, silence, wire)
                .map_err(|e| io::Error::other(e.to_string()))?;
        }
        for (at, o) in part {
            if let Some(d) = at.parent() {
                std::fs::create_dir_all(d)?;
            }
            store.restore_blob(&o.digest, &at, o.executable)?;
        }
    }
    Ok(lines)
}

/// `put` in order, in parts of at most `most` bytes each; a file larger than that is one alone.
fn parts(put: Vec<(PathBuf, RemoteOutput)>, most: u64) -> Vec<Vec<(PathBuf, RemoteOutput)>> {
    let mut out: Vec<Vec<_>> = Vec::new();
    let mut sum = 0u64;
    for f in put {
        sum = sum.saturating_add(f.1.size);
        match out.last_mut() {
            Some(part) if sum <= most => part.push(f),
            _ => {
                sum = f.1.size;
                out.push(vec![f]);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_in_output_are_the_clients_however_it_comes() {
        let roots = [
            ("u/x/app".to_string(), "/u/x/app".to_string()),
            ("u/x/lib".to_string(), "/u/x/lib".to_string()),
        ];
        let text = b"Compiling app (/m/away/t/u/x/app)\n --> /m/away/t/u/x/lib/src/a.rs:1 / 2\n/m/away/t/u/x/apps";
        let want = b"Compiling app (/u/x/app)\n --> /u/x/lib/src/a.rs:1 / 2\n/m/away/t/u/x/apps";
        for size in [1, 2, 7, 1000] {
            let mut r = Relabel::new(Path::new("/m/away/t"), &roots);
            let mut out = Vec::new();
            for piece in text.chunks(size) {
                out.extend(r.push(piece));
            }
            out.extend(r.end());
            assert_eq!(
                String::from_utf8_lossy(&out),
                String::from_utf8_lossy(want),
                "{size}"
            );
        }
        // Nothing waits that is no path.
        let mut r = Relabel::new(Path::new("/m/away/t"), &roots);
        assert_eq!(r.push(b"name? "), b"name? ");
    }

    /// `nightly` of another day is another toolchain; one that says no commit passes.
    #[test]
    fn a_toolchain_of_the_same_name_is_told_apart() {
        let same = |theirs, ours| same_commit("b", "nightly", theirs, ours);
        assert_eq!(same("0a1b2c3d4e5f", "0a1b2c3d4e5f"), Ok(()));
        assert_eq!(same("", "0a1b2c3d4e5f"), Ok(()));
        assert_eq!(same("0a1b2c3d4e5f", "unknown"), Ok(()));
        let why = same("0a1b2c3d4e5f", "ffff2c3d4e5f").unwrap_err();
        assert!(why.contains("0a1b2c3d4, here ffff2c3d4"), "{why}");
    }

    /// A path of a Windows client goes into a line of JSON as JSON writes it, and into any
    /// other line as it is.
    #[test]
    fn paths_in_json_stay_json() {
        let theirs = r"C:\x\app";
        let roots = [("C/x/app".to_string(), theirs.to_string())];
        let mut r = Relabel::new(Path::new("/m/t"), &roots);
        let mut out = r.push(b"{\"file\":\"/m/t/C/x/app/a.rs\"}\nat /m/t/C/x/app/a.rs\n");
        out.extend(r.end());
        let out = String::from_utf8(out).unwrap();
        let (json, text) = out.split_once('\n').unwrap();
        let v: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(v["file"], format!("{theirs}/a.rs"));
        assert_eq!(text, format!("at {theirs}/a.rs\n"));

        // Also a name JSON must escape, on either side.
        let theirs = "/w/a\"b\tc";
        let roots = [("w/a\"b\tc".to_string(), theirs.to_string())];
        let mut r = Relabel::new(Path::new("/m/t"), &roots);
        let line = serde_json::json!({ "file": "/m/t/w/a\"b\tc/a.rs" }).to_string();
        let mut out = r.push(line.as_bytes());
        out.extend(r.end());
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["file"], format!("{theirs}/a.rs"));
    }

    /// A program names its directory as the system does, without the links that lead to it.
    #[cfg(unix)]
    #[test]
    fn paths_without_links_are_the_clients_too() {
        let td = tempfile::tempdir().unwrap();
        let real = td.path().canonicalize().unwrap().join("real");
        std::fs::create_dir_all(real.join("t")).unwrap();
        std::os::unix::fs::symlink(&real, td.path().join("link")).unwrap();
        let root = td.path().join("link/t");
        let mut r = Relabel::new(&root, &[("u/app".into(), "/u/app".into())]);
        let text = format!("{0}/u/app {1}/t/u/app.", root.display(), real.display());
        let mut out = r.push(text.as_bytes());
        out.extend(r.end());
        let want = format!("/u/app {}/t/u/app.", real.display());
        assert_eq!(String::from_utf8(out).unwrap(), want, "not `app.`");
        let mut out = r.push(format!("{}/t/u/app/a", real.display()).as_bytes());
        out.extend(r.end());
        assert_eq!(String::from_utf8(out).unwrap(), "/u/app/a");
    }

    /// A command that reads none of its stdin does not keep the client's end from being seen;
    /// one that ended, or closed its stdin, takes the rest as read.
    #[test]
    fn stdin_nobody_reads_holds_nothing_up() {
        let full = || {
            let (tx, rx) = mpsc::sync_channel(1);
            tx.send(vec![1]).unwrap();
            (Some(tx), rx)
        };
        let (mut input, _unread) = full();
        assert!(!feed(&mut input, vec![2], &|| false, &|| true), "gone");
        assert!(feed(&mut input, vec![2], &|| true, &|| false), "ended");
        assert!(input.is_none());
        let (mut input, rx) = full();
        drop(rx);
        assert!(feed(&mut input, vec![2], &|| false, &|| false));
        assert!(input.is_none(), "closed");
        let (mut input, rx) = full();
        assert!(feed(&mut input, Vec::new(), &|| false, &|| false));
        assert_eq!(rx.iter().count(), 1, "its end comes after the rest");
    }

    /// The output of a command ends some time after it exited, though something it left
    /// running holds it open or goes on printing; what it printed itself is all passed on.
    #[test]
    fn output_held_open_ends_after_the_exit() {
        let exited = OnceLock::new();
        let printed = |from, grace| Printed {
            from,
            exited: &exited,
            grace,
            all: false,
            past: 0,
        };
        let (tx, rx) = mpsc::sync_channel(2);
        tx.send(b"a".to_vec()).unwrap();
        tx.send(b"b".to_vec()).unwrap();
        exited.set(Instant::now()).unwrap();
        let mut held = printed(rx, Duration::ZERO);
        assert_eq!(held.next().as_deref(), Some(&b"a"[..]));
        assert_eq!(held.next().as_deref(), Some(&b"b"[..]));
        assert_eq!(held.next(), None);
        drop(tx);
        let (tx, rx) = mpsc::sync_channel(2);
        let chatty = std::thread::spawn(move || while tx.send(vec![0; 64 << 10]).is_ok() {});
        let mut held = printed(rx, Duration::ZERO);
        let mut got = 0;
        while let Some(b) = held.next() {
            got += b.len();
        }
        assert!(got > 0 && got <= LEFT_MOST, "{got}");
        drop(held);
        chatty.join().unwrap();
    }

    /// What failed on Windows does not read as success here.
    #[test]
    fn exit_codes_of_other_systems_stay_failures() {
        assert_eq!(exit_code(0), 0);
        assert_eq!(exit_code(101), 101);
        assert_eq!(exit_code(0xC000_0005_u32 as i32), 0xC000_0005_u32 as i32);
        let none = 0xC000_0100_u32 as i32;
        assert_eq!(exit_code(none), if cfg!(unix) { 1 } else { none });
    }

    #[test]
    fn the_files_a_build_leaves_are_named() {
        let t = "x86_64-unknown-linux-gnu";
        let line = |files: &[&str], exe: Option<&str>, test: bool| {
            serde_json::json!({
                "reason": "compiler-artifact",
                "filenames": files,
                "executable": exe,
                "profile": { "test": test },
            })
            .to_string()
        };
        let places = |l: String| -> Vec<String> {
            built(l.as_bytes(), t).into_iter().map(|(_, p)| p).collect()
        };
        let at = |p: &str| format!("/p/slot-0/{t}/{p}");
        let app = at("debug/app");
        assert_eq!(places(line(&[&app], Some(&app), false)), ["debug/app"]);
        let example = at("release/examples/e");
        assert_eq!(
            places(line(&[&example], Some(&example), false)),
            ["release/examples/e"]
        );
        assert!(places(line(&[&at("debug/deps/libx-1.rlib")], None, false)).is_empty());
        let test = at("debug/build/x/1/out/x-1");
        assert_eq!(
            places(line(&[&test], Some(&test), true)),
            ["debug/deps/x-1"]
        );
        // A build script or proc macro is the host's.
        assert!(places(line(&["/p/slot-0/debug/libm.so"], None, false)).is_empty());
        assert!(built(b"not json", t).is_empty());
    }

    #[test]
    fn test_programs_stay_there_when_the_drive_is_full() {
        const GB: u64 = 1 << 30;
        assert_eq!(room_for(300 * GB, 1000 * GB), 200 * GB);
        assert_eq!(room_for(40 * GB, 1000 * GB), 10 * GB);
        let of = |path: &str, size: u64| {
            let o = RemoteOutput {
                path: path.into(),
                digest: [0; 32],
                size,
                executable: true,
                within: None,
            };
            (PathBuf::from(path), o)
        };
        let all = || {
            vec![
                of("debug/app", 5),
                of("debug/deps/a-1", 60),
                of("debug/deps/b-2", 50),
            ]
        };
        let mut put = all();
        assert_eq!(leave_tests(&mut put, 115), (0, 0));
        assert_eq!(put.len(), 3);
        assert_eq!(leave_tests(&mut put, 114), (2, 110));
        assert_eq!(put.len(), 1);

        // What comes back does so in parts the store has room for.
        let sizes = |most: u64| -> Vec<Vec<u64>> {
            let parts = parts(all(), most);
            (parts
                .iter()
                .map(|p| p.iter().map(|(_, o)| o.size).collect()))
            .collect()
        };
        assert_eq!(sizes(115), [vec![5, 60, 50]]);
        assert_eq!(sizes(65), [vec![5, 60], vec![50]]);
        assert_eq!(sizes(20), [[5], [60], [50]]);
        assert!(parts(Vec::new(), 20).is_empty());
    }

    #[test]
    fn a_toolchain_goes_by_another_name() {
        let td = tempfile::tempdir().unwrap();
        let commit = "a".repeat(40);
        let has = |name: &str, commit: &str, components: &str| {
            let sysroot = td.path().join(name);
            std::fs::create_dir_all(sysroot.join("lib/rustlib")).unwrap();
            std::fs::write(sysroot.join("lib/rustlib/components"), components).unwrap();
            Installed {
                name: name.into(),
                commit: commit.into(),
                sysroot,
            }
        };
        let have = [
            has("nightly", &"b".repeat(40), "rustc\nclippy-preview\n"),
            has("bare", &commit, "rustc\n"),
            has("stable", &commit, "rustc\nclippy-preview\n"),
        ];
        let clippy = ["clippy-preview".to_string()];
        let of = |commit: &str, c: Option<&[String]>| {
            same_by_another_name(&have, commit, c).map(|t| t.name.as_str())
        };
        assert_eq!(of(&commit, Some(&clippy)), Some("stable"));
        assert_eq!(of(&commit, None), Some("bare"));
        assert_eq!(of(&"c".repeat(40), None), None);
        assert_eq!(of("", None), None, "no commit says nothing");
    }

    #[test]
    fn a_copy_is_changed_only_where_it_differs() {
        let td = tempfile::tempdir().unwrap();
        let store = Store::open(&td.path().join("store"), 1 << 30).unwrap();
        let file = |path: &str, text: &str, executable| {
            let p = td.path().join("src");
            std::fs::write(&p, text).unwrap();
            RunFile {
                path: path.into(),
                what: What::File { executable },
                digest: store.put_blob(&p).unwrap(),
                size: text.len() as u64,
            }
        };
        let base = td.path().join("trees/x");
        let sync = |files: &[RunFile]| {
            let wants = files.iter().map(|f| (f.path.clone(), f)).collect();
            let (tree, alone) = free_tree(&base, &wants).unwrap().unwrap();
            assert!(alone);
            lay(&tree, &wants, &store).unwrap();
            assert!(same(&tree.had().unwrap(), &wants));
            tree
        };
        let a = file("c/a.rs", "a", false);
        let b = file("c/d/b.rs", "b", false);
        let tree = sync(&[a.clone(), b.clone()]);
        let root = tree.files();
        drop(tree);
        let old = SystemTime::now() - Duration::from_secs(1000);
        let age = |p: &str| {
            let f = File::options().write(true).open(root.join(p)).unwrap();
            f.set_modified(old).unwrap();
        };
        let time = |p: &str| std::fs::metadata(root.join(p)).unwrap().modified().unwrap();
        // A file a command changed (its time says so) is written again, the other is left.
        let first = time("c/a.rs");
        age("c/d/b.rs");
        std::fs::write(root.join("c/new"), "made by a test").unwrap();
        drop(sync(&[a.clone(), b.clone()]));
        assert_eq!(time("c/a.rs"), first);
        assert_ne!(time("c/d/b.rs"), old);
        assert!(root.join("c/new").exists());
        // Gone here, gone there, with its folder; a file where a folder was.
        let folder = file("c/d", "now a file", true);
        drop(sync(&[a.clone(), folder]));
        assert_eq!(
            std::fs::read_to_string(root.join("c/d")).unwrap(),
            "now a file"
        );
        assert_eq!(time("c/a.rs"), first);
        // In use with these files: shared. With others: another copy.
        let tree = sync(std::slice::from_ref(&a));
        assert!(crate::pool::flock(&tree.lock, crate::sys::LOCK_SH));
        let wants = BTreeMap::from([(a.path.clone(), &a)]);
        let (shared, alone) = free_tree(&base, &wants).unwrap().unwrap();
        assert!(!alone && shared.dir == tree.dir);
        let wants = BTreeMap::from([(b.path.clone(), &b)]);
        let (other, alone) = free_tree(&base, &wants).unwrap().unwrap();
        assert!(alone && other.dir != tree.dir);
        // One that is mostly something else is left as it is while there are others.
        drop(other);
        let wants = ["x", "y", "z"].map(|p| (p.to_string(), &b)).into();
        let (new, alone) = free_tree(&base, &wants).unwrap().unwrap();
        lay(&new, &wants, &store).unwrap();
        let first = new.dir.clone();
        drop(new);
        let wants = BTreeMap::from([(b.path.clone(), &b)]);
        let (other, alone_too) = free_tree(&base, &wants).unwrap().unwrap();
        assert!(alone && alone_too && other.dir != first && other.dir != tree.dir);
        // Unused for long, it goes; one in use stays.
        for t in [&tree, &other] {
            let used = File::create(t.dir.join("used")).unwrap();
            used.set_modified(old).unwrap();
        }
        let other_dir = other.dir.clone();
        drop(other);
        assert_eq!(prune(&td.path().join("trees"), Duration::from_secs(10)), 1);
        assert!(!other_dir.exists() && tree.dir.exists());
        // One whose files never came whole was used by none: as old as its lock.
        let cut = td.path().join("trees/y/0");
        std::fs::create_dir_all(cut.join("t")).unwrap();
        let lock = File::create(cut.join("lock")).unwrap();
        lock.set_modified(old).unwrap();
        drop(lock);
        assert_eq!(prune(&td.path().join("trees"), Duration::from_secs(10)), 1);
        assert!(!cut.exists());
    }

    /// Names that differ only in case are one on some disks: refused, unless it makes no
    /// difference.
    #[test]
    fn names_that_differ_in_case_are_found() {
        let file = |path: &str, n: u8| RunFile {
            path: path.into(),
            what: What::File { executable: false },
            digest: [n; 32],
            size: 1,
        };
        let left = |files: &[RunFile]| {
            let mut wants = files.iter().map(|f| (f.path.clone(), f)).collect();
            fold_case(&mut wants).ok().map(|()| wants.len())
        };
        assert_eq!(left(&[file("u/a.rs", 1), file("u/A.rs", 2)]), None);
        let alike = [file("u/a.rs", 1), file("u/A.rs", 1)];
        assert_eq!(left(&alike), Some(1));
        let one_folder = [file("u/s/a.rs", 1), file("u/S/b.rs", 2)];
        assert_eq!(left(&one_folder), Some(2));
        assert_eq!(left(&[file("u/s", 1), file("u/S/b.rs", 2)]), None);
        assert_eq!(left(&[file("u/s", 1), file("u/sa/b.rs", 2)]), Some(2));
        let td = tempfile::tempdir().unwrap();
        let trees = trees_dir(td.path());
        std::fs::create_dir(&trees).unwrap();
        std::fs::write(td.path().join("x"), "").unwrap();
        assert_eq!(ignores_case(&trees), td.path().join("X").exists());
    }

    #[test]
    fn paths_out_of_the_copy_are_refused() {
        let spec = |path: &str, what| RunSpec {
            roots: vec![("u/app".into(), "/u/app".into())],
            files: vec![RunFile {
                path: path.into(),
                what,
                digest: [0; 32],
                size: 0,
            }],
            cwd: "u/app".into(),
            args: vec![],
            env: vec![],
            toolchain: None,
            commit: String::new(),
            target: "t".into(),
            target_dir: "/p/target".into(),
            back: Back::Nothing,
        };
        let file = What::File { executable: false };
        assert!(wanted(&spec("u/app/a", file.clone())).is_ok());
        assert!(wanted(&spec("u/../../a", file)).is_err());
        assert!(wanted(&spec("u/app/l", What::Link("../../../x".into()))).is_err());
    }
}
