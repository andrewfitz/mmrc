//! A checkout on another machine, for a cargo command that runs there: which of its files go
//! ([`list`]) and where they are there ([`mirrored`]). [`crate::remote::run`] sends them.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

/// What is at a path of a checkout.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum What {
    File {
        executable: bool,
    },
    /// A symbolic link, with what it says.
    Link(String),
}

/// Files that go though git ignores them: cargo reads them.
const ALWAYS: [&str; 3] = [".cargo/config.toml", ".cargo/config", "Cargo.lock"];

/// Cargo's tokens: never sent, whatever git says of them (a `CARGO_HOME` inside the project).
const SECRETS: [&str; 2] = ["credentials.toml", "credentials"];

/// Cargo config `text` without the token for crates.io, which only publishes; `None`: it has
/// none. That of another registry stays, as cargo may need it to get the packages.
pub fn without_publish_token(text: &str) -> Option<String> {
    let mut doc = text.parse::<toml_edit::DocumentMut>().ok()?;
    let mut found = false;
    let mut clean = |t: Option<&mut toml_edit::Item>| {
        if let Some(t) = t.and_then(|i| i.as_table_like_mut()) {
            for k in ["token", "secret-key"] {
                found |= t.remove(k).is_some();
            }
        }
    };
    clean(doc.get_mut("registry"));
    clean(
        doc.get_mut("registries")
            .and_then(|r| r.as_table_like_mut())
            .and_then(|r| r.get_mut("crates-io")),
    );
    found.then(|| doc.to_string())
}

/// Whether `path` is a cargo config file.
pub fn is_cargo_config(path: &Path) -> bool {
    (path.file_name()).is_some_and(|n| n == "config.toml" || n == "config") && in_dot_cargo(path)
}

fn in_dot_cargo(path: &Path) -> bool {
    (path.parent().and_then(Path::file_name)).is_some_and(|n| n == ".cargo")
}

/// Whether `path` holds cargo's tokens.
fn is_secret(path: &Path) -> bool {
    in_dot_cargo(path) && (path.file_name()).is_some_and(|n| SECRETS.iter().any(|s| n == *s))
}

/// The most files, and bytes, a linked folder outside the project may have to go along.
const LINKED_FILES: usize = 5_000;
const LINKED_BYTES: u64 = 64 << 20;

/// What goes in place of a link out of the project ([`linked`]).
#[derive(Debug, PartialEq, Eq)]
pub struct Linked {
    /// The link, as it leads to the same place in the copy.
    pub link: What,
    /// What it leads to: files by absolute path.
    pub files: BTreeMap<PathBuf, What>,
}

/// For a link at `path` that says `to`, which leads out of the copy as it is (it is absolute, or
/// climbs too far): the same link for the copy, and the files it leads to. `None` if it leads
/// nowhere, to a folder with too much in it or around the user's home, or to a token.
pub fn linked(path: &Path, to: &str, built: &Built) -> io::Result<Option<Linked>> {
    let Some(real) = (path.parent()).and_then(|d| d.join(to).canonicalize().ok()) else {
        return Ok(None);
    };
    let home = crate::fsutil::home_dir();
    let home = home.canonicalize().unwrap_or(home);
    if is_secret(&real) || home.starts_with(&real) {
        return Ok(None);
    }
    let mut files = BTreeMap::new();
    if real.is_file() {
        let executable = executable(&real.metadata()?);
        files.insert(real.clone(), What::File { executable });
    } else {
        let mut left = (LINKED_FILES, LINKED_BYTES);
        if !real.is_dir() || !is_small(&real, &mut left)? {
            return Ok(None);
        }
        for (p, what) in list(&real, built)? {
            let at = real.join(&p);
            if let What::Link(to) = &what
                && !link_stays_inside(&mirrored(&at)?, to)
            {
                continue;
            }
            files.insert(at, what);
        }
    }
    let (from, there) = (mirrored(path)?, mirrored(&real)?);
    let link = What::Link(relative(&from, &there));
    Ok(Some(Linked { link, files }))
}

/// Whether folder `dir` has no more files and bytes than are `left`, which it takes off.
fn is_small(dir: &Path, left: &mut (usize, u64)) -> io::Result<bool> {
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let m = e.metadata()?;
        if m.is_dir() {
            if !NEVER.iter().any(|n| e.file_name() == *n) && !is_small(&e.path(), left)? {
                return Ok(false);
            }
            continue;
        }
        if left.0 == 0 || left.1 < m.len() {
            return Ok(false);
        }
        *left = (left.0 - 1, left.1 - m.len());
    }
    Ok(true)
}

