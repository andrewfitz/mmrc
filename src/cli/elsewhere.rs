//! `cargo build|test|run|bench --target <another platform>`: run on the machine of the farm that
//! is that platform ([`crate::platforms`] picks it, [`crate::remote::run`] runs it), else here,
//! cross-compiled, saying so. The `cargo` shim and `mmrc cargo` ask [`elsewhere`] first.

use crate::away::{Built, What};
use crate::cross::{self, Tool};
use crate::platforms::{self, Machine, Place, Work};
use crate::protocol::{ClientMsg, Control, ControlReply, ServerMsg, read_frame, write_frame};
use crate::remote::proto::{Back, RunFile, RunSpec};
use crate::remote::run::{AWAY_ENV, RunEnd, RunRequest};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

mod idle;

/// Longest the daemon may say nothing while a command runs elsewhere (it beats every 4 s).
const SILENCE: Duration = Duration::from_secs(60);

/// Set for the cargo this starts with the target's tools: it is not looked at again.
const CROSS_ENV: &str = "MMRC_CROSS";

/// Where cargo-zigbuild is told its zig is.
const ZIG_ENV: &str = "CARGO_ZIGBUILD_ZIG_PATH";

/// The exit code of a command whose output nobody reads any more.
const CLOSED: i32 = 141;

/// Longest a command waits for a machine that is being upgraded or connects again. Building mmrc
/// there takes minutes, on a busy machine more.
const COMING: Duration = Duration::from_secs(3600);

/// The same for a command that can be done here, if more slowly.
const COMING_OR_HERE: Duration = Duration::from_secs(600);

/// How often it looks whether that machine is back.
const LOOK: Duration = Duration::from_secs(1);

/// How long to try to reach the daemon.
const REACH: Duration = Duration::from_secs(10);

/// What is left to do here.
#[derive(Debug, PartialEq, Eq)]
pub enum Left {
    /// Cargo, with these arguments.
    Cargo(Vec<OsString>),
    /// Nothing: exit with this code.
    Exit(i32),
}

/// Run what of `cargo <args>` is for other platforms on their machines.
pub fn elsewhere(args: Vec<OsString>) -> Left {
    left_of(args, false)
}

/// [`elsewhere`] for plain `cargo`, whose files are to be where cargo puts them, not in a slot of
/// the pool (unless that is on for plain cargo too).
pub(crate) fn elsewhere_plain(args: Vec<OsString>) -> Left {
    left_of(args, true)
}

fn left_of(args: Vec<OsString>, plain: bool) -> Left {
    let Some(job) = Job::of(&args, plain) else {
        if let Some(code) = idle::run(&args, plain) {
            return Left::Exit(code);
        }
        for_cargo(&args);
        return Left::Cargo(args);
    };
    // A command that came from another machine goes no further.
    let mut farm = std::env::var_os(AWAY_ENV).map(|_| Vec::new());
    let mut here = Vec::new();
    for target in &job.targets {
        match job.run(target, &mut farm) {
            None => here.push(target.clone()),
            Some(0) => {}
            Some(code) => return Left::Exit(code),
        }
    }
    if here.is_empty() {
        Left::Exit(0)
    } else if here == job.targets {
        Left::Cargo(args)
    } else {
        Left::Cargo(for_targets(&job.args, &here))
    }
}

/// Before cargo runs `args` here: its subcommand's program installed if it is one mmrc knows and
/// is missing, else a line that says how.
fn for_cargo(args: &[OsString]) {
    if std::env::var_os(CROSS_ENV).is_some() {
        return;
    }
    let e = crate::fetch::subcommand(args).and_then(|(_, s)| crate::extras::for_subcommand(s));
    if let Some(e) = e.filter(|e| !crate::extras::before_a_command(e)) {
        eprintln!("mmrc: no {} here: {}", e.name, crate::extras::how(e.name));
    }
}

/// Whether cargo alone does what is asked for target `t` on a machine of host `host`.
fn cargos_own(host: &str, t: &str) -> bool {
    t == "host-tuple"
        || platforms::runs_natively(host, t)
        || platforms::kind(t) == platforms::Kind::Anywhere
}

/// Whether a machine of host `host` runs the 32-bit x86 programs of Linux target `t`: a 64-bit
/// one does, with the same C library or one that is linked in (musl).
fn runs_32_bit(host: &str, t: &str) -> bool {
    let linux = |t: &str| t.contains("-linux-");
    let x86 = t.starts_with("i686-") || t.starts_with("i586-");
    let libc = t.ends_with("-musl") || !host.ends_with("-musl");
    x86 && linux(t) && host.starts_with("x86_64-") && linux(host) && libc
}

/// A cargo command that names targets this machine doesn't run itself.
struct Job {
    /// Its arguments, an alias written out.
    args: Vec<OsString>,
    dir: PathBuf,
    work: Work,
    targets: Vec<String>,
    host: String,
    nextest: bool,
    /// Plain `cargo` was asked, not `mmrc cargo`.
    plain: bool,
    /// What goes in place of files of the project, until the command ended.
    instead: std::cell::RefCell<Vec<Instead>>,
}

/// A file that goes to another machine in place of one of the project's; removed when dropped.
struct Instead(PathBuf);

impl Instead {
    /// The file to send for `path`: another one for a cargo config that holds a token which only
    /// publishes. An error if it holds one and can't be written without it.
    fn of(path: &Path) -> std::io::Result<Option<Instead>> {
        if !crate::away::is_cargo_config(path) {
            return Ok(None);
        }
        let Some(text) = std::fs::read_to_string(path)
            .ok()
            .and_then(|t| crate::away::without_publish_token(&t))
        else {
            return Ok(None);
        };
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("mmrc-config-{}-{n}", std::process::id());
        let at = Instead(std::env::temp_dir().join(name));
        use crate::sys::fs::OpenOptionsExt;
        let mut f = (std::fs::OpenOptions::new().write(true).create_new(true))
            .mode(0o600)
            .open(&at.0)?;
        f.write_all(text.as_bytes())?;
        Ok(Some(at))
    }
}

impl Drop for Instead {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl Job {
    fn of(args: &[OsString], plain: bool) -> Option<Job> {
        let set = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
        if set(CROSS_ENV).is_some() || set("MMRC_DISABLE").is_some_and(|v| v == "1") {
            return None;
        }
        let dir = crate::pool::run_dir(args);
        let args = crate::cargo_config::without_alias(args, &dir, &crate::fetch::env);
        let has = |names: &[&str]| {
            (crate::fetch::own(&args).iter()).any(|a| names.iter().any(|n| a == n))
        };
        let (_, sub) = crate::fetch::subcommand(&args)?;
        let work = platforms::work(sub, has(&["--no-run"]))?;
        let nextest = crate::pool::is_nextest_run(&args);
        if has(&["--help", "-h", "--build-plan", "--unit-graph"]) || (sub == "nextest" && !nextest)
        {
            return None;
        }
        if work == Work::Checks && idle::stays_here(crate::fetch::own(&args)) {
            return None;
        }
        let mut targets = platforms::targets_in(crate::fetch::own(&args));
        if targets.is_empty() {
            targets.extend(set("CARGO_BUILD_TARGET").and_then(|t| t.into_string().ok()));
        }
        if targets.is_empty() {
            targets = crate::cargo_config::build_targets(&args, &dir, &crate::fetch::env);
        }
        let host = crate::remote::server::host_triple();
        if targets.iter().all(|t| cargos_own(&host, t)) {
            return None;
        }
        Some(Job {
            dir: dir.canonicalize().ok()?,
            args,
            work,
            targets,
            host,
            nextest,
            plain,
            instead: Default::default(),
        })
    }

