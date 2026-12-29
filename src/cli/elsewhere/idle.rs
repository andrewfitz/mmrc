//! `cargo check`, `clippy` and tests for this machine's own platform, run on an idle machine of
//! the farm while compiles wait for a slot here ([`crate::offload`]).
//!
//! What it shows is what the command does here: one that fails there runs here too, unless it
//! is an error of the compiler and such errors were the same on both before; one that changes
//! files of the checkout runs here, and stays here from then on.

use super::*;
use crate::choices::{Choice, Choices};
use crate::offload::{Kind, Known, Mode, Notes, Outcome, There, Wish};
use crate::remote::proto::Back;

/// How long the daemon may take to say where: it only looks at what it knows.
const ASK: Duration = Duration::from_secs(2);

/// A checkout of more files than this stays here,
const MOST_FILES: usize = 50_000;

/// and one of more bytes.
const MOST_BYTES: u64 = 1 << 30;

/// Options of a command whose result is a file or a list for this machine.
const STAY: &[&str] = &[
    "--help",
    "-h",
    "--fix",
    "--no-run",
    "--timings",
    "--build-plan",
    "--unit-graph",
    "--artifact-dir",
    "--out-dir",
    "--message-format",
    "--archive-file",
    "--binaries-metadata",
    "--cargo-metadata",
    "--workspace-remap",
    "--debugger",
    "--tracer",
];

/// Whether a command with cargo's arguments `own` has a result for this machine ([`STAY`]).
pub(super) fn stays_here(own: &[OsString]) -> bool {
    let is = |a: &OsString, n: &str| {
        let rest = a.to_str().and_then(|a| a.strip_prefix(n));
        rest.is_some_and(|r| r.is_empty() || r.starts_with('='))
    };
    own.iter().any(|a| STAY.iter().any(|n| is(a, n)))
}

/// What a test run is told that is for this machine's files.
fn for_files_here(name: &str) -> bool {
    const NAMES: &[&str] = &[
        "UPDATE_EXPECT",
        "TRYBUILD",
        "BLESS",
        "RUSTC_BLESS",
        "LLVM_PROFILE_FILE",
        "CARGO_LLVM_COV",
    ];
    NAMES.contains(&name) || name.starts_with("INSTA_")
}

/// Whether every machine has a variable `name` of its own, or cargo, rustup or mmrc sets it.
fn everywhere(name: &str) -> bool {
    const NAMES: &[&str] = &[
        "HOME", "PATH", "USER", "LOGNAME", "SHELL", "TMPDIR", "TMP", "TEMP", "PWD", "OLDPWD",
        "LANG", "TERM", "SHLVL", "HOSTNAME", "RUSTC", "RUSTDOC", "_",
    ];
    #[rustfmt::skip]
    const WINDOWS: &[&str] = &[
        "USERPROFILE", "USERNAME", "APPDATA", "LOCALAPPDATA", "PROGRAMDATA", "PROGRAMFILES",
        "SYSTEMROOT", "SYSTEMDRIVE", "WINDIR", "COMSPEC", "PATHEXT", "COMPUTERNAME", "OS",
    ];
    // Windows' names count in any case (`Path`).
    let upper = name.to_ascii_uppercase();
    if cfg!(windows) && (WINDOWS.contains(&&*upper) || NAMES.contains(&&*upper)) {
        return true;
    }
    const PREFIXES: &[&str] = &["LC_", "CARGO", "RUSTUP_", "RUSTC_", "MMRC_"];
    NAMES.contains(&name) || PREFIXES.iter().any(|p| name.starts_with(p))
}

/// What the `[env]` of the cargo configs read in `dir` sets each variable to on another machine:
/// `None` where that is another value there (a path relative to the config) or not known, as the
/// config is none of those that go there (`goes`).
fn config_env(
    dir: &Path,
    cargo_home: &Path,
    goes: &dyn Fn(&Path) -> bool,
) -> BTreeMap<String, Option<String>> {
    let mut out = BTreeMap::new();
    for file in crate::cargo_config::config_chain(dir, cargo_home) {
        for (file, doc) in crate::cargo_config::with_includes(&file) {
            let Some(env) = doc.get("env").and_then(|e| e.as_table_like()) else {
                continue;
            };
            let goes = goes(&file);
            for (name, value) in env.iter() {
                // Cargo takes the first config that names it.
                out.entry(name.to_string()).or_insert_with(|| {
                    let relative = |t: &dyn toml_edit::TableLike| {
                        (t.get("relative")).is_some_and(|r| r.as_bool() != Some(false))
                    };
                    let text = match value.as_table_like() {
                        Some(t) if relative(t) => None,
                        Some(t) => t.get("value").and_then(|v| v.as_str()),
                        None => value.as_str(),
                    };
                    text.filter(|_| goes).map(str::to_string)
                });
            }
        }
    }
    out
}

/// The one of `names` that `text` names in a string of its own (`"DATABASE_URL"`).
fn names_one<'a>(text: &[u8], names: &'a BTreeSet<Vec<u8>>) -> Option<&'a Vec<u8>> {
    let word = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
    let mut at = 0;
    while let Some(i) = text[at..].iter().position(|b| *b == b'"') {
        let from = at + i + 1;
        let len = text[from..].iter().take_while(|b| word(b)).count();
        if text.get(from + len) == Some(&b'"')
            && let Some(n) = names.get(&text[from..from + len])
        {
            return Some(n);
        }
        at = from;
    }
    None
}

