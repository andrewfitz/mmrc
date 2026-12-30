//! Fast development builds (`mmrc dev fast`): what cargo builds in its `debug` dir (`cargo
//! build`, `check`, `clippy`, `test`, `run`) is compiled for the shortest wait, whatever the
//! project's profile says:
//! - rustc's front end runs on several threads, as many as there are free cores: they take
//!   their cores from the machine's jobserver, like rustc's code generation;
//! - the workspace's own crates are compiled at `opt-level=0`, but for the packages whose tests
//!   run for so long that a level up is faster in all ([`Raised`]). Dependencies keep their level: they
//!   are compiled once and run often. So does a crate the project gives a level of its own
//!   (`[profile.dev.package.<crate>]`): it has a reason ([`Project`]);
//! - debug info holds the lines backtraces need, not every variable and type;
//! - every command of a workspace builds its crates with one feature set ([`crate::features`]).
//!
//! Every part can be set or kept as the project has it, for the machine, a directory, a build
//! or a crate ([`Mode::parse`]). Release builds, and every profile with a dir of its own, are
//! never touched.
//!
//! The compiler is the project's own. A stable rustc has the threads behind an unstable flag,
//! which only `RUSTC_BOOTSTRAP` opens; with it goes `-Zallow-features=`, so the compiler
//! refuses unstable features as before.
//!
//! Several threads number what they find in the order they find it, so two such compiles of one
//! crate can differ in their metadata, and in the crate's hash with it: each is a good compile,
//! but what was built against one doesn't fit the other. One thread writes the same every time.
//! So whoever is given a crate's metadata before its compile is over and safe gets one that can
//! be written again ([`several_threads`]): a compile that is lost then is done over with one
//! thread, for the same metadata.

use crate::args::{self, RustcArgs};
use crate::choices::Choice;
use crate::envutil::lookup;
use crate::key::Roots;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

/// This machine's choices.
pub type Book = crate::choices::Choices<Mode>;

/// What a compile with threads has on its command line and in its key, whichever machine runs
/// it: one thread, in a spelling no build uses. Right before rustc starts, [`with_threads`] puts
/// in the threads there are cores for.
const THREADS: &str = "-Zthreads=01";

/// The most front-end threads of one compile: more make it hardly shorter.
const MOST_THREADS: usize = 8;

/// The minor version of the first rustc 1.x trusted with threads.
const FIRST_WITH_THREADS: u64 = 88;

/// How development builds are compiled.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum Mode {
    /// As cargo asks.
    #[default]
    Off,
    /// For the shortest wait.
    Fast(Settings),
}

/// The parts of [`Mode::Fast`] that were set; the rest is as `mmrc dev fast` has it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    /// `opt-level`: the workspace's own crates'.
    opt: Option<Level>,
    /// `opt-level.<crate>`: one crate's, a dependency's too.
    crates: BTreeMap<String, Level>,
    /// `debug`: the debug info of every crate.
    debug: Option<Level>,
    /// `threads`.
    threads: Option<bool>,
    /// `features`: `workspace` (true), or `keep`.
    features: Option<bool>,
}

/// A value of a profile's setting.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Level {
    /// As the project has it.
    Keep,
    To(String),
}

const OPT_LEVELS: [&str; 6] = ["0", "1", "2", "3", "s", "z"];
const DEBUG_LEVELS: [&str; 5] = [
    "0",
    "line-directives-only",
    "line-tables-only",
    "limited",
    "full",
];

impl Level {
    fn parse(name: &str, value: &str, levels: &[&str]) -> Result<Level, String> {
        // Cargo's numbers for debug info.
        let value = match (name, value) {
            ("debug", "none" | "false") => "0",
            ("debug", "1") => "limited",
            ("debug", "2" | "true") => "full",
            _ => value,
        };
        if value == "keep" {
            Ok(Level::Keep)
        } else if levels.contains(&value) {
            Ok(Level::To(value.into()))
        } else {
            Err(format!(
                "{name}={value}: give {} or keep",
                levels.join(", ")
            ))
        }
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Level::Keep => "keep",
            Level::To(l) => l,
        })
    }
}

impl Choice for Mode {
    const FILE: &'static str = "dev.json";
    const ENV: &'static str = "MMRC_DEV";
    const NAME: &'static str = "dev";

    fn more(dir: &Path) -> String {
        (Raised::load(dir).packages.iter())
            .map(|(name, p)| format!("{name} {p}\n"))
            .collect()
    }