/// What a link at `from` says to lead to `to`, both paths in a copy.
fn relative(from: &str, to: &str) -> String {
    let dir: Vec<&str> = from.split('/').collect();
    let dir = &dir[..dir.len() - 1];
    let to: Vec<&str> = to.split('/').collect();
    let same = dir.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut out = vec![".."; dir.len() - same];
    out.extend(&to[same..]);
    if out.is_empty() {
        out.push(".");
    }
    out.join("/")
}

/// Directories left out where git doesn't say what is ignored; `target` beside a `Cargo.toml`
/// too (elsewhere it is a module of that name).
const NEVER: [&str; 3] = [".git", ".hg", "node_modules"];

/// What cargo says of the packages in a checkout, all by absolute path.
#[derive(Debug, Default)]
pub struct Built {
    /// The directories it builds in.
    pub outputs: Vec<PathBuf>,
    /// The source files its targets start from, each with the directory of its package.
    pub sources: Vec<(PathBuf, PathBuf)>,
}

impl Built {
    /// Whether a package outside the directory `dir` has a target's source file in it: it is no
    /// output then, whatever its name. (A whole package among the output was generated there.)
    fn holds_source(&self, dir: &Path) -> bool {
        let mut sources = self.sources.iter();
        sources.any(|(package, s)| s.starts_with(dir) && !package.starts_with(dir))
    }

    /// Whether it builds a package in the directory `dir`.
    fn uses(&self, dir: &Path) -> bool {
        self.sources
            .iter()
            .any(|(package, _)| package.starts_with(dir))
    }

    /// `names`, as git lists them in `dir`, without build output: what git doesn't track in a
    /// directory cargo builds in, or in one marked as cargo marks its own.
    fn left_out(&self, dir: &Path, mut names: Vec<String>) -> io::Result<Vec<String>> {
        const TAG: &str = "/CACHEDIR.TAG";
        let within = |n: &str, d: &str| {
            (n.strip_prefix(d)).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        let outputs = (self.outputs.iter())
            .filter_map(|o| mirrored(o.strip_prefix(dir).ok()?).ok())
            .filter(|o| !o.is_empty() && names.iter().any(|n| within(n, o)));
        let mut out: Vec<(String, bool)> = outputs.map(|o| (o, false)).collect();
        let tagged = names.iter().filter_map(|n| n.strip_suffix(TAG));
        out.extend(tagged.map(|d| (d.to_string(), true)));
        out.retain(|(d, _)| !self.holds_source(&dir.join(d)));
        if out.is_empty() {
            return Ok(names);
        }
        let tracked = git_files(dir, &["--cached"])?.unwrap_or_default();
        let tracked: BTreeSet<String> = tracked.into_iter().collect();
        // A tag that git tracks is a file of the project's.
        out.retain(|(d, tag)| !(*tag && tracked.contains(&format!("{d}{TAG}"))));
        names.retain(|n| tracked.contains(n) || !out.iter().any(|(d, _)| within(n, d)));
        Ok(names)
    }
}

/// The files of the checkout at `root` by their paths in it (`/` between components): those git
/// tracks or would (untracked ones it doesn't ignore), its submodules' and nested checkouts' too;
/// of a folder in no checkout, all. Build output that git doesn't track stays out ([`Built`]), ignored or not. A
/// file whose name isn't UTF-8 is an error naming it.
pub fn list(root: &Path, built: &Built) -> io::Result<BTreeMap<String, What>> {
    let mut out = BTreeMap::new();
    list_into(root, "", built, &mut out)?;
    for f in ALWAYS {
        if !out.contains_key(f) {
            add(root, "", f, &mut out)?;
        }
    }
    Ok(out)
}

/// Every file of the directory `dir` but build output, whatever git says of it: for one that git
/// ignores but the build reads.
pub fn list_all(dir: &Path, built: &Built) -> io::Result<BTreeMap<String, What>> {
    let mut out = BTreeMap::new();
    walk(dir, "", built, &mut out)?;
    Ok(out)
}

/// What git ignores in the checkout at `root`, by paths in it, a folder of nothing else as one
/// that ends in `/`; none where it is in no checkout.
pub fn ignored(root: &Path) -> io::Result<Vec<String>> {
    let which = ["--others", "--ignored", "--exclude-standard", "--directory"];
    Ok(git_files(root, &which)?.unwrap_or_default())
}

/// Whether `dir` is the top of a git worktree that belongs to a checkout elsewhere (a
/// submodule's `.git` leads to `modules`).
fn is_worktree(dir: &Path) -> bool {
    let git = std::fs::read_to_string(dir.join(".git")).unwrap_or_default();
    let of = (git.lines()).find_map(|l| l.strip_prefix("gitdir:"));
    of.and_then(|d| Path::new(d.trim()).parent())
        .is_some_and(|d| d.ends_with("worktrees"))
}

/// Where absolute path `p` of a machine is in a copy of its files on another: without the root,
/// a Windows drive as a directory, `/` between components.
pub fn mirrored(p: &Path) -> io::Result<String> {
    use std::path::{Component, Prefix};
    let mut parts = Vec::new();
    for c in p.components() {
        match c {
            Component::Prefix(x) => match x.kind() {
                Prefix::Disk(d) | Prefix::VerbatimDisk(d) => parts.push(char::from(d).to_string()),
                _ => {
                    let why = format!("{} is on a network share", p.display());
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, why));
                }
            },
            Component::Normal(n) => parts.push(utf8(Path::new(n))?),
            _ => {}
        }
    }
    Ok(parts.join("/"))
}