/// What git ignores at `root` that a test may read, by the last part of its path: nothing that is
/// built (`target_dir`) or installed, and no hidden files, which don't go.
fn ignored(
    root: &Path,
    target_dir: &Path,
    out: &mut BTreeMap<Vec<u8>, Vec<PathBuf>>,
) -> Result<(), Stays> {
    let list = crate::away::ignored(root).map_err(|e| Stays::All(e.to_string()))?;
    for path in list {
        let path = path.trim_end_matches('/');
        let mut parts = path.split('/');
        let left = |p: &str| ["target", "node_modules"].contains(&p) || p.starts_with('.');
        let at = root.join(path);
        let name = path.rsplit('/').next().unwrap_or_default();
        if (parts.any(left) && !is_env(name))
            || at.starts_with(target_dir)
            || at.join("CACHEDIR.TAG").exists()
        {
            continue;
        }
        let known = out.entry(name.as_bytes().to_vec()).or_default();
        known.push(at);
    }
    Ok(())
}

/// Whether a file `name` holds the variables of this machine's own setup.
fn is_env(name: &str) -> bool {
    name == ".env" || name.starts_with(".env.")
}

/// Add to `found` those of `names` that are part of a path in a string in `text`
/// (`"../test-media/a.mov"`).
fn paths_named<T>(text: &[u8], names: &BTreeMap<Vec<u8>, T>, found: &mut BTreeSet<Vec<u8>>) {
    let strings = (text.split(|b| *b == b'"')).filter(|s| s.len() < 512 && !s.contains(&b'\n'));
    for part in strings.flat_map(|s| s.split(|b| matches!(b, b'/' | b'\\'))) {
        if names.contains_key(part) && !found.contains(part) {
            found.insert(part.to_vec());
        }
    }
}

/// The folder of the package or workspace that `cargo <args>` in `dir` builds, as its manifests
/// say.
fn workspace(args: &[OsString], dir: &Path) -> Option<PathBuf> {
    let from = match crate::pool::manifest_arg(args) {
        Some(m) => dir.join(m).canonicalize().ok()?.parent()?.to_path_buf(),
        None => dir.to_path_buf(),
    };
    let mut found = None;
    for d in from.ancestors() {
        let Ok(text) = std::fs::read_to_string(d.join("Cargo.toml")) else {
            continue;
        };
        let is_root = (text.lines()).any(|l| {
            let l = l.trim_start();
            l.starts_with("[workspace]") || l.starts_with("[workspace.")
        });
        if is_root {
            return Some(d.to_path_buf());
        }
        found.get_or_insert_with(|| d.to_path_buf());
    }
    found
}

/// The name the copies of the plain folder `root` go by on another machine, the same for each
/// copy of its project beside it: agents that each build in a folder of their own share them.
fn snapshot(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(root.join("Cargo.toml")).ok()?;
    let t: toml::Table = text.parse().ok()?;
    let package = t.get("package").and_then(|p| p.get("name"));
    let members = t.get("workspace").and_then(|w| w.get("members"));
    Some(copy_name(format!("{package:?} {members:?}").as_bytes()))
}

fn copy_name(of: &[u8]) -> String {
    let id = blake3::hash(of);
    format!("worktree-{}", &crate::hashcache::hex(id.as_bytes())[..8])
}

/// The checkout a git worktree at `root` belongs to, and the name its copies go by on another
/// machine, the same for each of its worktrees beside this one: they share the copies there.
fn worktree(root: &Path) -> Option<(PathBuf, String)> {
    let text = std::fs::read_to_string(root.join(".git")).ok()?;
    let dir = (text.lines()).find_map(|l| l.strip_prefix("gitdir:"))?;
    let dir = root.join(dir.trim());
    let dir = dir.canonicalize().ok()?;
    let common = dir
        .parent()
        .filter(|d| d.ends_with("worktrees"))?
        .parent()?;
    let main = match common.ends_with(".git") {
        true => common.parent()?,
        false => common,
    };
    let name = copy_name(common.as_os_str().as_encoded_bytes());
    Some((main.to_path_buf(), name))
}

/// Have `at`, a file or folder git ignores, go with `r` too.
fn add_ignored(r: &mut RunRequest, at: &Path) -> std::io::Result<()> {
    let path = crate::away::mirrored(at)?;
    if at.is_symlink() {
        // What it leads to goes in its place: see [`follow_links`].
        let to = std::fs::read_link(at)?.to_string_lossy().into_owned();
        add_file(r, path, What::Link(to), at.to_path_buf());
        return Ok(());
    }
    add_all(r, &path, at)
}

/// Have the file or folder at `from` go with `r` as `path`.
fn add_all(r: &mut RunRequest, path: &str, from: &Path) -> std::io::Result<()> {
    let m = from.metadata()?;
    if m.is_dir() {
        for (p, what) in crate::away::list_all(from, &Default::default())? {
            add_file(r, format!("{path}/{p}"), what, from.join(p));
        }
    } else if m.is_file() {
        let executable = crate::away::executable(&m);
        let what = What::File { executable };
        add_file(r, path.to_string(), what, from.to_path_buf());
    }
    Ok(())
}

fn add_file(r: &mut RunRequest, path: String, what: What, from: PathBuf) {
    r.spec.files.push(RunFile {
        path,
        what,
        digest: [0; 32],
        size: 0,
    });
    r.sources.push(from);
}

/// Whether the link at `at` that says `to` leads out of the folders `roots`.
fn leads_out(at: &Path, to: &str, roots: &[PathBuf]) -> bool {
    use std::path::Component;
    let mut end = at.parent().unwrap_or(at).to_path_buf();
    for c in Path::new(to).components() {
        match c {
            Component::ParentDir => {
                end.pop();
            }
            Component::Normal(n) => end.push(n),
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) => return true,
        }
    }
    !roots.iter().any(|r| end.starts_with(r))
}