    /// `off`, or `fast` and any of these, with spaces or commas between:
    /// - `opt-level=<0|1|2|3|s|z|keep>`: the workspace's own crates (0);
    /// - `opt-level.<crate>=<the same>`: one crate, whatever it belongs to;
    /// - `debug=<0|line-tables-only|limited|full|keep>`: debug info (at most line-tables-only);
    /// - `threads=<on|off>`: the front end's threads (on);
    /// - `features=<workspace|keep>`: one feature set for the workspace ([`crate::features`]), or
    ///   those of the packages a command names (workspace).
    fn parse(s: &str) -> Result<Mode, String> {
        let mut words = s.split([' ', ',']).filter(|w| !w.is_empty());
        match words.next() {
            Some("off") => match words.next() {
                None => return Ok(Mode::Off),
                Some(w) => return Err(format!("{w}: `off` takes no settings")),
            },
            Some("fast") => {}
            Some(w) => return Err(format!("{w:?}: give fast, off or default")),
            None => return Err("give fast, off or default".into()),
        }
        let mut set = Settings::default();
        for w in words {
            let (name, value) = w
                .split_once('=')
                .ok_or_else(|| format!("{w}: give <setting>=<value>"))?;
            match name {
                "opt-level" => set.opt = Some(Level::parse(name, value, &OPT_LEVELS)?),
                "debug" => set.debug = Some(Level::parse(name, value, &DEBUG_LEVELS)?),
                "threads" => {
                    set.threads = Some(match value {
                        "on" => true,
                        "off" => false,
                        _ => return Err(format!("{w}: give on or off")),
                    })
                }
                "features" => {
                    set.features = Some(match value {
                        "workspace" => true,
                        "keep" => false,
                        _ => return Err(format!("{w}: give workspace or keep")),
                    })
                }
                _ => match name.strip_prefix("opt-level.") {
                    Some(krate)
                        if !krate.is_empty()
                            && (krate.chars()).all(|c| c.is_alphanumeric() || "-_".contains(c)) =>
                    {
                        let level = Level::parse(name, value, &OPT_LEVELS)?;
                        // As rustc has the crate's name.
                        set.crates.insert(krate.replace('-', "_"), level);
                    }
                    _ => {
                        return Err(format!(
                            "{name}: the settings are opt-level, opt-level.<crate>, debug, \
                             threads and features"
                        ));
                    }
                },
            }
        }
        Ok(Mode::Fast(set))
    }

    fn explain(&self) -> String {
        let Mode::Fast(set) = self else {
            return "development builds are compiled as cargo asks".into();
        };
        let threads = match set.threads {
            Some(false) => "one front-end thread",
            _ => "front-end threads on free cores",
        };
        let opt = match &set.opt {
            None => "workspace crates at opt-level 0 or, where tests run long, 1".into(),
            Some(Level::Keep) => "workspace crates at their own opt-level".into(),
            Some(l) => format!("workspace crates at opt-level {l}"),
        };
        let debug = match &set.debug {
            None => "debug info for backtraces only".into(),
            Some(Level::Keep) => "debug info as the project has it".into(),
            Some(Level::To(l)) if l == "0" => "no debug info".into(),
            Some(l) => format!("debug info: {l}"),
        };
        let features = match set.features {
            Some(false) => "features as each command picks them",
            _ => "one feature set for the whole workspace",
        };
        let mut s = format!("development builds have {threads}, {opt}, {debug}, {features}");
        for (krate, l) in &set.crates {
            s.push_str(&match l {
                Level::Keep => format!(", {krate} at its own opt-level"),
                l => format!(", {krate} at opt-level {l}"),
            });
        }
        s.push_str("; release builds are untouched");
        s
    }
}

impl fmt::Display for Mode {
    /// What [`Mode::parse`] reads.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Mode::Fast(set) = self else {
            return f.write_str("off");
        };
        f.write_str("fast")?;
        if let Some(l) = &set.opt {
            write!(f, " opt-level={l}")?;
        }
        for (krate, l) in &set.crates {
            write!(f, " opt-level.{krate}={l}")?;
        }
        if let Some(l) = &set.debug {
            write!(f, " debug={l}")?;
        }
        if let Some(on) = set.threads {
            write!(f, " threads={}", if on { "on" } else { "off" })?;
        }
        if let Some(on) = set.features {
            write!(f, " features={}", if on { "workspace" } else { "keep" })?;
        }
        Ok(())
    }
}

impl Mode {
    /// Whether a workspace's builds all have its one feature set ([`crate::features`]).
    pub(crate) fn one_feature_set(&self) -> bool {
        matches!(self, Mode::Fast(set) if set.features != Some(false))
    }
}

impl TryFrom<String> for Mode {
    type Error = String;
    fn try_from(s: String) -> Result<Mode, String> {
        Mode::parse(&s)
    }
}