    /// The program the user set as `key` (`runner`, `linker`) of `target`.
    fn set_for(&self, target: &str, key: &str) -> Option<String> {
        let var = crate::cargo_config::target_var(target, &key.to_uppercase());
        (std::env::var(var).ok().filter(|v| !v.is_empty()))
            .map(|v| crate::cargo_config::program_at(&v, None, &self.dir))
            .or_else(|| crate::cargo_config::target_key_of(&self.args, &self.dir, target, key))
    }

    /// Whether the user set a linker for `target` that is here; `rust-lld` is rustc's own.
    fn own_linker(&self, target: &str) -> bool {
        let here = |l: &str| l.starts_with("rust-lld") || cross::is_here(l);
        (self.set_for(target, "linker")).is_some_and(|l| here(&l))
    }

    /// Whether the user set up how `target` is run (a runner), or built (a linker that is here).
    fn own_way(&self, target: &str) -> bool {
        self.set_for(target, "runner").is_some()
            || (self.work == Work::Builds && self.own_linker(target))
    }

    /// Run the command for `target` where that is, `farm` asked for once. `None`: cargo runs it
    /// here as it is.
    fn run(&self, target: &str, farm: &mut Option<Vec<Machine>>) -> Option<i32> {
        if cargos_own(&self.host, target) {
            return None;
        }
        let mut runs = crate::remote::server::runs_hosts(&self.host);
        if runs_32_bit(&self.host, target) {
            runs.push(target.to_string());
        }
        let own = self.own_way(target);
        let farm = farm.get_or_insert_with(machines);
        let checks = self.work == Work::Checks;
        let mut again = self.work == Work::Builds || checks;
        let mut request = None;
        // The machines that did not take it, and the wait for one that is coming back.
        let mut out = BTreeSet::new();
        let mut waits: Option<(String, Instant)> = None;
        // A machine of the platform did not take it.
        let mut refused = false;
        loop {
            let mut native = false;
            let place = platforms::place(target, &self.host, &runs, own, farm);
            let away = std::env::var_os(AWAY_ENV).is_some();
            let patience = match place {
                Place::Cross if self.work != Work::Runs => COMING_OR_HERE,
                _ => COMING,
            };
            let patient = (waits.as_ref()).is_none_or(|(_, since)| since.elapsed() < patience);
            let awaited = platforms::awaited(&place, target, self.work, farm);
            if let Some(m) = awaited.filter(|_| patient) {
                let how = m.coming.as_deref().unwrap_or_default();
                let line = format!("waiting for {} ({target}), which {how}", m.name);
                if waits.as_ref().is_none_or(|(said, _)| *said != line) {
                    eprintln!("mmrc: {line}");
                    let since = waits.map_or_else(Instant::now, |(_, since)| since);
                    waits = Some((line, since));
                }
                std::thread::sleep(LOOK);
                *farm = machines_but(&out);
                continue;
            }
            // Cargo here does it with no machine of that platform, its compiles spread over the
            // farm.
            if checks && !matches!(place, Place::Native(_)) {
                return None;
            }
            // The reason is said already, and is not that there is no such machine.
            if refused && matches!(place, Place::Cross) && self.work == Work::Runs {
                eprintln!(
                    "mmrc: NOT RUN: nothing here runs {target} programs, so nothing was built \
                     here either"
                );
                return Some(101);
            }
            let line = platforms::notice(&place, target, self.work, farm);
            let line = line.map(|l| match (&place, refused) {
                (Place::Cross, true) => format!("cross-compiled here for {target}"),
                _ => l,
            });
            if let Some(line) = line.filter(|_| !away) {
                eprintln!("mmrc: {line}");
            }
            let to = match place {
                Place::NeedsMac => return None,
                Place::Here if own => return None,
                Place::Here => return self.here(target, false),
                Place::Cross => return self.here(target, self.work == Work::Runs),
                Place::Native(m) => {
                    native = true;
                    m
                }
                Place::Emulated(m) => m,
            };
            let r = match request.take() {
                Some(r) => r,
                None => match self.request(target) {
                    Ok(r) => r,
                    // No machine gets it then.
                    Err(why) => {
                        eprintln!("mmrc: not on another machine: {why}");
                        farm.iter_mut().for_each(Machine::rule_out);
                        refused = true;
                        continue;
                    }
                },
            };
            let r = RunRequest { to, ..r };
            let reads = self.work == Work::Runs && !self.nextest;
            match ask(&r, reads, native, &mut |_, _| {}) {
                RunEnd::Exit(code) => return Some(code),
                RunEnd::NotStarted(why) => {
                    eprintln!("mmrc: not on {}: {why}", r.to);
                    refused = true;
                    // It may have gone to be upgraded meanwhile.
                    *farm = machines_but(&out);
                    let back = farm.iter().any(|m| m.name == r.to && m.coming.is_some());
                    if !back || !patient {
                        out.insert(r.to.clone());
                        (farm.iter_mut().filter(|m| m.name == r.to)).for_each(Machine::rule_out);
                    }
                }
                // No machine gets it then.
                RunEnd::Unread(why) => {
                    eprintln!("mmrc: not on another machine: {why}");
                    farm.iter_mut().for_each(Machine::rule_out);
                    refused = true;
                }
                RunEnd::Lost(why) if again => {
                    again = false;
                    eprintln!("mmrc: lost {why}: building again");
                }
                // Only told of a command that asked for it.
                RunEnd::Wrote(_, code) => return Some(code),
                RunEnd::Lost(why) => {
                    eprintln!("mmrc: lost {why}. The command did not finish. Run it again");
                    return Some(101);
                }
            }
            request = Some(r);
        }
    }

    /// Run the command here with the tools for `target`; `None`: cargo needs none. `only_build`:
    /// nothing here runs its programs, so they are built, and that they did not run is a failure.
    fn here(&self, target: &str, only_build: bool) -> Option<i32> {
        let mut tool = if self.own_linker(target) {
            Tool::Cargo
        } else {
            cross::tool(target, &self.host, &cross::is_here)
        };
        if let Tool::Lacks(name) = tool {
            let missing = crate::extras::missing();
            if (missing.iter()).any(|e| e.name == name && crate::extras::before_a_command(e)) {
                tool = cross::tool(target, &self.host, &cross::is_here);
            }
        }
        self.std_for(target);
        let path = cross::path_for(&tool, target);
        if tool == Tool::Cargo && !only_build && path.is_none() {
            return None;
        }
        match &tool {
            Tool::Lacks(name) => eprintln!(
                "mmrc: nothing here links for {target}, {name} would: {}",
                crate::extras::how(name)
            ),
            Tool::Missing(how) => {
                eprintln!("mmrc: nothing here links for {target}: {how} would");
            }
            _ => {}
        }
        let mut args = for_targets(&self.args, &[target.to_string()]);
        if only_build {
            args = built_only(&args);
        }
        let instead = match &tool {
            Tool::Instead(program) => in_cargos_place(program, &args).map(|a| (*program, a)),
            _ => None,
        };
        let in_place = instead.is_some();
        if let (Some((program, _)), true, false) = (&instead, self.nextest, only_build) {
            eprintln!(
                "mmrc: `cargo test` runs every test for {target}: {program} has no nextest, so \
                 its filters and profile do not apply"
            );
        }
        let mut c = match (instead, tool) {
            (Some((program, there)), _) => {
                let at = cross::find_newest(program).unwrap_or_else(|| program.into());
                let mut c = std::process::Command::new(at);
                if let Some(t) = plus(&args) {
                    c.env("RUSTUP_TOOLCHAIN", t);
                }
                // The zig mmrc installed is on no `PATH`.
                if std::env::var_os(ZIG_ENV).is_none()
                    && let Some(zig) = cross::find("zig")
                {
                    c.env(ZIG_ENV, zig);
                }
                c.args(there).current_dir(&self.dir);
                c
            }
            (None, tool) => {
                let mut c = self.cargo_here(&args);
                if let Some(path) = path {
                    c.env("PATH", path);
                }
                if let Tool::Linker(l) = tool {
                    c.env(crate::cargo_config::target_var(target, "LINKER"), l);
                }
                c
            }
        };
        c.env(CROSS_ENV, "1").envs(crate::sys::emulated_libs());
        let mut run = self.wait_for(&mut c);
        // cargo-zigbuild fails so (cargo itself with 101) when another one sets up its files at
        // the same time. So may a program that is run: that one is not run again.
        let builds = only_build || self.work == Work::Builds;
        for _ in 0..3 {
            if !in_place || !builds || !run.as_ref().is_ok_and(|st| st.code() == Some(1)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(300));
            run = self.wait_for(&mut c);
        }
        Some(match run {
            Ok(st) if st.success() && only_build => {
                eprintln!("mmrc: it builds for {target}. Not run because no machine here runs it");
                101
            }
            run => ended(&c, run),
        })
    }