/// Have what the links in `r` that lead out of `roots` lead to go in their place: a copy of a
/// project often has links to the large files of the first one. One that leads nowhere is left
/// out.
fn follow_links(r: &mut RunRequest, roots: &[PathBuf]) -> Result<(), Stays> {
    // What a link leads to may hold links of its own.
    for _ in 0..4 {
        let out: Vec<usize> = (r.spec.files.iter().zip(&r.sources).enumerate())
            .filter(|(_, (f, at))| matches!(&f.what, What::Link(to) if leads_out(at, to, roots)))
            .map(|(i, _)| i)
            .collect();
        if out.is_empty() || r.sources.len() > MOST_FILES {
            return Ok(());
        }
        for i in out.into_iter().rev() {
            let path = r.spec.files.swap_remove(i).path;
            let at = r.sources.swap_remove(i);
            if let Ok(from) = at.canonicalize() {
                add_all(r, &path, &from)
                    .map_err(|e| Stays::All(format!("{}: {e}", from.display())))?;
            }
        }
    }
    Err(Stays::All("its links lead to ever more links".into()))
}

/// Whether `files` are more than `most`, or come to more than `bytes`.
fn too_much(files: &[PathBuf], most: usize, bytes: u64) -> bool {
    let mut sum = 0;
    files.len() > most
        || files.iter().any(|f| {
            sum += f.symlink_metadata().map_or(0, |m| m.len());
            sum > bytes
        })
}

/// `path`, or what it is under `from`, under `to` instead.
fn moved(path: &str, from: &str, to: &str) -> Option<String> {
    let rest = path.strip_prefix(from)?;
    (rest.is_empty() || rest.starts_with('/')).then(|| format!("{to}{rest}"))
}

/// Why a command stays here.
enum Stays {
    /// This one, now.
    Now(String),
    /// Any of this checkout, as it is.
    All(String),
}

impl From<String> for Stays {
    fn from(why: String) -> Stays {
        Stays::Now(why)
    }
}

struct Idle {
    job: Job,
    kind: Kind,
    /// The checkout, and where it is in a copy.
    root: PathBuf,
    copy: String,
    known: Known,
    /// The state dir.
    state: PathBuf,
}

/// Run `cargo <args>` on an idle machine. `None`: cargo runs it here.
pub(super) fn run(args: &[OsString], plain: bool) -> Option<i32> {
    let idle = Idle::of(args, plain)?;
    let wish = Wish {
        copy: idle.copy.clone(),
        host: idle.job.host.clone(),
        dirs: vec![idle.job.dir.clone(), idle.root.clone()],
        not: Notes::load(&idle.state).kept_off(&idle.known, crate::offload::now()),
    };
    let socket = crate::config::paths().socket;
    let to = match crate::protocol::control(&socket, Control::Room(wish), ASK) {
        Ok(ControlReply::Room(Some(to))) => to,
        _ => return None,
    };
    let request = match idle.request(to.clone()) {
        Ok(r) => r,
        Err(why) => {
            let (what, why) = match why {
                Stays::All(why) => (Outcome::Unfit, why),
                Stays::Now(why) => (Outcome::Stayed, why),
            };
            Notes::note(&idle.state, &idle.known, what, There::default(), &why);
            let _ = crate::protocol::control(&socket, Control::Unroom(to), ASK);
            return None;
        }
    };
    idle.run_there(&request)
}