fn list_into(
    dir: &Path,
    prefix: &str,
    built: &Built,
    out: &mut BTreeMap<String, What>,
) -> io::Result<()> {
    let Some(names) = git_files(dir, &["--cached", "--others", "--exclude-standard"])? else {
        return walk(dir, prefix, built, out);
    };
    for name in built.left_out(dir, names)? {
        // A submodule, or a checkout inside this one git names as a directory.
        let name = name.trim_end_matches('/');
        // `dir` itself: a submodule that isn't checked out, which has no files.
        if name.is_empty() || name == "." {
            continue;
        }
        let path = dir.join(name);
        match path.symlink_metadata() {
            // Another worktree kept in this one: work of its own.
            Ok(m) if m.is_dir() && is_worktree(&path) && !built.uses(&path) => {}
            Ok(m) if m.is_dir() => list_into(&path, &format!("{prefix}{name}/"), built, out)?,
            _ => add(dir, prefix, name, out)?,
        }
    }
    Ok(())
}

/// Add file `name` of `dir` under `prefix`; one that is gone (deleted, still tracked) or is no
/// file (a socket) is none.
fn add(dir: &Path, prefix: &str, name: &str, out: &mut BTreeMap<String, What>) -> io::Result<()> {
    let path = dir.join(name);
    if is_secret(&path) {
        return Ok(());
    }
    let m = match path.symlink_metadata() {
        Ok(m) => m,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    let what = if m.is_symlink() {
        What::Link(utf8(&std::fs::read_link(&path)?)?)
    } else if m.is_file() {
        What::File {
            executable: executable(&m),
        }
    } else {
        return Ok(());
    };
    out.insert(format!("{prefix}{name}"), what);
    Ok(())
}

#[cfg(unix)]
pub(crate) fn executable(m: &std::fs::Metadata) -> bool {
    std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o100 != 0
}

#[cfg(not(unix))]
pub(crate) fn executable(_: &std::fs::Metadata) -> bool {
    false
}

fn utf8(p: &Path) -> io::Result<String> {
    (p.to_str().map(str::to_string)).ok_or_else(|| not_utf8(&p.to_string_lossy()))
}

fn not_utf8(name: &str) -> io::Error {
    let why = format!("{name} is no UTF-8 name: it cannot go to another machine");
    io::Error::new(io::ErrorKind::InvalidData, why)
}

/// Whether `dir` is in a git checkout, its own or a parent's, by what is on disk: a `.git` that is
/// a file (a worktree's, a submodule's) or a repository.
fn in_checkout(dir: &Path) -> bool {
    (dir.ancestors().map(|d| d.join(".git"))).any(|g| g.is_file() || g.join("HEAD").exists())
}

/// What git lists of the kinds `which` in `dir`, by paths in it; `None` if `dir` is in no
/// checkout of its own or a parent's. An error where it is in one that git can't list (another
/// user's, a worktree whose repository is not here, no git): what it ignores would go too.
fn git_files(dir: &Path, which: &[&str]) -> io::Result<Option<Vec<String>>> {
    let run = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["ls-files", "-z"])
        .args(which)
        // A caller inside a git hook has these set, for its own repository.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null())
        .output();
    let listed = match run {
        Ok(o) if o.status.success() => Ok(o),
        Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
        Err(e) => Err(e.to_string()),
    };
    let o = match listed {
        Ok(o) => o,
        Err(_) if !in_checkout(dir) => return Ok(None),
        Err(why) => {
            let why = format!("git cannot say which files it ignores: {why}");
            return Err(io::Error::other(why));
        }
    };
    let names: BTreeSet<&[u8]> = (o.stdout.split(|b| *b == 0))
        .filter(|n| !n.is_empty())
        .collect();
    (names.into_iter())
        .map(|n| match std::str::from_utf8(n) {
            Ok(n) => Ok(n.to_string()),
            Err(_) => Err(not_utf8(&String::from_utf8_lossy(n))),
        })
        .collect::<io::Result<Vec<_>>>()
        .map(Some)
}