    /// Cargo with `args`, as this command would start it here.
    fn cargo_here(&self, args: &[OsString]) -> std::process::Command {
        if self.pooled() {
            // Never by the `cargo` shim's name: that would take `cargo` for an argument.
            let me = crate::service::mmrc_program().unwrap_or_else(|_| "mmrc".into());
            let mut c = std::process::Command::new(me);
            c.arg("cargo").args(args);
            return c;
        }
        let mut c = std::process::Command::new(crate::pool::cargo_bin());
        match super::cargo::invocation_args(args) {
            Some((add, _)) => c.args(crate::cargo_config::with_config_args(args, &add)),
            None => c.args(args),
        };
        c
    }

    /// Run the command here as it is, to its end: its exit code.
    fn run_here(&self) -> i32 {
        for_cargo(&self.args);
        let mut c = self.cargo_here(&self.args);
        c.env(<crate::offload::Mode as crate::choices::Choice>::ENV, "off");
        let ran = self.wait_for(&mut c);
        ended(&c, ran)
    }

    /// Whether a cargo started for this command builds in the pool.
    fn pooled(&self) -> bool {
        let cfg = || crate::config::Config::load_or_last_good(&crate::config::paths()).0;
        !self.plain || cfg().cargo_pool()
    }

    /// Run `c` to its end. A signal sent to this process goes on to it, where it is all that is
    /// left to do: caught signals stay caught, so one could not end what comes after it.
    fn wait_for(&self, c: &mut std::process::Command) -> std::io::Result<std::process::ExitStatus> {
        if self.targets.len() > 1 {
            return c.status();
        }
        let signals = crate::pool::catch_signals();
        crate::pool::wait_forwarding(&mut c.spawn()?, signals)
    }

    /// The command with the files it needs. `Err` says what keeps it from going.
    fn request(&self, target: &str) -> Result<RunRequest, String> {
        let project = Project::of(&self.args, &self.dir)?;
        let target_dir = crate::pool::flag_value(&self.args, "--target-dir")
            .map_or(project.target_dir.clone(), |d| self.dir.join(d));
        let mut files = Vec::new();
        let mut sources = Vec::new();
        for (path, what) in project.files_there()? {
            files.push(RunFile {
                path: mirrored(&path)?,
                what,
                digest: [0; 32],
                size: 0,
            });
            match Instead::of(&path).map_err(|e| format!("{}: {e}", path.display()))? {
                Some(i) => {
                    sources.push(i.0.clone());
                    self.instead.borrow_mut().push(i);
                }
                None => sources.push(path),
            }
        }
        let mut roots = Vec::new();
        for r in &project.roots {
            roots.push((mirrored(r)?, r.display().to_string()));
        }
        let (args, back) = self.args_there(target)?;
        let (toolchain, commit) = self.toolchain().unzip();
        let cfg = crate::config::Config::load_or_last_good(&crate::config::paths()).0;
        let allow = crate::remote::job_client::env_allow(&cfg);
        let mut env: Vec<(String, String)> = (std::env::vars_os())
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .filter(|(k, _)| goes(k, &allow))
            .collect();
        if std::io::stderr().is_terminal() && !env.iter().any(|(k, _)| k == "CARGO_TERM_COLOR") {
            env.push(("CARGO_TERM_COLOR".into(), "always".into()));
        }
        Ok(RunRequest {
            to: String::new(),
            spec: RunSpec {
                roots,
                files,
                cwd: mirrored(&self.dir)?,
                args,
                env,
                toolchain,
                commit: commit.unwrap_or_default(),
                target: target.to_string(),
                target_dir: target_dir.display().to_string(),
                back,
            },
            sources,
            target_dir,
        })
    }

    /// The rustup toolchain cargo uses here and its components, and the commit of its rustc.
    #[allow(clippy::type_complexity)]
    fn toolchain(&self) -> Option<((String, Option<Vec<String>>), String)> {
        let (toolchain, p) = self.rustup_toolchain()?;
        let release = crate::toolchain::field(&p.vv, "release:")?;
        let named = (
            crate::setup::want_there(&toolchain, &release, &p.sysroot),
            crate::setup::wanted_components(&p.sysroot),
        );
        let commit = crate::toolchain::field(&p.vv, "commit-hash:");
        Some((named, commit.unwrap_or_default()))
    }

    /// The toolchain cargo uses here, if it is rustup's: its name, and what its rustc says.
    fn rustup_toolchain(&self) -> Option<(String, crate::toolchain::RustcProbe)> {
        let mut env: Vec<(String, String)> = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect();
        if let Some(t) = plus(&self.args) {
            env.retain(|(k, _)| k != "RUSTUP_TOOLCHAIN");
            env.push(("RUSTUP_TOOLCHAIN".into(), t));
        }
        let p = crate::toolchain::probe_rustc(Path::new("rustc"), &env, &self.dir).ok()?;
        let rustc = p
            .sysroot
            .join("bin")
            .join(crate::sys::fs::exe_name("rustc"));
        match crate::toolchain::origin_at(&rustc, &p.sysroot) {
            crate::toolchain::ToolchainOrigin::Rustup { toolchain } => Some((toolchain, p)),
            _ => None,
        }
    }

    /// Have rustup add the std for `target` to the toolchain cargo uses here if it lacks it, as
    /// a machine of that platform would for this one's command. What goes wrong cargo says.
    fn std_for(&self, target: &str) {
        let own_std = |a: &OsString| a.to_str().is_some_and(|a| a.contains("build-std"));
        if target.ends_with(".json") || self.args.iter().any(own_std) {
            return;
        }
        let Some((toolchain, p)) = self.rustup_toolchain() else {
            return;
        };
        let lacks = || {
            !p.sysroot
                .join("lib/rustlib")
                .join(target)
                .join("lib")
                .is_dir()
        };
        let paths = crate::config::paths();
        let cfg = crate::config::Config::load_or_last_good(&paths).0;
        if !lacks() || !cfg.accept_toolchain_installs() {
            return;
        }
        // One rustup at a time: another command may be adding the same.
        let one = crate::pool::open_lock(&paths.dir.join("rustup.lock")).ok();
        if let Some(f) = &one {
            crate::pool::flock(f, crate::sys::LOCK_EX);
        }
        if lacks() {
            eprintln!("mmrc: adding the {target} target to rust {toolchain} (rustup)");
            if let Err(why) = crate::setup::add_target_here("this machine", &toolchain, target) {
                eprintln!("mmrc: {why}");
            }
        }
    }