impl Idle {
    fn of(args: &[OsString], plain: bool) -> Option<Idle> {
        let set = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
        let stays = [
            AWAY_ENV,
            CROSS_ENV,
            // Started by a cargo: a part of what that does.
            "CARGO",
            crate::placement::LOCAL_ENV,
            crate::placement::SEND_TO_ENV,
        ];
        if stays.iter().any(|k| set(k))
            || std::env::var_os("MMRC_DISABLE").is_some_and(|v| v == "1")
        {
            return None;
        }
        let dir = crate::pool::run_dir(args);
        let args = crate::cargo_config::without_alias(args, &dir, &crate::fetch::env);
        let (_, sub) = crate::fetch::subcommand(&args)?;
        let nextest = crate::pool::is_nextest_run(&args);
        let kind = match sub {
            "check" | "c" | "clippy" => Kind::Check,
            "test" | "t" => Kind::Tests,
            "nextest" if nextest => Kind::Tests,
            _ => return None,
        };
        let own = crate::fetch::own(&args);
        if stays_here(own) {
            return None;
        }
        if kind == Kind::Tests
            && std::env::vars_os().any(|(k, _)| k.to_str().is_some_and(for_files_here))
        {
            return None;
        }
        let paths = crate::config::paths();
        let book = Choices::<Mode>::load(&paths.dir.join(Mode::FILE)).unwrap_or_default();
        let env = std::env::var(Mode::ENV).ok();
        // Before git is asked for the checkout: no choice anywhere lets it go.
        let ever = [None, book.machine.as_ref()].into_iter().flatten();
        let ever = (ever.chain(book.dirs.iter().map(|d| &d.mode))).any(|m| m.sends(kind));
        let by_env = (env.as_deref()).and_then(|v| Mode::parse(v).ok());
        if !by_env.map_or(ever || Mode::default().sends(kind), |m| m.sends(kind)) {
            return None;
        }
        let dir = dir.canonicalize().ok()?;
        let mut root = root_of(&dir).ok()?;
        let git = root.join(".git").exists();
        if !git {
            root = root_of(&workspace(&args, &dir)?).ok()?;
        }
        let (main, name) = match worktree(&root) {
            Some((main, name)) => (main, Some(name)),
            None if git => (root.clone(), None),
            None => (root.clone(), snapshot(&root)),
        };
        let (mode, _) = book.resolve(env.as_deref(), &[dir.clone(), main.clone()], None);
        if !mode.sends(kind) {
            return None;
        }
        let copy = match &name {
            Some(name) => mirrored(&root.parent()?.join(name)).ok()?,
            None => mirrored(&root).ok()?,
        };
        // What is known of one snapshot holds for the next.
        let repo = match &name {
            Some(name) if !git => root.with_file_name(name),
            _ => main,
        };
        let known = Known::of(&repo, kind, dir.strip_prefix(&root).ok()?, &args);
        if Notes::load(&paths.dir).stays(&known, crate::offload::now()) {
            return None;
        }
        let mut targets = platforms::targets_in(own);
        targets.extend(std::env::var("CARGO_BUILD_TARGET").ok());
        if targets.is_empty() {
            targets = crate::cargo_config::build_targets(&args, &dir, &crate::fetch::env);
        }
        let host = crate::remote::server::host_triple();
        if (targets.iter()).any(|t| !t.is_empty() && *t != host && t != "host-tuple") {
            return None;
        }
        // One with a rustc wrapper of its own is none of mmrc's, there or here.
        super::super::cargo::invocation_args(&args)?;
        // A path of this machine would be another one there.
        let here = crate::sys::fs::simplified(&root);
        let here = here.to_str()?;
        if args
            .iter()
            .any(|a| a.to_str().is_none_or(|a| a.contains(here)))
            || names_a_file_outside(&args, &dir, &root)
        {
            return None;
        }
        Some(Idle {
            job: Job {
                args,
                dir,
                work: Work::Runs,
                targets: vec![host.clone()],
                host,
                nextest,
                plain,
                instead: Default::default(),
            },
            kind,
            root,
            copy,
            known,
            state: paths.dir,
        })
    }

    /// The command for machine `to`. `Err` says why it stays here.
    fn request(&self, to: String) -> Result<RunRequest, Stays> {
        let job = &self.job;
        let mut r = job.request(&job.host)?;
        let root = mirrored(&self.root)?;
        // Its own first, then those of packages it takes by a path (`../core`).
        let roots: Vec<PathBuf> = (r.spec.roots.iter()).map(|(_, p)| p.into()).collect();
        if r.spec.roots.first().is_none_or(|(own, _)| *own != root) {
            return Err(Stays::All("its workspace is in another checkout".into()));
        }
        let mut here = Vec::new();
        for root in &roots {
            let plain = crate::sys::fs::simplified(root);
            here.push(
                (plain.to_str())
                    .ok_or("its path is no UTF-8".to_string())?
                    .to_string(),
            );
        }
        let from_here = |text: &str| here.iter().any(|h| text.contains(h));
        if (job.args.iter()).any(|a| from_here(&a.to_string_lossy())) {
            return Err(Stays::Now("it is told a path of this machine".into()));
        }
        if r.spec.toolchain.is_none() {
            return Err(Stays::All("its toolchain is not rustup's".into()));
        }
        if let Some((k, _)) = r.spec.env.iter().find(|(_, v)| from_here(v)) {
            return Err(Stays::Now(format!("{k} names a path of this machine")));
        }
        let tests = self.kind == Kind::Tests;
        let (mut unsent, mut left) = (BTreeSet::new(), BTreeMap::new());
        if tests {
            unsent = self.unsent(&r);
            for root in &roots {
                ignored(root, &r.target_dir, &mut left)?;
            }
        }
        let mut read_too = BTreeSet::new();
        for (f, at) in r.spec.files.iter().zip(&r.sources) {
            let name = f.path.rsplit('/').next().unwrap_or_default();
            // Of the config files only those cargo reads: a worktree in here may have its own.
            let read = |c: &Path| {
                let of = c.parent().and_then(Path::parent);
                of.is_some_and(|d| job.dir.starts_with(d))
            };
            let config = name == "Cargo.toml" || (crate::away::is_cargo_config(at) && read(at));
            let source = tests && name.ends_with(".rs");
            if !(config || source) || matches!(f.what, What::Link(_)) {
                continue;
            }
            let text = std::fs::read(at).map_err(|e| format!("{}: {e}", at.display()))?;
            if config && from_here(&String::from_utf8_lossy(&text)) {
                let why = format!("{} names a path of this machine", at.display());
                return Err(Stays::All(why));
            }
            if source && let Some(n) = names_one(&text, &unsent) {
                let n = String::from_utf8_lossy(n);
                let why = format!("{} reads {n}, which is set only here", at.display());
                return Err(Stays::Now(why));
            }
            if source {
                paths_named(&text, &left, &mut read_too);
            }
        }
        // A test without the files it looks for may pass without having tested anything.
        for at in read_too.iter().filter_map(|n| left.get(n)).flatten() {
            if at.file_name().and_then(|n| n.to_str()).is_some_and(is_env) {
                return Err(Stays::All(format!("its tests read {}", at.display())));
            }
            add_ignored(&mut r, at).map_err(|e| Stays::All(format!("{}: {e}", at.display())))?;
        }
        follow_links(&mut r, &roots)?;
        if too_much(&r.sources, MOST_FILES, MOST_BYTES) {
            return Err(Stays::All("its checkout is too large to copy".into()));
        }
        if self.copy != root {
            let to = |p: &mut String| {
                if let Some(at) = moved(p, &root, &self.copy) {
                    *p = at;
                }
            };
            r.spec.files.iter_mut().for_each(|f| to(&mut f.path));
            to(&mut r.spec.roots[0].0);
            to(&mut r.spec.cwd);
        }
        r.spec.args = job.args_from(job.args.clone())?.0;
        r.spec.back = Back::Changed;
        // How its development builds compile is the choice made here.
        let env: Vec<(String, String)> = (std::env::vars_os())
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect();
        let dev = crate::dev::mode_of(&self.state, &env, &job.dir, None, 0);
        r.spec.env.retain(|(k, _)| k != crate::dev::Mode::ENV);
        (r.spec.env).push((crate::dev::Mode::ENV.into(), dev.to_string()));
        r.to = to;
        Ok(r)
    }