impl From<Mode> for String {
    fn from(m: Mode) -> String {
        m.to_string()
    }
}

impl Book {
    /// What a switch turns the machine's fast mode on to: as it is, or as it last was, with its
    /// settings.
    pub fn fast(&self) -> Mode {
        [&self.machine, &self.before]
            .into_iter()
            .flatten()
            .find(|m| matches!(m, Mode::Fast(_)))
            .cloned()
            .unwrap_or(Mode::Fast(Settings::default()))
    }
}

/// What the mode adds to a compile.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Added {
    /// At the end of the command line, where they win over cargo's.
    pub args: Vec<String>,
    /// The compile needs `RUSTC_BOOTSTRAP=1`.
    pub unlock: bool,
}

/// What `mode` adds to compile `a` (its `roots`, environment `env`), by a rustc of `release`
/// (`rustc -vV`'s `release:`). Nothing outside cargo's `debug` dir.
pub fn added(
    mode: &Mode,
    a: &RustcArgs,
    roots: &Roots,
    env: &[(String, String)],
    release: Option<&str>,
    state_dir: &Path,
) -> Added {
    let project = || Project::of(roots.src.as_deref(), env);
    let raised = || {
        lookup(env, "CARGO_PKG_NAME")
            .is_some_and(|p| Raised::load(state_dir).packages.contains_key(p))
    };
    added_in(mode, a, roots, env, release, project, raised)
}

fn added_in(
    mode: &Mode,
    a: &RustcArgs,
    roots: &Roots,
    env: &[(String, String)],
    release: Option<&str>,
    project: impl FnOnce() -> Project,
    raised: impl FnOnce() -> bool,
) -> Added {
    let mut out = Added::default();
    let Mode::Fast(set) = mode else {
        return out;
    };
    if !in_debug_dir(a, roots) {
        return out;
    }
    let codegen = args::flag_values(&a.argv, &["-C", "--codegen"]);
    let last = |name: &str| {
        codegen
            .iter()
            .rev()
            .find_map(|v| v.strip_prefix(name)?.strip_prefix('='))
    };
    let mut add = |option: String| out.args.extend(["-C".to_string(), option]);

    let project = project();
    let has = last("opt-level").unwrap_or("0");
    if let Some(level) = opt_level(set, a, roots, env, has, &project, raised)
        && level != has
    {
        add(format!("opt-level={level}"));
        // Unset, the checks follow the level: they stay what the project's level made them.
        if last("debug-assertions").is_none() && (level == "0") != (has == "0") {
            let on = has == "0";
            add(format!(
                "debug-assertions={}",
                if on { "on" } else { "off" }
            ));
        }
    }

    let set_by_build = lookup(env, "CARGO_PROFILE_DEV_DEBUG").is_some();
    match &set.debug {
        Some(Level::To(l)) => add(format!("debuginfo={}", rustc_debug(l))),
        Some(Level::Keep) => {}
        // `-g`, or a level above the lines.
        None if a.debuginfo
            && !set_by_build
            && !project.debug_named
            && !matches!(
                last("debuginfo"),
                Some("line-tables-only" | "line-directives-only")
            ) =>
        {
            add("debuginfo=line-tables-only".into())
        }
        None => {}
    }

    if set.threads.unwrap_or(true)
        && release.is_some_and(has_threads)
        // The build has its own mind about unstable flags; and a stable rustc must go on
        // refusing them.
        && args::flag_values(&a.argv, &["-Z"]).is_empty()
    {
        out.args.push(THREADS.into());
        let nightly = release.is_some_and(is_nightly);
        if !nightly && lookup(env, "RUSTC_BOOTSTRAP").is_none() {
            out.args.push("-Zallow-features=".into());
            out.unlock = true;
        }
    }
    out
}

/// `<state dir>/<RAISED_FILE>`: [`Raised`], which the daemon writes and wrappers read.
pub const RAISED_FILE: &str = "dev-raised.json";

/// The workspace packages compiled a level up, as their tests run for longer at 0 than that saves
/// (measured: [`crate::daemon::levels`]).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Raised {
    pub packages: BTreeMap<String, RaisedPackage>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RaisedPackage {
    /// Tried now, to see what it takes.
    pub trial: bool,
    /// How much less its compiles and runs take together, of 1.
    pub less: Option<f64>,
}

impl fmt::Display for RaisedPackage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.trial, self.less) {
            (true, _) => f.write_str("is tried a level up: its tests run long"),
            (_, Some(less)) => write!(
                f,
                "is compiled a level up: compiles and tests take {:.0}% less in all",
                less * 100.0
            ),
            _ => f.write_str("is compiled a level up, for the tests of a package that uses it"),
        }
    }
}