/// Those of `paths` (in `root`) that git ignores and does not track. In a plain copy of a project
/// its `.gitignore` files say so too. None where git can't tell.
pub fn ignored_of(root: &Path, paths: &[String]) -> BTreeSet<String> {
    ignored_paths(root, paths).unwrap_or_default()
}

/// A new empty folder, gone again with this.
struct NoRepository(PathBuf);

impl NoRepository {
    fn new() -> io::Result<NoRepository> {
        static MADE: AtomicU64 = AtomicU64::new(0);
        let n = MADE.fetch_add(1, Ordering::Relaxed);
        let at = std::env::temp_dir().join(format!("mmrc-ignore-{}-{n}", std::process::id()));
        std::fs::create_dir(&at)?;
        Ok(NoRepository(at))
    }
}

impl Drop for NoRepository {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn ignored_paths(root: &Path, paths: &[String]) -> io::Result<BTreeSet<String>> {
    // A repository of nothing, by which git reads the ignore files of a folder that is in none.
    let none = (!in_checkout(root)).then(NoRepository::new).transpose()?;
    let git = || {
        let mut c = Command::new("git");
        c.env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .current_dir(root)
            .stderr(Stdio::null());
        c
    };
    let mut c = git();
    if let Some(at) = &none {
        let made = git().args(["init", "-q", "--bare"]).arg(&at.0).output()?;
        if !made.status.success() {
            return Ok(BTreeSet::new());
        }
        c.args(["-c", "core.bare=false", "--work-tree=."]);
        c.arg("--git-dir").arg(&at.0);
    }
    c.args(["check-ignore", "-z", "--stdin"]);
    let mut child = c.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
    let mut to = child.stdin.take().ok_or(io::ErrorKind::BrokenPipe)?;
    let out = std::thread::scope(|s| {
        s.spawn(move || {
            for p in paths {
                if to
                    .write_all(p.as_bytes())
                    .and_then(|()| to.write_all(&[0]))
                    .is_err()
                {
                    break;
                }
            }
        });
        child.wait_with_output()
    })?;
    // It ends with 1 where it ignores none of them.
    Ok((out.stdout.split(|b| *b == 0))
        .filter(|n| !n.is_empty())
        .filter_map(|n| Some(std::str::from_utf8(n).ok()?.to_string()))
        .collect())
}

fn walk(
    dir: &Path,
    prefix: &str,
    built: &Built,
    out: &mut BTreeMap<String, What>,
) -> io::Result<()> {
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let name = utf8(Path::new(&e.file_name()))?;
        let at = e.path();
        let source = || built.holds_source(&at);
        if built.outputs.contains(&at) && !source() {
            continue;
        }
        if e.file_type()?.is_dir() {
            let output = (name == "target" && dir.join("Cargo.toml").is_file())
                || at.join("CACHEDIR.TAG").exists();
            if !NEVER.contains(&name.as_str()) && (!output || source()) {
                walk(&at, &format!("{prefix}{name}/"), built, out)?;
            }
        } else {
            add(dir, prefix, &name, out)?;
        }
    }
    Ok(())
}