    /// The variables set here that neither go along with `r` nor are on every machine, nor are
    /// set there to the same by a cargo config that goes along.
    fn unsent(&self, r: &RunRequest) -> BTreeSet<Vec<u8>> {
        let home = crate::cargo_config::cargo_home(&|k| std::env::var_os(k));
        let goes =
            |file: &Path| mirrored(file).is_ok_and(|at| r.spec.files.iter().any(|f| f.path == at));
        let set = config_env(&self.job.dir, &home, &goes);
        std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v)))
            .filter(|(k, v)| {
                let same = (set.get(k)).is_some_and(|s| s.as_deref() == v.to_str());
                !same && !everywhere(k) && !r.spec.env.iter().any(|(s, _)| s == k)
            })
            .map(|(k, _)| k.into_bytes())
            .collect()
    }

    /// Those of the changed `files` that are the project's: git does not ignore them.
    fn of_checkout(&self, files: &[String]) -> Vec<String> {
        let ignored = crate::away::ignored_of(&self.root, files);
        (files.iter().filter(|f| !ignored.contains(*f)).cloned()).collect()
    }

    /// Run it there, and here too if it may do something else here.
    fn run_there(&self, r: &RunRequest) -> Option<i32> {
        let to = &r.to;
        eprintln!("mmrc: on {to}: no slot is free here");
        let mut said = Said::default();
        let end = ask(r, false, false, &mut |b, err| said.look(b, err));
        let there = There {
            machine: to,
            ..There::default()
        };
        let note = |what, why: &str| Notes::note(&self.state, &self.known, what, there, why);
        let end = match end {
            RunEnd::Wrote(files, code) => match self.of_checkout(&files) {
                // Nothing of the project's: what tests make for themselves.
                none if none.is_empty() => {
                    eprintln!(
                        "mmrc: the files that git ignores and it wrote stay on {to} ({})",
                        some_of(&files)
                    );
                    RunEnd::Exit(code)
                }
                files => RunEnd::Wrote(files, code),
            },
            end => end,
        };
        match end {
            RunEnd::Exit(0) => {
                note(Outcome::Fine, "");
                Some(0)
            }
            // What it printed to is gone.
            RunEnd::Exit(CLOSED) => Some(CLOSED),
            RunEnd::Exit(code) => {
                let no_compile = said.no_compile;
                let missing = Missing::on(to, &said.end());
                // A library to link that is only here is no error of the sources.
                if no_compile && !missing.sure && Notes::load(&self.state).trusts(&self.known) {
                    return Some(code);
                }
                eprintln!("mmrc: it failed on {to}: running it here to be sure");
                let here = self.job.run_here();
                if here == 0 {
                    eprintln!("mmrc: it works here and not on {to}: {}", missing.said(to));
                    let there = There {
                        machine: to,
                        lacks: &missing.what,
                        sure: missing.sure,
                    };
                    let error = said.error().map_or(String::new(), |e| format!(": {e}"));
                    let why = format!("it failed on {to} and not here{error}");
                    Notes::note(&self.state, &self.known, Outcome::OnlyThere, there, &why);
                } else if no_compile {
                    note(Outcome::SameError, "");
                }
                Some(here)
            }
            // Cargo brings it up to date once, after a manifest changed.
            RunEnd::Wrote(files, _) if files.iter().all(|f| is_lock(f)) => {
                let some = some_of(&files);
                eprintln!("mmrc: it updates {some}: running it here");
                note(Outcome::Stayed, &format!("it updates {some}"));
                Some(self.job.run_here())
            }
            RunEnd::Wrote(files, _) => {
                let some = some_of(&files);
                eprintln!(
                    "mmrc: it changes files of the checkout ({some}): running it here, as from \
                     now on"
                );
                note(Outcome::Writes, &format!("it changes {some}"));
                Some(self.job.run_here())
            }
            RunEnd::NotStarted(why) => {
                eprintln!("mmrc: not there ({why}): running it here");
                note(Outcome::NotStarted, &format!("{to}: {why}"));
                None
            }
            // It says nothing about the command.
            RunEnd::Unread(why) => {
                eprintln!("mmrc: not there ({why}): running it here");
                None
            }
            RunEnd::Lost(why) => {
                eprintln!("mmrc: lost {why}: running it here");
                None
            }
        }
    }
}

/// `text` without the sequences that color it.
fn without_colors(text: &str) -> String {
    let mut parts = text.split("\u{1b}[");
    let mut out = parts.next().unwrap_or_default().to_string();
    for p in parts {
        out.push_str(
            p.trim_start_matches(|c: char| c.is_ascii_digit() || c == ';')
                .get(1..)
                .unwrap_or(""),
        );
    }
    out
}