    /// Cargo's arguments on the other machine, and what comes back.
    fn args_there(&self, target: &str) -> Result<(Vec<String>, Back), String> {
        self.args_from(for_targets(&self.args, &[target.to_string()]))
    }

    /// [`Job::args_there`], of `args`.
    fn args_from(&self, args: Vec<OsString>) -> Result<(Vec<String>, Back), String> {
        let mut args = (args.into_iter())
            .map(|a| a.into_string())
            .collect::<Result<Vec<String>, _>>()
            .map_err(|a| format!("{a:?} is no UTF-8: it cannot go to another machine"))?;
        if args[0].starts_with('+') {
            args.remove(0);
        }
        let end = |a: &[String]| crate::fetch::own(&os(a)).len();
        // What is true of this machine only.
        for (flag, value) in [("--target-dir", true), ("--offline", false)] {
            let (mut kept, rest) = (Vec::new(), args.split_off(end(&args)));
            let mut it = args.into_iter();
            while let Some(a) = it.next() {
                if a == flag {
                    if value {
                        it.next();
                    }
                } else if !(value && a.starts_with(&format!("{flag}="))) {
                    kept.push(a);
                }
            }
            kept.extend(rest);
            args = kept;
        }
        let at = crate::fetch::subcommand(&os(&args)).map_or(0, |(i, _)| i);
        // `-C dir`: it runs in it there.
        let mut i = 0;
        let mut dropped = 0;
        while i < at - dropped {
            let a = args[i].clone();
            if a == "-C" || a == "--directory" {
                args.drain(i..i + 2);
                dropped += 2;
            } else if a.starts_with("--directory=") || (a.starts_with("-C") && a.len() > 2) {
                args.remove(i);
                dropped += 1;
            } else {
                i += 1;
            }
        }
        let e = end(&args);
        for i in 0..e {
            if args[i] == "--frozen" {
                args[i] = "--locked".into();
            } else if (args[i] == "--manifest-path" || args[i] == "-m") && i + 1 < e {
                args[i + 1] = relative(&self.dir, Path::new(&args[i + 1]));
            } else if let Some(p) = args[i].strip_prefix("--manifest-path=") {
                args[i] = format!("--manifest-path={}", relative(&self.dir, Path::new(p)));
            } else if let Some(p) = args[i].strip_prefix("-m").filter(|p| !p.is_empty()) {
                let p = p.strip_prefix('=').unwrap_or(p);
                args[i] = format!("-m{}", relative(&self.dir, Path::new(p)));
            }
        }
        if self.work != Work::Builds || self.nextest {
            return Ok((args, Back::Nothing));
        }
        let mut said = None;
        for i in 0..e {
            if let Some(v) = args[i].strip_prefix("--message-format=") {
                said = Some((i, i + 1, v.to_string()));
            } else if args[i] == "--message-format" && i + 1 < e {
                said = Some((i, i + 2, args[i + 1].clone()));
            }
        }
        let json = said.as_ref().is_some_and(|(_, _, v)| v.contains("json"));
        if !json {
            let mut format = "--message-format=json-render-diagnostics".to_string();
            if let Some((from, to, v)) = said {
                args.drain(from..to);
                if v == "short" {
                    format.push_str(",json-diagnostic-short");
                }
            }
            let at = crate::fetch::subcommand(&os(&args)).map_or(0, |(i, _)| i);
            args.insert(at + 1, format);
        }
        Ok((args, Back::Built { json }))
    }
}

/// The exit code of `c`, which was `ran` to its end here.
fn ended(c: &std::process::Command, ran: std::io::Result<std::process::ExitStatus>) -> i32 {
    match ran {
        Ok(st) => {
            // What a signal ended ends this too, as a shell expects of it.
            let died = || crate::sys::exit_signal(&st).map(crate::wrapper::die_of);
            st.code().or_else(died).unwrap_or(101)
        }
        Err(e) => {
            eprintln!("mmrc: cannot run {:?}: {e}", c.get_program());
            127
        }
    }
}

/// The platforms most programs are built for.
const COMMON: [&str; 5] = [
    "aarch64-apple-darwin",
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
];

/// Where a command for each common platform but this one goes, for `mmrc doctor`: whether that
/// needs nothing more, and the line.
pub fn platform_lines() -> Vec<(bool, String)> {
    let host = crate::remote::server::host_triple();
    let runs = crate::remote::server::runs_hosts(&host);
    lines_for(&host, &runs, &machines(), &cross::is_here)
}

fn lines_for(
    host: &str,
    runs: &[String],
    farm: &[Machine],
    has: &dyn Fn(&str) -> bool,
) -> Vec<(bool, String)> {
    let line = |t: &str| {
        let place = platforms::place(t, host, runs, false, farm);
        let builds = match cross::tool(t, host, has) {
            Tool::Cargo => Ok("cross-compiled here".to_string()),
            Tool::Linker(l) => Ok(format!("cross-compiled here with {l}")),
            Tool::Instead(p) => Ok(format!("cross-compiled here with {p}")),
            Tool::Lacks(name) => Err(format!(
                "nothing here links for it: `mmrc install {name}` adds what does"
            )),
            Tool::Missing(how) => Err(format!("nothing here links for it: {how} would")),
        };
        match (place, builds) {
            (Place::Native(m), _) if m_is_of(farm, &m, t) => (true, format!("{t}: on {m}")),
            (Place::Native(m), _) => (true, format!("{t}: built on {m}, not run")),
            (Place::Emulated(m), _) => (true, format!("{t}: emulated on {m}")),
            (Place::Here, Ok(b)) => (true, format!("{t}: {b}, run emulated")),
            (Place::Cross, Ok(b)) => (true, format!("{t}: {b}, not run")),
            (Place::Here | Place::Cross, Err(why)) => (false, format!("{t}: {why}")),
            (Place::NeedsMac, _) => (false, format!("{t}: only a Mac in the farm builds for it")),
        }
    };
    (COMMON.iter())
        .filter(|t| !platforms::runs_natively(host, t))
        .map(|t| line(t))
        .collect()
}

/// Whether machine `name` of `farm` runs programs of `target` itself.
fn m_is_of(farm: &[Machine], name: &str, target: &str) -> bool {
    (farm.iter()).any(|m| m.name == name && platforms::runs_natively(&m.host, target))
}

fn os(args: &[String]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

/// The `+toolchain` of `args`.
fn plus(args: &[OsString]) -> Option<String> {
    Some(args.first()?.to_str()?.strip_prefix('+')?.to_string())
}

/// `args` for `program` run in cargo's place: its name for the subcommand first, without the
/// `+toolchain` and `-C dir` that only cargo itself takes. `None`: it has nothing like it.
fn in_cargos_place(program: &str, args: &[OsString]) -> Option<Vec<OsString>> {
    let (at, sub) = crate::fetch::subcommand(args)?;
    let zig = program == "cargo-zigbuild";
    let only_build = (crate::fetch::own(args).iter()).any(|a| a == "--no-run");
    let (name, more, nextest): (&str, &[&str], bool) = match sub {
        "build" | "b" if zig => ("zigbuild", &[], false),
        "build" | "b" => ("build", &[], false),
        "run" | "r" => ("run", &[], false),
        "test" | "t" => ("test", &[], false),
        "bench" if !zig => ("bench", &[], false),
        "bench" if only_build => ("zigbuild", &["--benches"], true),
        "nextest" => ("test", if only_build { &["--no-run"] } else { &[] }, true),
        _ => return None,
    };
    let mut out: Vec<OsString> = vec![name.into()];
    out.extend(more.iter().map(Into::into));
    let mut it = args[..at].iter();
    while let Some(a) = it.next() {
        let s = a.to_str().unwrap_or_default();
        if s == "-C" || s == "--directory" {
            it.next();
        } else if !(s.starts_with('+') || s.starts_with("-C") || s.starts_with("--directory=")) {
            out.push(a.clone());
        }
    }
    let rest = &args[at + 1..];
    if nextest {
        out.extend(what_is_built(rest, sub == "nextest"));
    } else {
        out.extend_from_slice(rest);
    }
    Some(out)
}

/// Those of `args` that say what is built and how; of `nextest`'s, as cargo spells them.
fn what_is_built(args: &[OsString], nextest: bool) -> Vec<OsString> {
    const VALUES: &[&str] = &[
        "-p",
        "--package",
        "--exclude",
        "-F",
        "--features",
        "--manifest-path",
        "-m",
        "--target",
        "--target-dir",
        "--config",
        "-Z",
        "-j",
        "--jobs",
    ];
    const FLAGS: &[&str] = &[
        "--workspace",
        "--all",
        "--all-features",
        "--no-default-features",
        "--release",
        "-r",
        "--locked",
        "--offline",
        "--frozen",
        "-v",
        "-q",
    ];
    let profile = if nextest {
        "--cargo-profile"
    } else {
        "--profile"
    };
    // `-papp`.
    let with_its_value = |s: &str| {
        let name = s.get(..2).filter(|n| s.len() > 2 && *n != "--");
        name.is_some_and(|n| VALUES.contains(&n) && !(nextest && n == "-j"))
    };
    let mut out: Vec<OsString> = Vec::new();
    let mut it = args.iter().take_while(|a| *a != "--");
    while let Some(a) = it.next() {
        let s = a.to_str().unwrap_or_default();
        let (name, value) = match s.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (s, None),
        };
        // `-j` is how many tests nextest runs.
        if name == profile
            || (VALUES.contains(&name) && !(nextest && matches!(name, "-j" | "--jobs")))
        {
            let value = value.map(OsString::from).or_else(|| it.next().cloned());
            let name = if name == profile { "--profile" } else { name };
            out.push(name.into());
            out.extend(value);
        } else if FLAGS.contains(&s) || with_its_value(s) {
            out.push(a.clone());
        }
    }
    out
}

/// `args` for `targets` and no others.
fn for_targets(args: &[OsString], targets: &[String]) -> Vec<OsString> {
    let end = crate::fetch::own(args).len();
    let mut out = Vec::new();
    let mut it = args[..end].iter();
    while let Some(a) = it.next() {
        if a == "--target" {
            it.next();
        } else if !a.to_str().is_some_and(|a| a.starts_with("--target=")) {
            out.push(a.clone());
        }
    }
    let at = match crate::fetch::subcommand(&out) {
        // `nextest run`: after the `run`.
        Some((i, _)) => crate::pool::nextest_run(&out).unwrap_or(i),
        None => 0,
    };
    let named = targets.iter().map(|t| format!("--target={t}").into());
    out.splice(at + 1..at + 1, named);
    out.extend_from_slice(&args[end..]);
    out
}

/// `args` that only build what they would run.
fn built_only(args: &[OsString]) -> Vec<OsString> {
    let mut args = args.to_vec();
    let Some((i, sub)) = crate::fetch::subcommand(&args).map(|(i, s)| (i, s.to_string())) else {
        return args;
    };
    if matches!(sub.as_str(), "run" | "r") {
        args.truncate(crate::fetch::own(&args).len());
        args[i] = "build".into();
    } else {
        let at = crate::pool::nextest_run(&args).unwrap_or(i);
        args.insert(at + 1, "--no-run".into());
    }
    args
}

/// Whether the variable `name` goes along: what a build or a test run is told by, and `allow`;
/// never a token, a path of this machine or a program of it.
fn goes(name: &str, allow: &[String]) -> bool {
    const NAMES: &[&str] = &[
        "RUSTFLAGS",
        "RUSTDOCFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_BUILD_RUSTFLAGS",
        "CARGO_BUILD_RUSTDOCFLAGS",
        "CARGO_INCREMENTAL",
        "RUSTC_BOOTSTRAP",
        "RUST_BACKTRACE",
        "RUST_LIB_BACKTRACE",
        "RUST_LOG",
        "RUST_MIN_STACK",
        "RUST_TEST_THREADS",
        "RUST_TEST_NOCAPTURE",
        "SOURCE_DATE_EPOCH",
        "CI",
        "NO_COLOR",
        "CLICOLOR",
        "CLICOLOR_FORCE",
        "FORCE_COLOR",
    ];
    const PREFIXES: &[&str] = &[
        "CARGO_PROFILE_",
        "CARGO_TERM_",
        "CARGO_UNSTABLE_",
        "NEXTEST_",
        "PROPTEST_",
        "QUICKCHECK_",
    ];
    allow.iter().any(|a| a == name)
        || NAMES.contains(&name)
        || PREFIXES.iter().any(|p| name.starts_with(p))
        || name.ends_with("_DEPLOYMENT_TARGET")
        || (name.starts_with("CARGO_TARGET_") && name.ends_with("_RUSTFLAGS"))
}

fn mirrored(p: &Path) -> Result<String, String> {
    crate::away::mirrored(p).map_err(|e| e.to_string())
}

/// `to` as seen from the directory `from`, both on this machine.
fn relative(from: &Path, to: &Path) -> String {
    if to.is_relative() {
        return to.display().to_string();
    }
    let to = (to.parent().and_then(|d| d.canonicalize().ok())).map_or_else(
        || to.to_path_buf(),
        |d| d.join(to.file_name().unwrap_or_default()),
    );
    let shared = (from.components().zip(to.components()))
        .take_while(|(a, b)| a == b)
        .count();
    let mut out: Vec<String> = vec!["..".into(); from.components().count() - shared];
    let rest = to.components().skip(shared);
    out.extend(rest.map(|c| c.as_os_str().to_string_lossy().into_owned()));
    out.join("/")
}

/// What of this machine a cargo command reads.
struct Project {
    /// The checkouts, and packages outside them, the build's own first.
    roots: Vec<PathBuf>,
    /// The manifests of the packages it builds from files here.
    manifests: Vec<PathBuf>,
    /// The directory cargo runs in.
    dir: PathBuf,
    /// The build's lock file.
    lock: PathBuf,
    target_dir: PathBuf,
    built: Built,
}

impl Project {
    fn of(args: &[OsString], dir: &Path) -> Result<Project, String> {
        let mut c = std::process::Command::new(crate::pool::cargo_bin());
        if let Some(t) = plus(args) {
            c.arg(format!("+{t}"));
        }
        c.args(["metadata", "--format-version", "1"]);
        let mut it = crate::fetch::own(args).iter();
        while let Some(a) = it.next() {
            let s = a.to_str().unwrap_or_default();
            if ["--manifest-path", "-m", "--config", "-Z"].contains(&s) {
                c.arg(a).args(it.next());
            } else if s.starts_with("--manifest-path=")
                || s.starts_with("-m")
                || s.starts_with("--config=")
                || s.starts_with("-Z")
                || ["--locked", "--offline", "--frozen"].contains(&s)
            {
                c.arg(a);
            }
        }
        let o = (c.current_dir(dir).stdin(std::process::Stdio::null()))
            .output()
            .map_err(|e| format!("cannot run cargo: {e}"))?;
        if !o.status.success() {
            return Err(format!(
                "cargo metadata failed:\n{}",
                String::from_utf8_lossy(&o.stderr).trim_end()
            ));
        }
        let v: serde_json::Value =
            serde_json::from_slice(&o.stdout).map_err(|e| format!("cargo metadata: {e}"))?;
        let path = |v: &serde_json::Value| v.as_str().map(PathBuf::from);
        let workspace = path(&v["workspace_root"]).ok_or("cargo metadata names no workspace")?;
        let target_dir =
            path(&v["target_directory"]).ok_or("cargo metadata names no target dir")?;
        // As the roots are: without links, but the last name may be one (`target` on another disk).
        let real = |p: PathBuf| match (p.parent().map(Path::canonicalize), p.file_name()) {
            (Some(Ok(d)), Some(n)) => d.join(n),
            _ => p,
        };
        let manifests: Vec<PathBuf> = (v["packages"].as_array().into_iter().flatten())
            .filter(|p| p["source"].is_null())
            .filter_map(|p| path(&p["manifest_path"]).map(real))
            .collect();
        let asked = crate::pool::flag_value(args, "--target-dir").map(|d| dir.join(d));
        let outputs = [Some(target_dir.clone()), path(&v["build_directory"]), asked];
        let mut sources = Vec::new();
        for p in (v["packages"].as_array().into_iter().flatten()).filter(|p| p["source"].is_null())
        {
            let manifest = path(&p["manifest_path"]).map(real);
            let Some(package) = manifest.as_deref().and_then(Path::parent) else {
                continue;
            };
            let targets = p["targets"].as_array().into_iter().flatten();
            sources.extend(
                targets
                    .filter_map(|t| path(&t["src_path"]))
                    .map(|s| (package.to_path_buf(), real(s))),
            );
        }
        let built = Built {
            outputs: outputs.into_iter().flatten().map(real).collect(),
            sources,
        };
        let mut roots = vec![root_of(&workspace)?];
        let dirs = manifests.iter().filter_map(|m| m.parent());
        for d in dirs.chain([dir]) {
            let real = d.canonicalize().unwrap_or_else(|_| d.to_path_buf());
            if roots
                .iter()
                .any(|r| d.starts_with(r) || real.starts_with(r))
            {
                continue;
            }
            // By another path to one that is there (a link; Windows' `\\?\`), it is no new one.
            let root = root_of(d)?;
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
        Ok(Project {
            roots,
            manifests,
            dir: dir.to_path_buf(),
            lock: real(workspace.join("Cargo.lock")),
            target_dir,
            built,
        })
    }

    /// Every file that goes, by its path here.
    fn files(&self) -> Result<BTreeMap<PathBuf, What>, String> {
        let mut out = BTreeMap::new();
        let mut add = |root: &Path, all: bool| {
            let list = if all {
                crate::away::list_all(root, &self.built)
            } else {
                crate::away::list(root, &self.built)
            };
            for (p, what) in list.map_err(|e| format!("{}: {e}", root.display()))? {
                out.insert(root.join(p), what);
            }
            Ok::<_, String>(())
        };
        for r in &self.roots {
            add(r, false)?;
        }
        for m in &self.manifests {
            // A package git ignores.
            if let Some(d) = m.parent().filter(|_| !out.contains_key(m)) {
                for (p, what) in crate::away::list_all(d, &self.built).map_err(|e| e.to_string())? {
                    out.insert(d.join(p), what);
                }
            }
        }
        // Without the lock file cargo there would take other versions: git ignores that of a
        // `fuzz` crate, a workspace of its own below the checkout's top.
        if self.lock.is_file() {
            (out.entry(self.lock.clone())).or_insert(What::File { executable: false });
        }
        // What cargo and rustup read above the checkouts and from the directory it runs in up,
        // but not the user's own settings.
        let home = crate::fsutil::home_dir();
        let home = home.canonicalize().unwrap_or(home);
        let own = crate::fetch::real_cargo_home(&crate::fetch::env);
        let above: BTreeSet<&Path> = (self.roots.iter())
            .flat_map(|r| r.ancestors().skip(1))
            .chain(self.dir.ancestors())
            .filter(|d| *d != home)
            .collect();
        for d in above {
            let config = Some(d.join(".cargo")).filter(|c| *c != own);
            let config = config.and_then(|c| crate::cargo_config::config_file_in(&c));
            let pins = ["rust-toolchain", "rust-toolchain.toml"].map(|f| d.join(f));
            for f in config
                .into_iter()
                .chain(pins.into_iter().filter(|f| f.is_file()))
            {
                out.entry(f).or_insert(What::File { executable: false });
            }
        }
        Ok(out)
    }

    /// [`Project::files`] as another machine can have them: a link that leads out of the project
    /// takes along what it leads to; one that can't is left out, and named.
    fn files_there(&self) -> Result<BTreeMap<PathBuf, What>, String> {
        let mut files = self.files()?;
        let mut out = Vec::new();
        for (path, what) in &files {
            let What::Link(to) = what else { continue };
            let leads = (path.parent()).and_then(|d| d.join(to).canonicalize().ok());
            let goes = leads.is_none_or(|l| self.roots.iter().any(|r| l.starts_with(r)));
            let stays = crate::away::link_stays_inside(&mirrored(path)?, to);
            if !stays || !goes {
                let l = crate::away::linked(path, to, &self.built);
                out.push((path.clone(), to.clone(), stays, l.unwrap_or_default()));
            }
        }
        for (path, to, stays, l) in out {
            let Some(l) = l else {
                // One that leads nowhere there is harmless, and as good as it is.
                if !stays {
                    files.remove(&path);
                }
                eprintln!(
                    "mmrc: {} stays here: it links to {to}, outside the project",
                    path.display()
                );
                continue;
            };
            files.insert(path, l.link);
            for (p, what) in l.files {
                files.entry(p).or_insert(what);
            }
        }
        Ok(files)
    }
}

/// The directory that goes for the package or workspace at `dir`: its git checkout, else itself.
/// Never the user's home directory.
fn root_of(dir: &Path) -> Result<PathBuf, String> {
    let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let home = real(&crate::fsutil::home_dir());
    let too_wide = |d: &Path| home.starts_with(d);
    let git = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--show-toplevel"])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    let top = (git.ok().filter(|o| o.status.success()))
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| real(Path::new(s.trim_end_matches(['\n', '\r']))));
    match top.filter(|t| !too_wide(t)) {
        Some(t) => Ok(t),
        None if too_wide(&real(dir)) => Err(format!(
            "{} holds your home directory: its files do not go to another machine",
            dir.display()
        )),
        None => Ok(real(dir)),
    }
}

/// The machines of the farm this one is connected to; none when no daemon answers.
pub(crate) fn machines() -> Vec<Machine> {
    let paths = crate::config::paths();
    let reached = crate::wrapper::connect_daemon(&paths, REACH, &|_| {});
    if reached.is_err() {
        return Vec::new();
    }
    match crate::protocol::control(&paths.socket, Control::Machines, REACH) {
        Ok(ControlReply::Machines(m)) => m,
        _ => Vec::new(),
    }
}

/// [`machines`], those in `out` ruled out.
fn machines_but(out: &BTreeSet<String>) -> Vec<Machine> {
    let mut farm = machines();
    (farm.iter_mut().filter(|m| out.contains(&m.name))).for_each(Machine::rule_out);
    farm
}

/// Have the daemon run `r` on its machine, its output passed on, and its input if it `reads` any
/// (else what is piped into this process is left for who comes after). `seen` is shown its output,
/// and whether that is its stderr. `says`: where it runs is said once it does.
fn ask(r: &RunRequest, reads: bool, says: bool, seen: &mut dyn FnMut(&[u8], bool)) -> RunEnd {
    let paths = crate::config::paths();
    let mut s = match crate::wrapper::connect_daemon(&paths, REACH, &|_| {}) {
        Ok((s, _)) => s,
        Err(why) => return RunEnd::NotStarted(format!("mmrc's daemon: {}", why.describe())),
    };
    let sent = (s.set_read_timeout(Some(SILENCE)))
        .and_then(|()| write_frame(&mut s, &ClientMsg::Run(Box::new(r.clone()))));
    if let Err(e) = sent {
        return RunEnd::NotStarted(format!("mmrc's daemon: {e}"));
    }
    let mut started = false;
    loop {
        // A closed stdout or stderr of ours ends the command, as it would end cargo here.
        let written = match read_frame::<_, ServerMsg>(&mut s) {
            Ok(ServerMsg::Heartbeat) => Ok(()),
            Ok(ServerMsg::Stdout(b)) => {
                seen(&b, false);
                let mut o = std::io::stdout().lock();
                o.write_all(&b).and_then(|()| o.flush())
            }
            Ok(ServerMsg::Stderr(b)) => {
                seen(&b, true);
                std::io::stderr().lock().write_all(&b)
            }
            Ok(ServerMsg::Remote { .. }) => {
                if says && !started {
                    eprintln!("mmrc: on {} ({})", r.to, r.spec.target);
                }
                started = true;
                if !reads {
                    // None: a daemon that is gone shows at the next read.
                    let _ = write_frame(&mut s, &ClientMsg::Stdin(Vec::new()));
                } else if let Ok(to) = s.try_clone() {
                    pass_stdin(to);
                }
                Ok(())
            }
            Ok(ServerMsg::RunEnd(end)) => return end,
            Ok(ServerMsg::Busy(why)) => return RunEnd::NotStarted(why),
            Ok(ServerMsg::GiveUp(why)) if !started => {
                return RunEnd::NotStarted(format!("mmrc's daemon gave up ({why:?})"));
            }
            Ok(other) => return RunEnd::Lost(format!("{}: unexpected {other:?}", r.to)),
            Err(e) if started => return RunEnd::Lost(format!("mmrc's daemon: {e}")),
            Err(e) => return RunEnd::NotStarted(format!("mmrc's daemon: {e}")),
        };
        if written.is_err() {
            return RunEnd::Exit(CLOSED);
        }
    }
}

/// Send what is piped into this process on; a terminal's keys stay here.
fn pass_stdin(mut to: crate::sys::net::UnixStream) {
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut b = vec![0; 64 << 10];
        loop {
            let n = if stdin.is_terminal() {
                0
            } else {
                stdin.read(&mut b).unwrap_or(0)
            };
            let sent = write_frame(&mut to, &ClientMsg::Stdin(b[..n].to_vec()));
            if n == 0 || sent.is_err() {
                return;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::os;

    const T: &str = "x86_64-unknown-linux-gnu";

    fn job(args: &[&str], work: Work) -> Job {
        Job {
            args: os(args),
            dir: "/p/app".into(),
            work,
            targets: vec![T.into()],
            host: "h".into(),
            nextest: args.contains(&"nextest"),
            plain: false,
            instead: Default::default(),
        }
    }

    /// Targets cargo sees to itself are not looked for in the farm, alone or beside others.
    #[test]
    fn what_cargo_does_alone_is_left_to_it() {
        for t in [
            "host-tuple",
            "wasm32-unknown-unknown",
            "x86_64-linux-android",
            T,
            "x86_64-unknown-linux-musl",
        ] {
            assert!(cargos_own(T, t), "{t}");
        }
        assert!(!cargos_own(T, "aarch64-unknown-linux-gnu"));
        assert!(runs_32_bit(T, "i686-unknown-linux-gnu"));
        assert!(!runs_32_bit(
            "aarch64-unknown-linux-gnu",
            "i686-unknown-linux-gnu"
        ));
        assert!(!runs_32_bit(T, "i686-pc-windows-gnu"));
        // Another C library only where it is linked in.
        let musl = "x86_64-unknown-linux-musl";
        assert!(runs_32_bit(T, "i686-unknown-linux-musl"));
        assert!(runs_32_bit(musl, "i586-unknown-linux-musl"));
        assert!(!runs_32_bit(musl, "i686-unknown-linux-gnu"));
    }

    /// `cargo run`'s program's own arguments are left alone, with no `--` before them.
    #[test]
    fn a_programs_arguments_are_its_own() {
        let args = [
            "run",
            "--target",
            "a",
            "serve",
            "--target",
            "b",
            "--offline",
        ];
        let t = format!("--target={T}");
        let want = ["run", &t, "serve", "--target", "b", "--offline"];
        assert_eq!(for_targets(&os(&args), &[T.into()]), os(&want));
        assert_eq!(job(&args, Work::Runs).args_there(T).unwrap().0, want);
        assert_eq!(
            built_only(&os(&["r", "-r", "serve", "x"])),
            os(&["build", "-r"])
        );
    }

    /// The linker set for this run is the one it links with; it may still run elsewhere.
    #[test]
    fn a_linker_of_the_users_is_used() {
        let with = |l: &str| {
            let linker = format!("target.t-own.linker=\"{l}\"");
            job(&["test", "--config", &linker], Work::Runs)
        };
        assert!(!job(&["test"], Work::Runs).own_linker("t-own"));
        assert!(with("rust-lld").own_linker("t-own"));
        assert!(!with("no-such-program-here").own_linker("t-own"));
        assert!(!with("rust-lld").own_way("t-own"));
        // A relative path is one from where cargo runs, not from where this does.
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("tools")).unwrap();
        std::fs::write(d.path().join("tools/ld"), "").unwrap();
        let mut there = with("tools/ld");
        assert!(!there.own_linker("t-own"));
        there.dir = d.path().into();
        assert!(there.own_linker("t-own"));
    }

    #[test]
    fn arguments_fit_the_other_machine() {
        let there = |args: &[&str], work| job(args, work).args_there(T).unwrap();
        let t = format!("--target={T}");
        let json = "--message-format=json-render-diagnostics";
        let (args, back) = there(
            &[
                "+nightly",
                "-C",
                "app",
                "build",
                "--target",
                T,
                "--offline",
                "--release",
            ],
            Work::Builds,
        );
        assert_eq!(args, ["build", json, &t, "--release"]);
        assert_eq!(back, Back::Built { json: false });
        let (args, back) = there(&["build", "--message-format", "json"], Work::Builds);
        assert_eq!(args, ["build", &t, "--message-format", "json"]);
        assert_eq!(back, Back::Built { json: true });
        let (args, _) = there(
            &["test", "--no-run", "--message-format=short"],
            Work::Builds,
        );
        let short = format!("{json},json-diagnostic-short");
        assert_eq!(args, ["test", &short, &t, "--no-run"]);
        let (args, back) = there(
            &[
                "test",
                "--target-dir",
                "/x",
                "--frozen",
                "--",
                "--offline",
                "--target",
                "y",
            ],
            Work::Runs,
        );
        assert_eq!(
            args,
            ["test", &t, "--locked", "--", "--offline", "--target", "y"]
        );
        assert_eq!(back, Back::Nothing);
        let (args, _) = there(&["nextest", "run", "-p", "a"], Work::Runs);
        assert_eq!(args, ["nextest", "run", &t, "-p", "a"]);
        let (args, _) = there(&["nextest", "r", "-p", "a"], Work::Runs);
        assert_eq!(args, ["nextest", "r", &t, "-p", "a"]);
        // A path from `/` is no absolute one on Windows.
        #[cfg(unix)]
        {
            let (args, _) = there(&["run", "--manifest-path=/p/b/Cargo.toml"], Work::Runs);
            assert_eq!(args, ["run", &t, "--manifest-path=../b/Cargo.toml"]);
            let (args, _) = there(&["run", "-m", "/p/b/Cargo.toml"], Work::Runs);
            assert_eq!(args, ["run", &t, "-m", "../b/Cargo.toml"]);
        }
    }

    #[test]
    fn each_common_platform_has_its_line() {
        let farm = [Machine {
            name: "box".into(),
            host: T.into(),
            runs: vec!["aarch64-unknown-linux-gnu".into()],
            takes: true,
            coming: None,
            queued: 0,
            slots: 8,
        }];
        let of = |host: &str, farm: &[Machine], have: &[&str]| -> Vec<String> {
            let lines = lines_for(host, &[], farm, &|p| have.contains(&p));
            lines.into_iter().map(|(_, l)| l).collect()
        };
        let mac = of("aarch64-apple-darwin", &farm, &["cargo-xwin"]);
        assert_eq!(
            mac,
            [
                "x86_64-unknown-linux-gnu: on box",
                "aarch64-unknown-linux-gnu: emulated on box",
                "x86_64-pc-windows-msvc: cross-compiled here with cargo-xwin, not run",
                "aarch64-pc-windows-msvc: cross-compiled here with cargo-xwin, not run",
            ]
        );
        let linux = of(T, &[], &[]);
        assert!(linux[0].contains("only a Mac"), "{linux:?}");
        assert!(
            linux[1].contains("`mmrc install cargo-zigbuild`"),
            "{linux:?}"
        );
    }

    #[test]
    fn what_cannot_run_here_is_only_built() {
        let only = |a: &[&str]| built_only(&os(a));
        assert_eq!(
            only(&["test", "-p", "a", "--", "x"]),
            os(&["test", "--no-run", "-p", "a", "--", "x"])
        );
        assert_eq!(
            only(&["run", "--bin", "a", "--", "x"]),
            os(&["build", "--bin", "a"])
        );
        assert_eq!(
            only(&["nextest", "run", "-p", "a"]),
            os(&["nextest", "run", "--no-run", "-p", "a"])
        );
    }

    #[test]
    fn a_program_in_cargos_place_gets_the_command_as_its_own() {
        let of = |p: &str, a: &[&str]| in_cargos_place(p, &os(a));
        let zig = "cargo-zigbuild";
        let args = [
            "+nightly",
            "-C",
            "app",
            "-v",
            "--config",
            "a=1",
            "build",
            "--release",
        ];
        assert_eq!(
            of(zig, &args),
            Some(os(&["zigbuild", "-v", "--config", "a=1", "--release"]))
        );
        assert_eq!(of("cargo-xwin", &["b"]), Some(os(&["build"])));
        assert_eq!(
            of(zig, &["test", "--", "-C"]),
            Some(os(&["test", "--", "-C"]))
        );
        let nextest = [
            "nextest",
            "run",
            "--no-run",
            "--profile",
            "ci",
            "--cargo-profile=fast",
            "-j4",
            "-pa",
            "-E",
            "test(x)",
        ];
        assert_eq!(
            of(zig, &nextest),
            Some(os(&["test", "--no-run", "--profile", "fast", "-pa"]))
        );
        assert_eq!(of(zig, &["bench"]), None, "it has none");
        assert_eq!(
            of(zig, &["bench", "--no-run", "--profile", "x"]),
            Some(os(&["zigbuild", "--benches", "--profile", "x"]))
        );
    }

    #[test]
    fn no_secret_and_no_path_goes_along() {
        for yes in [
            "RUSTFLAGS",
            "CARGO_BUILD_RUSTFLAGS",
            "CARGO_PROFILE_DEV_DEBUG",
            "RUST_LOG",
            "NEXTEST_PROFILE",
            "MY",
        ] {
            assert!(goes(yes, &["MY".into()]), "{yes}");
        }
        for no in [
            "CARGO_REGISTRY_TOKEN",
            "CARGO_REGISTRIES_MINE_TOKEN",
            "CARGO_HOME",
            "CARGO_TARGET_DIR",
            "CARGO_BUILD_TARGET",
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER",
            "GITHUB_TOKEN",
            "PATH",
            "HOME",
            "MY",
        ] {
            assert!(!goes(no, &[]), "{no}");
        }
    }

    /// A config with a token that only publishes is replaced by a copy without it, which is gone
    /// after the command; any other file goes itself.
    #[test]
    fn a_config_goes_without_the_token_that_publishes() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join(".cargo");
        std::fs::create_dir(&dir).unwrap();
        let config = dir.join("config.toml");
        std::fs::write(&config, "[registry]\ntoken = \"hush\"\n[build]\njobs = 2\n").unwrap();
        let copy = Instead::of(&config).unwrap().unwrap();
        let text = std::fs::read_to_string(&copy.0).unwrap();
        assert!(
            !text.contains("hush") && text.contains("jobs = 2"),
            "{text}"
        );
        let kept = std::fs::read_to_string(&config).unwrap();
        assert!(kept.contains("hush"), "the project's own stays as it is");
        let at = copy.0.clone();
        drop(copy);
        assert!(!at.exists());
        std::fs::write(&config, "[build]\njobs = 2\n").unwrap();
        assert!(Instead::of(&config).unwrap().is_none());
        assert!(Instead::of(&d.path().join("Cargo.toml")).unwrap().is_none());
    }

    /// What goes is the project without what cargo built, wherever that is said to go.
    #[test]
    fn a_configured_build_dir_stays_here() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        for (path, text) in [
            (
                "Cargo.toml",
                "[package]\nname = \"a\"\nversion = \"0.1.0\"\n",
            ),
            ("src/lib.rs", ""),
            ("out/of/debug/liba.rlib", ""),
            ("asked/debug/liba.rlib", ""),
        ] {
            let p = root.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        let build_dir = "build.build-dir='out/of'";
        let args = [
            "build",
            "--offline",
            "--target-dir",
            "asked",
            "--config",
            build_dir,
        ];
        let args = os(&args);
        let files = Project::of(&args, &root).unwrap().files().unwrap();
        let ours: Vec<_> = (files.keys())
            .filter_map(|p| p.strip_prefix(&root).ok()?.to_str())
            .filter(|p| *p != "Cargo.lock")
            .map(|p| p.replace('\\', "/"))
            .collect();
        assert_eq!(ours, ["Cargo.toml", "src/lib.rs"]);
    }

    /// A package that cargo names by another path (through a link; without Windows' `\\?\`)
    /// is in its checkout all the same, and what git ignores there stays here.
    #[test]
    fn ignored_files_stay_whatever_the_package_is_called() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap().join("app");
        for (path, text) in [
            (
                "Cargo.toml",
                "[package]\nname = \"a\"\nversion = \"0.1.0\"\n",
            ),
            ("src/lib.rs", ""),
            (".gitignore", "/target\n/big.bin\nCargo.lock\n"),
            ("big.bin", ""),
        ] {
            let p = root.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        let git = std::process::Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(["init", "-q"])
            .status();
        assert!(git.unwrap().success());
        let mut called = vec![crate::sys::fs::simplified(&root)];
        if cfg!(unix) {
            let link = root.with_file_name("link");
            crate::sys::fs::symlink(&root, &link).unwrap();
            called.push(link);
        }
        for by in called {
            let manifest = by.join("Cargo.toml");
            let args = os(&["test", "--offline", "--manifest-path"]);
            let args = [args, vec![manifest.into()]].concat();
            let files = Project::of(&args, &root).unwrap().files().unwrap();
            assert!(files.contains_key(&root.join("src/lib.rs")), "{files:?}");
            assert!(files.keys().all(|p| !p.ends_with("big.bin")), "{files:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_checkout_goes_and_a_home_directory_never() {
        let home = crate::fsutil::home_dir();
        assert!(root_of(&home).is_err());
        assert!(root_of(Path::new("/")).is_err());
        assert!(!cross::is_here("no-such-program-here"));
        assert!(cross::is_here("sh"));
        assert_eq!(
            std::ffi::OsStr::new("--target=a"),
            for_targets(&os(&["build"]), &["a".into()])[1]
        );
    }
}