/// Whether `path`, named by another machine, stays inside the directory it is joined to, on any
/// system: relative, no `..`, no drive, no `\`, no stream (`a:b`).
pub fn stays_inside(path: &str) -> bool {
    !path.is_empty()
        && !path.contains(['\\', ':', '\0'])
        && path.split('/').all(|c| !matches!(c, "" | "." | ".."))
}

/// Whether a link at `path` that says `to` leads to a place inside the checkout.
pub fn link_stays_inside(path: &str, to: &str) -> bool {
    if to.is_empty() || to.starts_with('/') || to.contains(['\\', ':', '\0']) {
        return false;
    }
    let mut depth = path.split('/').count() - 1;
    for c in to.split('/') {
        match c {
            "" | "." => {}
            ".." if depth == 0 => return false,
            ".." => depth -= 1,
            _ => depth += 1,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Worktrees kept inside a checkout stay out of it, but one the build has a package in.
    #[test]
    fn worktrees_inside_a_checkout_stay() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().canonicalize().unwrap().join("app");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "").unwrap();
        let git = |args: &[&str]| {
            let o = Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output()
                .unwrap();
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        };
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "a"]);
        git(&["worktree", "add", "-q", "trees/one"]);
        let ours = list(&root, &Built::default()).unwrap();
        assert_eq!(ours.keys().collect::<Vec<_>>(), ["src/lib.rs"]);
        let one = root.join("trees/one");
        let built = Built {
            outputs: Vec::new(),
            sources: vec![(one.clone(), one.join("src/lib.rs"))],
        };
        let all = list(&root, &built).unwrap();
        assert!(all.contains_key("trees/one/src/lib.rs"), "{all:?}");
    }

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Dir {
            let d = std::env::temp_dir().join(format!("mmrc-away-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Dir(d)
        }

        fn write(&self, path: &str) {
            let p = self.0.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, path).unwrap();
        }

        fn git(&self, at: &str, args: &[&str]) {
            let o = Command::new("git")
                .arg("-C")
                .arg(self.0.join(at))
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(o.status.success(), "{o:?}");
        }

        fn names(&self) -> Vec<String> {
            self.names_of(&Built::default())
        }

        fn names_of(&self, built: &Built) -> Vec<String> {
            list(&self.0, built).unwrap().into_keys().collect()
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn tokens_that_publish_stay_here() {
        let d = Dir::new("tokens");
        for f in [
            "Cargo.toml",
            ".cargo/config.toml",
            ".cargo/credentials.toml",
        ] {
            d.write(f);
        }
        assert_eq!(d.names(), [".cargo/config.toml", "Cargo.toml"]);
        for (text, left) in [
            (
                "[registry]\ntoken = \"x\"\ndefault = \"mine\"\n",
                "[registry]\ndefault = \"mine\"\n",
            ),
            ("registry.token = \"x\"\njobs = 1\n", "jobs = 1\n"),
            (
                "registries = { crates-io = { token = \"x\" } }\n",
                "registries = { crates-io = {} }\n",
            ),
        ] {
            let got = without_publish_token(text).unwrap();
            assert!(!got.contains('x'), "{got}");
            assert_eq!(got.replace("{ }", "{}"), left);
        }
        // Needed to get packages from there, or no token at all.
        for text in [
            "[registries.mine]\ntoken = \"x\"\n",
            "[build]\njobs = 1\n",
            "no toml [",
        ] {
            assert_eq!(without_publish_token(text), None, "{text}");
        }
        assert!(is_cargo_config(Path::new("/p/.cargo/config.toml")));
        assert!(!is_cargo_config(Path::new("/p/config.toml")));
    }

    #[test]
    fn a_git_checkout_goes_without_what_it_ignores() {
        let d = Dir::new("git");
        for f in [
            "Cargo.toml",
            "Cargo.lock",
            "src/lib.rs",
            "src/a name.rs",
            "gone.rs",
            "target/debug/x",
            ".env",
            ".cargo/config.toml",
            "nested/lib.rs",
            "nested/skip.log",
        ] {
            d.write(f);
        }
        std::fs::write(d.0.join(".gitignore"), "target\n.env\nCargo.lock\n.cargo\n").unwrap();
        std::fs::write(d.0.join("nested/.gitignore"), "*.log\n").unwrap();
        d.git("nested", &["init", "-q"]);
        d.git(".", &["init", "-q"]);
        d.git(".", &["add", "gone.rs", "Cargo.toml"]);
        std::fs::remove_file(d.0.join("gone.rs")).unwrap();
        assert_eq!(
            d.names(),
            [
                ".cargo/config.toml",
                ".gitignore",
                "Cargo.lock",
                "Cargo.toml",
                "nested/.gitignore",
                "nested/lib.rs",
                "src/a name.rs",
                "src/lib.rs",
            ]
        );
    }

    /// A checkout git can't list does not go, as its ignored files would too: a worktree whose
    /// repository is not here. An empty `.git` makes no checkout.
    #[test]
    fn a_checkout_git_can_not_list_stays() {
        let d = Dir::new("unlisted");
        for f in ["Cargo.toml", ".env"] {
            d.write(f);
        }
        std::fs::write(d.0.join(".gitignore"), ".env\n").unwrap();
        std::fs::write(d.0.join(".git"), "gitdir: no-such-repository\n").unwrap();
        let e = list(&d.0, &Built::default()).unwrap_err().to_string();
        assert!(e.contains("which files it ignores"), "{e}");
        std::fs::remove_file(d.0.join(".git")).unwrap();
        std::fs::create_dir(d.0.join(".git")).unwrap();
        assert_eq!(d.names(), [".env", ".gitignore", "Cargo.toml"]);
    }

    #[cfg(unix)]
    #[test]
    fn links_and_modes_go_as_they_are() {
        let d = Dir::new("modes");
        d.write("run.sh");
        d.write("plain");
        std::os::unix::fs::symlink("run.sh", d.0.join("link")).unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(d.0.join("run.sh"), mode).unwrap();
        d.git(".", &["init", "-q"]);
        let l = list(&d.0, &Built::default()).unwrap();
        assert_eq!(l["run.sh"], What::File { executable: true });
        assert_eq!(l["plain"], What::File { executable: false });
        assert_eq!(l["link"], What::Link("run.sh".into()));
    }

    #[test]
    fn a_folder_without_git_goes_without_build_output() {
        let d = Dir::new("plain");
        for f in [
            "Cargo.toml",
            "src/main.rs",
            "src/target/mod.rs",
            "target/x",
            "out/CACHEDIR.TAG",
            "out/y",
        ] {
            d.write(f);
        }
        let mut out = BTreeMap::new();
        walk(&d.0, "", &Built::default(), &mut out).unwrap();
        assert_eq!(
            out.into_keys().collect::<Vec<_>>(),
            ["Cargo.toml", "src/main.rs", "src/target/mod.rs"]
        );
        // A build directory of another name, and a source file in one called `target`.
        let built = Built {
            outputs: vec![d.0.join("src/target")],
            sources: vec![(d.0.clone(), d.0.join("target/x"))],
        };
        let out = list_all(&d.0, &built).unwrap();
        assert_eq!(
            out.into_keys().collect::<Vec<_>>(),
            ["Cargo.toml", "src/main.rs", "target/x"]
        );
        // A package that was generated among the output makes no source of the rest.
        let built = Built {
            outputs: vec![d.0.join("target")],
            sources: vec![(d.0.join("target/gen"), d.0.join("target/gen/lib.rs"))],
        };
        let out = list_all(&d.0, &built).unwrap();
        assert_eq!(
            out.into_keys().collect::<Vec<_>>(),
            ["Cargo.toml", "src/main.rs", "src/target/mod.rs"]
        );
    }

    /// Output that git would add, for want of a `.gitignore`, stays here: where cargo builds, and
    /// what is marked as cargo marks its own; not what git tracks there.
    #[test]
    fn output_git_does_not_ignore_stays() {
        let d = Dir::new("unignored");
        for f in [
            "Cargo.toml",
            "build/target/debug/x",
            "build/target/kept",
            "build/targets.rs",
            "fuzz/target/CACHEDIR.TAG",
            "fuzz/target/debug/x",
            "fixture/CACHEDIR.TAG",
            "fixture/new",
        ] {
            d.write(f);
        }
        d.git(".", &["init", "-q"]);
        d.git(".", &["add", "build/target/kept", "fixture/CACHEDIR.TAG"]);
        let built = Built {
            outputs: vec![d.0.join("build/target"), d.0.clone()],
            sources: Vec::new(),
        };
        assert_eq!(
            d.names_of(&built),
            [
                "Cargo.toml",
                "build/target/kept",
                "build/targets.rs",
                "fixture/CACHEDIR.TAG",
                "fixture/new",
            ]
        );
    }

    /// `target` as a link to another disk: a pattern `target/` doesn't ignore it, and no copy may
    /// have a link that leads out.
    #[cfg(unix)]
    #[test]
    fn a_link_to_where_cargo_builds_stays() {
        let d = Dir::new("linked");
        d.write("Cargo.toml");
        std::os::unix::fs::symlink("/elsewhere", d.0.join("target")).unwrap();
        let built = Built {
            outputs: vec![d.0.join("target")],
            sources: Vec::new(),
        };
        let all = list_all(&d.0, &built).unwrap();
        assert_eq!(all.into_keys().collect::<Vec<_>>(), ["Cargo.toml"]);
        d.git(".", &["init", "-q"]);
        assert_eq!(d.names_of(&built), ["Cargo.toml"]);
    }

    /// A submodule that isn't checked out is an empty directory, in which git lists `./`.
    #[test]
    fn a_submodule_that_is_not_checked_out_has_no_files() {
        let d = Dir::new("submodule");
        d.write("Cargo.toml");
        std::fs::create_dir_all(d.0.join("deps/sub")).unwrap();
        d.git(".", &["init", "-q"]);
        let link = "160000,0123456789012345678901234567890123456789,deps/sub";
        d.git(".", &["update-index", "--add", "--cacheinfo", link]);
        assert_eq!(d.names(), ["Cargo.toml"]);
    }

    #[test]
    fn no_path_or_link_leads_out_of_the_copy() {
        for ok in ["a", "a/b.rs", ".cargo/config.toml", "a..b/c"] {
            assert!(stays_inside(ok), "{ok}");
        }
        for bad in [
            "",
            "/a",
            "../a",
            "a/../../b",
            "a//b",
            "C:/a",
            "a\\b",
            "a/./b",
            "a:s",
        ] {
            assert!(!stays_inside(bad), "{bad}");
        }
        assert!(link_stays_inside("a/b/l", "../../c"));
        assert!(link_stays_inside("l", "a/../b"));
        for (at, to) in [
            ("l", "../x"),
            ("a/l", "../../x"),
            ("l", "/etc"),
            ("l", "C:/x"),
        ] {
            assert!(!link_stays_inside(at, to), "{at} {to}");
        }
    }

    /// A link out of the project takes along what it leads to, and leads there in the copy; one
    /// to a folder with too much in it, to a token or to nothing does not go.
    #[cfg(unix)]
    #[test]
    fn a_link_out_of_the_project_takes_along_what_it_leads_to() {
        let td = tempfile::tempdir().unwrap();
        let at = td.path().canonicalize().unwrap();
        let (app, docs) = (at.join("work/app"), at.join("docs"));
        for d in [&app, &docs.join("in"), &at.join(".cargo")] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(docs.join("in/a.md"), "a").unwrap();
        std::fs::write(at.join(".cargo/credentials.toml"), "t").unwrap();
        std::os::unix::fs::symlink("/etc", docs.join("away")).unwrap();
        let link = |to: &Path| linked(&app.join("l"), to.to_str().unwrap(), &Built::default());
        let plain = What::File { executable: false };
        let l = link(&docs).unwrap().unwrap();
        assert_eq!(l.link, What::Link("../../docs".into()));
        assert_eq!(
            l.files,
            BTreeMap::from([(docs.join("in/a.md"), plain.clone())])
        );
        assert!(link_stays_inside(
            &mirrored(&app.join("l")).unwrap(),
            "../../docs"
        ));
        let l = link(&docs.join("in/a.md")).unwrap().unwrap();
        assert_eq!(l.link, What::Link("../../docs/in/a.md".into()));
        assert_eq!(l.files, BTreeMap::from([(docs.join("in/a.md"), plain)]));
        assert_eq!(link(&at.join("nothing")).unwrap(), None);
        assert_eq!(link(&at.join(".cargo/credentials.toml")).unwrap(), None);
        assert_eq!(
            link(Path::new("/")).unwrap(),
            None,
            "the home folder is in it"
        );
        let big = std::fs::File::create(docs.join("big")).unwrap();
        big.set_len(LINKED_BYTES + 1).unwrap();
        assert_eq!(link(&docs).unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_path_in_the_copy_has_no_root() {
        assert_eq!(mirrored(Path::new("/a/b c")).unwrap(), "a/b c");
    }
}