impl Raised {
    /// That of state dir `dir`; none if it can't be read.
    pub fn load(dir: &Path) -> Raised {
        std::fs::read(dir.join(RAISED_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Written aside and renamed: a wrapper never reads half of it.
    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        let tmp = dir.join(format!(".{RAISED_FILE}.{}", std::process::id()));
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)
            .and_then(|()| std::fs::rename(&tmp, dir.join(RAISED_FILE)))
            .inspect_err(|_| {
                let _ = std::fs::remove_file(&tmp);
            })
    }
}

/// What a project's manifest says of its development profiles, for one package of it.
#[derive(Debug, Default, PartialEq, Eq)]
struct Project {
    /// The `opt-level` of the dev and the test profile: a crate at another level was given it by
    /// name, or as a dependency.
    levels: Vec<String>,
    /// A `[profile.<dev or test>.package.<this one>]` has an `opt-level`, a `debug`.
    level_named: bool,
    debug_named: bool,
}

impl Project {
    /// That of the workspace at `src` for the package `env` names. A manifest that can't be read
    /// says nothing.
    fn of(src: Option<&Path>, env: &[(String, String)]) -> Project {
        let doc = src
            .and_then(|s| std::fs::read_to_string(s.join("Cargo.toml")).ok())
            .and_then(|t| t.parse::<toml::Table>().ok())
            .unwrap_or_default();
        Project::parse(&doc, lookup(env, "CARGO_PKG_NAME"), env)
    }

    fn parse(doc: &toml::Table, package: Option<&str>, env: &[(String, String)]) -> Project {
        let profile = |name: &str| doc.get("profile")?.get(name)?.as_table();
        let level = |t: Option<&toml::Table>| match t?.get("opt-level")? {
            toml::Value::Integer(n) => Some(n.to_string()),
            v => v.as_str().map(str::to_string),
        };
        let set = |var| lookup(env, var).map(str::to_string);
        let dev = set("CARGO_PROFILE_DEV_OPT_LEVEL")
            .or_else(|| level(profile("dev")))
            .unwrap_or_else(|| "0".into());
        let test = set("CARGO_PROFILE_TEST_OPT_LEVEL").or_else(|| level(profile("test")));
        let named = |key: &str| {
            ["dev", "test"].iter().any(|p| {
                let packages = profile(p).and_then(|t| t.get("package")?.as_table());
                (packages.into_iter().flatten()).any(|(spec, t)| {
                    package.is_some_and(|n| names(spec, n)) && t.get(key).is_some()
                })
            })
        };
        Project {
            levels: [Some(dev), test].into_iter().flatten().collect(),
            level_named: named("opt-level"),
            debug_named: named("debug"),
        }
    }
}

/// Whether package id spec `spec` (`name`, `name@1.2`, `<url>#name@1.2`) is of package `name`.
fn names(spec: &str, name: &str) -> bool {
    let (url, last) = match spec.rsplit_once('#') {
        Some((url, f)) => (Some(url), f),
        None if spec.contains("://") => (Some(spec), ""),
        None => (None, spec),
    };
    let last = last.split(['@', ':']).next().unwrap_or_default();
    // `<url>#1.2`, or no fragment: the name is the URL's last part.
    if url.is_some() && (last.is_empty() || last.starts_with(|c: char| c.is_ascii_digit())) {
        return url.and_then(|u| u.trim_end_matches('/').rsplit('/').next()) == Some(name);
    }
    last == name
}

/// The level `set` gives compile `a` of `project`, which cargo gave the level `has`; `None`: its
/// own.
fn opt_level<'a>(
    set: &'a Settings,
    a: &RustcArgs,
    roots: &Roots,
    env: &[(String, String)],
    has: &str,
    project: &Project,
    raised: impl FnOnce() -> bool,
) -> Option<&'a str> {
    let named = a.crate_name.as_deref().and_then(|n| set.crates.get(n));
    let level = match named {
        Some(l) => l,
        // Not a dependency's, nor what runs inside a build: a proc macro runs in every compile
        // that uses it.
        None if roots.src.is_none() || runs_in_builds(a) => return None,
        // The project chose this one's.
        None if project.level_named || !project.levels.iter().any(|l| l == has) => return None,
        None => match &set.opt {
            Some(l) => l,
            None if lookup(env, "CARGO_PROFILE_DEV_OPT_LEVEL").is_some() => return None,
            // Its own level, or the first that optimizes.
            None if raised() => return (has == "0").then_some("1"),
            None => return Some("0"),
        },
    };
    match level {
        Level::Keep => None,
        Level::To(l) => Some(l),
    }
}