/// The first of `files`, and how many more.
fn some_of(files: &[String]) -> String {
    let first = files.first().map_or("", |f| f);
    match files.len() {
        0 | 1 => first.to_string(),
        n => format!("{first} and {} more", n - 1),
    }
}

/// Whether `file` is a lock file of cargo's.
fn is_lock(file: &str) -> bool {
    file.rsplit('/').next() == Some("Cargo.lock")
}

/// What the machine a command failed on lacks of the tools and libraries builds need.
#[derive(Debug, Default, PartialEq, Eq)]
struct Missing {
    what: Vec<&'static str>,
    /// The command itself said so. Else it is what this machine has and that one has not.
    sure: bool,
}

impl Missing {
    /// Compare machine `to` with this one, for a command that ended with `output` there and
    /// works here.
    fn on(to: &str, output: &str) -> Missing {
        use crate::farm::{FarmControl, FarmControlReply, book::Link};
        let socket = crate::config::paths().socket;
        let asked = crate::protocol::control(&socket, Control::Farm(FarmControl::View), ASK);
        let Ok(ControlReply::Farm(FarmControlReply::View(v))) = asked else {
            return Missing::default();
        };
        let of = |r: &crate::farm::book::Row| r.summary.tools.as_deref().cloned();
        let mine = (v.rows.iter()).find(|r| r.link == Link::Me).and_then(of);
        let theirs = (v.rows.iter())
            .find(|r| r.link != Link::Me && r.name == to)
            .and_then(of);
        match (mine, theirs) {
            (Some(mine), Some(theirs)) => Missing::between(&mine, &theirs, output),
            _ => Missing::default(),
        }
    }

    fn between(
        mine: &crate::buildtools::Tools,
        theirs: &crate::buildtools::Tools,
        output: &str,
    ) -> Missing {
        let mut what = crate::buildtools::named(output);
        what.retain(|n| !theirs.has(n));
        if !what.is_empty() {
            return Missing { what, sure: true };
        }
        Missing {
            what: crate::buildtools::lacking(mine, theirs),
            sure: false,
        }
    }

    /// What it means for the command, machine `to` being the one.
    fn said(&self, to: &str) -> String {
        let what = self.what.join(", ");
        match (self.sure, what.is_empty()) {
            (_, true) => "it stays off that machine for a day".into(),
            (true, _) => format!(
                "{to} is missing {what}: it stays off that machine until that is there (`mmrc \
                 farm status` says how)"
            ),
            (false, _) => format!(
                "it stays off that machine for a day, or until something it is missing is there: \
                 {what}"
            ),
        }
    }
}

/// The most that is kept of what a command said, from its end: what broke a build comes last.
const SAID_MOST: usize = 256 << 10;

/// What the command said there.
#[derive(Default)]
struct Said {
    /// Something did not compile.
    no_compile: bool,
    /// The end of what came last: a word may come in two pieces.
    tail: Vec<u8>,
    /// The end of its stdout and of its stderr: a test's own words are on the first.
    all: [Vec<u8>; 2],
}

impl Said {
    fn look(&mut self, piece: &[u8], stderr: bool) {
        const WORDS: &[u8] = b"could not compile";
        let all = &mut self.all[usize::from(stderr)];
        all.extend_from_slice(piece);
        if all.len() > 2 * SAID_MOST {
            all.drain(..all.len() - SAID_MOST);
        }
        if self.no_compile || !stderr {
            return;
        }
        self.tail.extend_from_slice(piece);
        self.no_compile = self.tail.windows(WORDS.len()).any(|w| w == WORDS);
        let keep = self.tail.len().saturating_sub(WORDS.len());
        self.tail.drain(..keep);
    }

    /// The first error it told, in short: a compiler's, else a failed test's.
    fn error(&self) -> Option<String> {
        let said = without_colors(&self.end());
        let line = |is: &dyn Fn(&str) -> bool| said.lines().map(str::trim).find(|l| is(l));
        let told = line(&|l| l.starts_with("error"))
            .filter(|l| !l.contains("test failed") && !l.contains("test run failed"))
            .or_else(|| line(&|l| l.contains("panicked at")))
            .or_else(|| line(&|l| l.starts_with("error")))?;
        Some(told.chars().take(160).collect())
    }

    /// The end of what it said.
    fn end(&self) -> String {
        let of = |all: &Vec<u8>| {
            String::from_utf8_lossy(&all[all.len().saturating_sub(SAID_MOST)..]).into_owned()
        };
        format!("{}\n{}", of(&self.all[0]), of(&self.all[1]))
    }
}

/// One of `args`, or what follows its first `=`, is a file or folder of this machine outside the
/// checkout at `root` (`--config-file /tmp/x.toml`, `../x`; `dir` is where the command runs): the
/// other machine has none there, or another one. Not one that is left out for the other machine
/// ([`Job::args_from`]), nor a device.
fn names_a_file_outside(args: &[OsString], dir: &Path, root: &Path) -> bool {
    let mut left_out = false;
    args.iter().filter_map(|a| a.to_str()).any(|a| {
        if std::mem::replace(
            &mut left_out,
            ["--target-dir", "-C", "--directory"].contains(&a),
        ) || ["--target-dir=", "--directory="]
            .iter()
            .any(|f| a.starts_with(f))
        {
            return false;
        }
        let value = a.split_once('=').map(|(_, v)| v.trim());
        [Some(a), value].into_iter().flatten().any(|p| {
            let p = Path::new(p.trim_matches('"'));
            let up = p.components().any(|c| c == std::path::Component::ParentDir);
            (p.is_absolute() || up)
                && !p.starts_with("/dev")
                && (dir.join(p).canonicalize()).is_ok_and(|at| !at.starts_with(root))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_variable_is_named_in_a_string_of_its_own() {
        // The shell sets it to the command it runs, on every machine.
        assert!(everywhere("_") && !everywhere("DATABASE_URL"));
        let names: BTreeSet<Vec<u8>> = [b"DB_URL".to_vec()].into();
        let has = |t: &str| names_one(t.as_bytes(), &names).is_some();
        assert!(has(r#"std::env::var("DB_URL")"#));
        assert!(has(r#"x("a b", "DB_URL")"#));
        for no in ["", "DB_URL", r#""DB_URL_2""#, r#""no DB_URL""#, r#"""#] {
            assert!(!has(no), "{no}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_config_that_goes_along_sets_its_variables_there() {
        let td = tempfile::tempdir().unwrap();
        let top = td.path().canonicalize().unwrap();
        let (home, dir) = (top.join("home"), top.join("co/a"));
        for d in [home.clone(), top.join("co/.cargo"), dir.join(".cargo")] {
            std::fs::create_dir_all(d).unwrap();
        }
        let own = dir.join(".cargo/config.toml");
        std::fs::write(
            &own,
            "[env]\nSTORE = \"file\"\nFORCED = { value = \"1\", force = true }\n\
             AT = { value = \"x\", relative = true }\n",
        )
        .unwrap();
        std::fs::write(
            top.join("co/.cargo/config.toml"),
            "[env]\nSTORE = \"other\"\nAT = \"y\"\nUP = \"up\"\n",
        )
        .unwrap();
        std::fs::write(home.join("config.toml"), "[env]\nMINE = \"m\"\n").unwrap();
        let of = |goes: &dyn Fn(&Path) -> bool| config_env(&dir, &home, goes);
        let set = of(&|f| !f.starts_with(&home));
        let is = |k: &str| set[k].as_deref();
        assert_eq!((is("STORE"), is("FORCED")), (Some("file"), Some("1")));
        assert_eq!((is("AT"), is("UP"), is("MINE")), (None, Some("up"), None));
        assert_eq!(of(&|f| f != own)["STORE"], None, "the first one counts");
    }

    #[test]
    fn a_path_is_named_in_a_string() {
        let names: BTreeMap<Vec<u8>, ()> = [(b"media".to_vec(), ())].into();
        let has = |t: &str| {
            let mut found = BTreeSet::new();
            paths_named(t.as_bytes(), &names, &mut found);
            !found.is_empty()
        };
        assert!(has(r#"dir.join("media")"#));
        assert!(has(r#"concat!(env!("X"), "/../media/a b.mov")"#));
        assert!(has(r#"include_bytes!(r"..\media\a")"#));
        for no in ["", "let media = 1;", r#""media-x/a""#, "\"a\n media/b\""] {
            assert!(!has(no), "{no}");
        }
        assert!(is_env(".env") && is_env(".env.test") && !is_env(".environment"));
    }

    #[test]
    fn worktrees_of_a_checkout_share_a_copy() {
        let td = tempfile::tempdir().unwrap();
        let td = td.path().canonicalize().unwrap();
        let main = td.join("app");
        for w in ["one", "two"] {
            let git = main.join(".git/worktrees").join(w);
            std::fs::create_dir_all(&git).unwrap();
            std::fs::create_dir_all(td.join(w)).unwrap();
            let text = format!("gitdir: {}\n", git.display());
            std::fs::write(td.join(w).join(".git"), text).unwrap();
        }
        let (repo, name) = worktree(&td.join("one")).unwrap();
        assert_eq!(repo, main);
        assert_eq!(worktree(&td.join("two")), Some((repo, name)));
        assert_eq!(worktree(&main), None, "the checkout itself has its own");
        std::fs::write(td.join("one/.git"), "gitdir: /nowhere/.git/modules/m\n").unwrap();
        assert_eq!(worktree(&td.join("one")), None);
    }

    #[test]
    fn snapshots_of_a_project_share_a_copy() {
        let td = tempfile::tempdir().unwrap();
        let td = td.path().canonicalize().unwrap();
        let package = |n: &str| format!("[package]\nname = \"{n}\"\nversion = \"0.1.0\"\n");
        for (at, text) in [
            ("one", "[workspace]\nmembers = [\"a\"]\n".to_string()),
            ("one/a", package("a")),
            (
                "two",
                "[workspace]\nmembers = [\"a\"]\n[profile.dev]\n".into(),
            ),
            ("other", "[workspace]\nmembers = [\"b\"]\n".into()),
            ("alone", package("alone")),
        ] {
            std::fs::create_dir_all(td.join(at)).unwrap();
            std::fs::write(td.join(at).join("Cargo.toml"), text).unwrap();
        }
        let name = |d: &str| snapshot(&td.join(d)).unwrap();
        assert_eq!(name("one"), name("two"));
        assert_ne!(name("one"), name("other"));
        assert_ne!(name("one"), name("alone"));
        assert_eq!(snapshot(&td), None);

        let args = |a: &[&str]| -> Vec<OsString> { a.iter().map(OsString::from).collect() };
        let of = |a: &[&str], d: &str| workspace(&args(a), &td.join(d));
        assert_eq!(of(&["test"], "one/a"), Some(td.join("one")));
        assert_eq!(of(&["test"], "alone"), Some(td.join("alone")));
        let named = ["test", "--manifest-path", "one/a/Cargo.toml"];
        assert_eq!(of(&named, ""), Some(td.join("one")));
    }

    #[test]
    fn links_lead_out_of_a_folder() {
        let roots = ["/w/one".into(), "/w/core".into()];
        let out = |to| leads_out(Path::new("/w/one/a/l"), to, &roots);
        assert!(!out("../../core/x"));
        assert!(!out("b") && !out("../b/c") && !out("./x/../y"));
        assert!(out("/w/one/b") && out("../../two/b") && out("../../one-more"));
    }

    #[test]
    fn a_file_outside_the_checkout_keeps_a_command_here() {
        let td = tempfile::tempdir().unwrap();
        let top = td.path().canonicalize().unwrap();
        let root = top.join("co");
        let dir = root.join("crates/a");
        std::fs::create_dir_all(&dir).unwrap();
        for f in [top.join("x.toml"), root.join("in.toml")] {
            std::fs::write(f, "").unwrap();
        }
        let out = |args: &[&str]| {
            let args: Vec<OsString> = args.iter().map(OsString::from).collect();
            names_a_file_outside(&args, &dir, &root)
        };
        let x = top.join("x.toml").to_str().unwrap().to_string();
        assert!(out(&["nextest", "run", "--config-file", &x]));
        assert!(out(&["nextest", "run", &format!("--config-file={x}")]));
        assert!(out(&["test", "--config", &format!("env.X=\"{x}\"")]));
        assert!(out(&["test", "--", "../../../x.toml"]));
        assert!(!out(&["test", "--config-file", "../../in.toml"]));
        assert!(!out(&["test", "--target-dir", top.to_str().unwrap()]));
        assert!(!out(&["test", "--", "a/b", "/no/such/file", "mod::name=1"]));
        #[cfg(unix)]
        assert!(!out(&["test", "--", "/dev/null"]));
    }

    #[test]
    fn a_large_checkout_stays() {
        let td = tempfile::tempdir().unwrap();
        let files: Vec<PathBuf> = ["a", "b"].map(|n| td.path().join(n)).into();
        files
            .iter()
            .for_each(|f| std::fs::write(f, "12345").unwrap());
        assert!(!too_much(&files, 2, 10));
        assert!(too_much(&files, 1, 10));
        assert!(too_much(&files, 2, 9));
    }

    #[test]
    fn only_what_is_in_the_checkout_moves() {
        assert_eq!(moved("w/one/a", "w/one", "w/x"), Some("w/x/a".into()));
        assert_eq!(moved("w/one", "w/one", "w/x"), Some("w/x".into()));
        assert_eq!(moved("w/one-more/a", "w/one", "w/x"), None);
        assert_eq!(moved("w/.cargo/config.toml", "w/one", "w/x"), None);
    }

    #[test]
    fn what_a_failed_command_lacked_is_named() {
        let tools = |have: &[&str]| crate::buildtools::Tools {
            have: have.iter().map(|n| n.to_string()).collect(),
            ..Default::default()
        };
        let mine = tools(&["cmake", "pkg-config", "ffmpeg"]);
        let mut s = Said::default();
        s.look(b"The system library `libavcodec` required by crate ", true);
        s.look(b"`ffmpeg-sys-next` was not found.\n", true);
        let of = |theirs: &[&str]| Missing::between(&mine, &tools(theirs), &s.end());
        let m = of(&["cmake"]);
        assert_eq!((m.what.as_slice(), m.sure), (&["ffmpeg"][..], true));
        assert!(m.said("mini").contains("mini is missing ffmpeg: "));
        // It has what the command names: what else it lacks may be why.
        let m = of(&["ffmpeg"]);
        assert_eq!((m.what.len(), m.sure), (2, false));
        assert!(m.said("mini").contains("cmake, pkg-config"), "{m:?}");
        let m = of(&["ffmpeg", "cmake", "pkg-config"]);
        assert_eq!(m, Missing::default());
        assert!(m.said("mini").ends_with("for a day"));

        let mut s = Said::default();
        for _ in 0..9 {
            s.look(&vec![b'x'; SAID_MOST / 2], false);
        }
        s.look(b"the end", false);
        assert!(s.end().len() == SAID_MOST + 1 && s.end().trim_end().ends_with("the end"));
    }

    #[test]
    fn the_first_error_is_told() {
        let of = |out: &str, err: &str| {
            let mut s = Said::default();
            s.look(out.as_bytes(), false);
            s.look(err.as_bytes(), true);
            s.error()
        };
        let e = of(
            "",
            "warning: x\n\u{1b}[1merror[E0432]\u{1b}[0m: no `a`\nerror: two\n",
        );
        assert_eq!(e.as_deref(), Some("error[E0432]: no `a`"));
        let e = of(
            "thread 'a' panicked at a.rs:1:2:\n",
            "error: test failed, to rerun\n",
        );
        assert_eq!(e.as_deref(), Some("thread 'a' panicked at a.rs:1:2:"));
        assert_eq!(
            of("", "error: test failed\n").as_deref(),
            Some("error: test failed")
        );
        assert_eq!(of("ok", ""), None);
        assert_eq!(
            of("", &format!("error: {}", "é".repeat(400)))
                .unwrap()
                .chars()
                .count(),
            160
        );
    }

    #[test]
    fn a_compile_error_is_seen_in_pieces() {
        let mut s = Said::default();
        for p in ["error: could no", "t comp", "ile `app` (lib)"] {
            assert!(!s.no_compile);
            s.look(p.as_bytes(), true);
        }
        assert!(s.no_compile);
        let mut s = Said::default();
        s.look(b"test a ... FAILED\nerror: test failed\n", true);
        s.look(b"it says: could not compile\n", false);
        assert!(!s.no_compile);
    }
}