/// The level compile `a` is made at, if [`Raised`] may have a say in it: a workspace crate's, in
/// cargo's `debug` dir, but for what runs inside builds.
pub fn level_to_choose(a: &RustcArgs, roots: &Roots) -> Option<String> {
    if roots.src.is_none() || runs_in_builds(a) || !in_debug_dir(a, roots) {
        return None;
    }
    let level = args::flag_values(&a.argv, &["-C", "--codegen"])
        .iter()
        .rev()
        .find_map(|v| v.strip_prefix("opt-level=").map(str::to_string));
    Some(level.unwrap_or_else(|| "0".into()))
}

/// A proc macro or a build script.
fn runs_in_builds(a: &RustcArgs) -> bool {
    a.crate_types.contains(&args::CrateType::ProcMacro)
        || (a.crate_name.as_deref()).is_some_and(|n| n.starts_with("build_script_"))
}

/// Whether `a` writes into cargo's `debug` dir: the dev and test profiles'.
fn in_debug_dir(a: &RustcArgs, roots: &Roots) -> bool {
    let (Some(out), Some(target)) = (&a.out_dir, &roots.target) else {
        return false;
    };
    let out = crate::key::lexical(&a.cwd.join(out));
    crate::incremental::dir_for(&out, target)
        .and_then(|d| Some(d.parent()?.file_name()? == "debug"))
        .unwrap_or(false)
}

/// Debug info level `l` as rustc takes it.
fn rustc_debug(l: &str) -> &str {
    match l {
        "limited" => "1",
        "full" => "2",
        l => l,
    }
}

/// Whether a rustc of `release` is trusted with threads ([`FIRST_WITH_THREADS`]).
fn has_threads(release: &str) -> bool {
    let mut parts = release.split(['.', '-']).map(|p| p.parse::<u64>());
    match (parts.next(), parts.next()) {
        (Some(Ok(major)), Some(Ok(minor))) => (major, minor) >= (1, FIRST_WITH_THREADS),
        _ => false,
    }
}

/// Whether a rustc of `release` takes unstable flags without being asked to.
fn is_nightly(release: &str) -> bool {
    release.ends_with("-nightly") || release.ends_with("-dev")
}

/// `argv` with a front-end thread for each of the `free` cores, besides the compile's own.
/// `None` if it stays as it is: no core is free (threads that only wait for one make a compile
/// longer), or the mode gave it no threads.
pub fn with_threads<S>(argv: &[S], free: usize) -> Option<Vec<S>>
where
    S: Clone + PartialEq<str> + From<String>,
{
    let at = argv.iter().rposition(|a| *a == *THREADS)?;
    let n = (free + 1).min(MOST_THREADS);
    (n > 1).then(|| {
        let mut argv = argv.to_vec();
        argv[at] = format!("-Zthreads={n}").into();
        argv
    })
}

/// Whether a rustc with `args` runs its front end on several threads (mmrc's or the build's
/// own `-Zthreads`): compiling again may give other metadata, and another crate hash.
pub fn several_threads<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> bool {
    let mut z = false;
    let mut last = None;
    for a in args {
        let a = a.as_ref().to_str().unwrap_or_default();
        let opt = if z { Some(a) } else { a.strip_prefix("-Z") };
        z = !z && a == "-Z";
        if let Some(n) = opt.and_then(|o| o.strip_prefix("threads=")) {
            last = Some(n.parse() != Ok(1));
        }
    }
    last == Some(true)
}

/// The mode of a build with environment `env`, run in `cwd` with target dir `target`, from the
/// choices in state dir `dir`. A dependency's compile runs in the dependency's own dir, so
/// cargo's (process `cargo`) counts too.
pub fn mode_of(
    dir: &Path,
    env: &[(String, String)],
    cwd: &Path,
    target: Option<&Path>,
    cargo: u32,
) -> Mode {
    // Choices that can't be read are none; `mmrc dev` says so.
    let book = Book::load(&dir.join(Mode::FILE)).unwrap_or_default();
    let dirs = if book.dirs.is_empty() {
        Vec::new()
    } else {
        let cargo = crate::farm::progress::cwd_of(cargo);
        [Some(cwd), target, cargo.as_deref()]
            .into_iter()
            .flatten()
            .map(|d| crate::placement::rule::canonical(d, cwd))
            .collect()
    };
    book.resolve(lookup(env, Mode::ENV), &dirs, None).0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fast(s: &str) -> Mode {
        Mode::parse(&format!("fast {s}")).unwrap()
    }

    /// What `mode` adds to a compile of a workspace crate `app` with `extra`, by rustc `release`.
    fn on(mode: &Mode, out: &str, extra: &[&str], env: &[(&str, &str)], release: &str) -> Added {
        let mut v = vec!["--crate-name", "app", "src/lib.rs", "--out-dir", out];
        v.extend_from_slice(extra);
        let a = args::parse(&crate::test_util::os(&v), Path::new("/w")).unwrap();
        let env: Vec<_> = (env.iter())
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let roots = Roots {
            // Known by a file of cargo's in it.
            target: Some("/w/target".into()),
            ..Roots::of(&a, &env)
        };
        // Its dev profile at 1, its test profile at 0.
        let doc = "[profile.dev]\nopt-level = 1\n[profile.test]\nopt-level = 0\n";
        let project = || Project::parse(&doc.parse().unwrap(), Some("app"), &env);
        added_in(mode, &a, &roots, &env, Some(release), project, || false)
    }

    /// The arguments alone, for a stable rustc.
    fn args_of(mode: &Mode, extra: &[&str]) -> String {
        on(mode, "/w/target/debug/deps", extra, &[], "1.100.1")
            .args
            .join(" ")
    }

    const UNLOCKED: &str = "-Zthreads=01 -Zallow-features=";

    #[test]
    fn modes_parse_and_print() {
        for s in [
            "off",
            "fast",
            "fast opt-level=1",
            "fast opt-level=keep opt-level.app_core=2 debug=full threads=off",
        ] {
            let m = Mode::parse(s).unwrap();
            assert_eq!(m.to_string(), s);
            let kept = serde_json::to_string(&m).unwrap();
            assert_eq!(serde_json::from_str::<Mode>(&kept).unwrap(), m);
        }
        assert_eq!(
            Mode::parse("fast,debug=2,opt-level.app-core=3").unwrap(),
            Mode::parse("fast opt-level.app_core=3 debug=full").unwrap()
        );
        for bad in [
            "",
            "on",
            "off debug=0",
            "fast opt-level=9",
            "fast opt-level",
            "fast debug=lots",
            "fast threads=4",
            "fast linker=mold",
            "fast opt-level.=1",
            "fast opt-level.a\u{1b}[2J=1",
        ] {
            assert!(Mode::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn own_crates_are_not_optimized_and_keep_their_checks() {
        let m = fast("");
        // Cargo says so when a raised level keeps the checks, and nothing when it doesn't.
        assert_eq!(
            args_of(&m, &["-C", "opt-level=1", "-C", "debug-assertions=on"]),
            format!("-C opt-level=0 {UNLOCKED}")
        );
        assert_eq!(
            args_of(&m, &["-C", "opt-level=1"]),
            format!("-C opt-level=0 -C debug-assertions=off {UNLOCKED}")
        );
        assert_eq!(args_of(&m, &[]), UNLOCKED);
        assert_eq!(
            args_of(&fast("opt-level=1"), &[]),
            format!("-C opt-level=1 -C debug-assertions=on {UNLOCKED}")
        );
        assert_eq!(
            args_of(&fast("opt-level=keep"), &["-C", "opt-level=1"]),
            UNLOCKED
        );
        assert_eq!(
            args_of(&fast("opt-level.app=3"), &["-C", "opt-level=1"]),
            format!("-C opt-level=3 {UNLOCKED}")
        );
        // Proc macros run in every compile that uses them.
        assert_eq!(
            args_of(&m, &["--crate-type", "proc-macro", "-C", "opt-level=3"]),
            UNLOCKED
        );
        // The build's own variable wins over the default, not over a setting.
        let env = [("CARGO_PROFILE_DEV_OPT_LEVEL", "2")];
        let two = ["-C", "opt-level=2"];
        let dir = "/w/target/debug/deps";
        assert_eq!(on(&m, dir, &two, &env, "1.100.1").args.len(), 2);
        let one = on(&fast("opt-level=1"), dir, &two, &env, "1.100.1");
        assert_eq!(one.args[1], "opt-level=1");
    }

    /// A crate the project names keeps the level it was given, as does one whose level is not the
    /// profile's (a path dependency under `package."*"`); only a setting for the crate wins.
    #[test]
    fn a_projects_own_choice_for_a_crate_stays() {
        let project = |doc: &str| Project::parse(&doc.parse().unwrap(), Some("app"), &[]);
        let level = |mode: &Mode, doc: &str, has: &str| {
            let v = [
                "--crate-name",
                "app",
                "src/lib.rs",
                "--out-dir",
                "/w/target/debug/deps",
            ];
            let opt = format!("opt-level={has}");
            let v = [
                &v[..],
                &["-C", &opt, "-C", "debuginfo=2", "-C", "debug-assertions=on"],
            ]
            .concat();
            let a = args::parse(&crate::test_util::os(&v), Path::new("/w")).unwrap();
            let roots = Roots {
                target: Some("/w/target".into()),
                ..Roots::of(&a, &[])
            };
            added_in(mode, &a, &roots, &[], None, || project(doc), || false)
                .args
                .join(" ")
        };
        let lines = "-C debuginfo=line-tables-only";
        let low = format!("-C opt-level=0 {lines}");
        let m = fast("");
        assert_eq!(level(&m, "[profile.dev]\nopt-level = \"s\"", "s"), low);
        assert_eq!(level(&m, "[profile.test]\nopt-level = 2", "2"), low);
        for spec in [
            "app",
            "'app@1.2'",
            "'path+file:///w/app#1.2.0'",
            "'path+file:///w/x#app@1.0'",
        ] {
            let doc = format!(
                "[profile.dev]\nopt-level = 3\n[profile.dev.package.{spec}]\nopt-level = 3"
            );
            assert_eq!(level(&m, &doc, "3"), lines, "{spec}");
        }
        let star = "[profile.dev.package.\"*\"]\nopt-level = 3";
        assert_eq!(level(&m, star, "3"), lines);
        assert_eq!(level(&fast("opt-level=1"), star, "3"), lines);
        assert_eq!(
            level(&fast("opt-level.app=1"), star, "3"),
            format!("-C opt-level=1 {lines}")
        );
        let debug = "[profile.dev]\nopt-level = 1\n[profile.dev.package.app]\ndebug = true";
        assert_eq!(level(&m, debug, "1"), "-C opt-level=0");
        assert_eq!(
            level(
                &m,
                "[profile.dev.package.app-core]\nopt-level = 0\n[profile.dev]\nopt-level = 1",
                "1"
            ),
            low
        );
    }

    /// Only what nobody chose a level for: a raised package has its own level, or 1.
    #[test]
    fn a_raised_package_has_its_own_level_or_the_first() {
        let level = |mode: &Mode, has: &str, doc: &str, raised: bool| {
            let opt = format!("opt-level={has}");
            let out = ["--out-dir", "/w/target/debug/deps", "-C", &opt];
            let v = [&["--crate-name", "app", "src/lib.rs"], &out[..]].concat();
            let a = args::parse(&crate::test_util::os(&v), Path::new("/w")).unwrap();
            let roots = Roots {
                target: Some("/w/target".into()),
                ..Roots::of(&a, &[])
            };
            let project = Project::parse(&doc.parse().unwrap(), Some("app"), &[]);
            let add = added_in(mode, &a, &roots, &[], None, || project, || raised);
            let last = add
                .args
                .iter()
                .rev()
                .find_map(|v| v.strip_prefix("opt-level="));
            last.unwrap_or(has).to_string()
        };
        let m = fast("");
        let two = "[profile.dev]\nopt-level = 2";
        assert_eq!(level(&m, "0", "", false), "0");
        assert_eq!(level(&m, "0", "", true), "1");
        assert_eq!(level(&m, "2", two, false), "0");
        assert_eq!(level(&m, "2", two, true), "2");
        assert_eq!(level(&fast("opt-level=0"), "2", two, true), "0");
        assert_eq!(level(&fast("opt-level.app=3"), "2", two, true), "3");
        let named = "[profile.dev.package.app]\nopt-level = 0";
        assert_eq!(level(&m, "0", named, true), "0");
    }

    #[test]
    fn debug_info_is_lowered_never_raised() {
        let m = fast("");
        let lines = format!("-C debuginfo=line-tables-only {UNLOCKED}");
        assert_eq!(args_of(&m, &["-C", "debuginfo=2"]), lines);
        assert_eq!(args_of(&m, &["-g"]), lines);
        for less in ["0", "line-tables-only", "line-directives-only"] {
            let given = format!("debuginfo={less}");
            assert_eq!(args_of(&m, &["-C", &given]), UNLOCKED);
        }
        assert_eq!(args_of(&m, &[]), UNLOCKED);
        assert_eq!(
            args_of(&fast("debug=keep"), &["-C", "debuginfo=2"]),
            UNLOCKED
        );
        assert_eq!(
            args_of(&fast("debug=full"), &[]),
            format!("-C debuginfo=2 {UNLOCKED}")
        );
    }

    #[test]
    fn threads_only_where_the_compiler_and_the_build_allow() {
        let dir = "/w/target/debug/deps";
        let m = fast("");
        let got = |extra: &[&str], env: &[(&str, &str)], r: &str| {
            let a = on(&m, dir, extra, env, r);
            (a.args.join(" "), a.unlock)
        };
        assert_eq!(got(&[], &[], "1.100.1"), (UNLOCKED.into(), true));
        // A nightly needs no key, and its code may use what it likes.
        assert_eq!(got(&[], &[], "1.102.0-nightly"), (THREADS.into(), false));
        let own = [("RUSTC_BOOTSTRAP", "1")];
        assert_eq!(got(&[], &own, "1.100.1"), (THREADS.into(), false));
        // A stable rustc goes on refusing the build's own unstable flags.
        assert_eq!(
            got(&["-Zunpretty=mir"], &[], "1.100.1"),
            (String::new(), false)
        );
        assert_eq!(got(&[], &[], "1.70.0"), (String::new(), false));
        assert_eq!(args_of(&fast("threads=off"), &[]), "");
    }

    #[test]
    fn only_the_debug_dir() {
        let m = fast("opt-level=0 debug=0");
        let opt = ["-C", "opt-level=3"];
        for out in ["/w/target/release/deps", "/w/target/dist/deps", "/w/out"] {
            assert_eq!(on(&m, out, &opt, &[], "1.100.1"), Added::default(), "{out}");
        }
        for out in [
            "/w/target/debug/deps",
            "/w/target/x86_64-unknown-linux-gnu/debug/deps",
        ] {
            assert!(on(&m, out, &opt, &[], "1.100.1").unlock, "{out}");
        }
        assert_eq!(
            on(&Mode::Off, "/w/target/debug/deps", &opt, &[], "1.100.1"),
            Added::default()
        );
    }

    #[test]
    fn as_many_threads_as_free_cores() {
        let v = |a: &[&str]| crate::test_util::os(a);
        let given = v(&["rustc", "a.rs", THREADS, "-Zallow-features="]);
        let with = |n: &str| Some(v(&["rustc", "a.rs", n, "-Zallow-features="]));
        assert_eq!(with_threads(&given, 0), None);
        assert_eq!(with_threads(&given, 1), with("-Zthreads=2"));
        assert_eq!(with_threads(&given, 7), with("-Zthreads=8"));
        assert_eq!(with_threads(&given, 30), with("-Zthreads=8"));
        // The build's own number is its own.
        assert_eq!(with_threads(&v(&["rustc", "-Zthreads=1"]), 7), None);
    }

    #[test]
    fn one_thread_or_several() {
        assert!(!several_threads(&["a.rs", THREADS]));
        assert!(!several_threads(&["a.rs"]));
        assert!(!several_threads(&["-Z", "threads=1"]));
        assert!(several_threads(&["-Zthreads=8"]));
        assert!(several_threads(&["-Z", "threads=2", "a.rs"]));
        // As many as there are cores.
        assert!(several_threads(&["-Zthreads=0"]));
        // rustc takes the last.
        assert!(!several_threads(&["-Zthreads=8", "-Zthreads=1"]));
    }

    /// Off and on again keeps the settings.
    #[test]
    fn a_switch_goes_back_to_the_settings() {
        let mut b = Book::default();
        assert_eq!(b.fast(), fast(""));
        b.set(None, fast("opt-level=1"));
        assert_eq!(b.fast(), fast("opt-level=1"));
        b.set(None, Mode::Off);
        b.set(None, Mode::Off);
        assert_eq!(b.fast(), fast("opt-level=1"));
        let kept = serde_json::to_string(&b).unwrap();
        assert_eq!(serde_json::from_str::<Book>(&kept).unwrap(), b);
        assert!(b.remove(None));
        assert_eq!(b.fast(), fast("opt-level=1"));
    }

    /// The build's variable, then the dir the build is in (a dependency's compile knows it by
    /// the target dir), then the machine.
    #[test]
    fn the_mode_follows_the_choices() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let (app, registry) = (root.join("app"), root.join("registry"));
        std::fs::create_dir_all(app.join("target")).unwrap();
        std::fs::create_dir_all(&registry).unwrap();
        let me = std::process::id();
        let mode = |env: &[(String, String)]| {
            mode_of(&root, env, &registry, Some(&app.join("target")), me)
        };
        assert_eq!(mode(&[]), Mode::Off);
        let mut b = Book::default();
        b.set(None, fast(""));
        b.save(&root.join(Mode::FILE)).unwrap();
        assert_eq!(mode(&[]), fast(""));
        b.set(Some(&app), fast("opt-level=1"));
        b.save(&root.join(Mode::FILE)).unwrap();
        assert_eq!(mode(&[]), fast("opt-level=1"));
        assert_eq!(mode(&[(Mode::ENV.into(), "off".into())]), Mode::Off);
    }
}
