//! The arguments the wrapper adds to every rustc command line: path remaps and the proc-macro
//! install name.

use crate::key::Roots;
use crate::toolchain::{self, TargetCfg};
use crate::{args, config, key};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// `--remap-path-prefix=<from>=<to>`.
fn remap(from: &Path, to: &str) -> OsString {
    let mut r = OsString::from("--remap-path-prefix=");
    r.push(from.as_os_str());
    r.push("=");
    r.push(to);
    r
}

/// Add the wrapper's arguments when the command line (run in `cwd`, environment `env`) parses,
/// so that outputs are identical across target dirs, checkouts and machines. Its remaps
/// ([`key::wrapper_remaps`], always all of them) come first after the tools, before any of the
/// user's arguments, in this order:
/// - the rust-src and rustc-src remaps, for those dirs the sysroot has;
/// - `--remap-path-prefix=<checkout>=/mmrc-src` when the compile has a checkout root
///   ([`key::src_root`]) and is not incremental (it is never cached, and the
///   user's own sources stay where debuggers look), and
///   `--remap-path-prefix=<target dir>=/mmrc-target` when it has a target dir: the
///   checkout's first, unless the checkout is inside the target dir, so that the
///   deeper root's comes last. Both roots are normalized lexically ([`key::lexical`]),
///   as the daemon's key reads them.
///
/// rustc lets the last matching remap win, so a target dir inside the checkout is remapped as
/// the target dir, a checkout inside the target dir as the checkout, and a sysroot (or
/// `--sysroot`) inside the checkout gets the checkout remap, not the rust-src one: its std paths
/// read `/mmrc-src/...` (rare). Any user remap that matches a path wins over all of these;
/// the daemon then keys the unit to its literal roots
/// ([`key::user_remap_overlaps`], which exempts only this exact prefix).
///
/// At the end, after the user's arguments, come the proc-macro install name and what fast
/// development builds add ([`crate::dev`]).
///
/// A command line the parser doesn't know (a newer rustc's flag: passed through uncached)
/// still gets the sysroot remaps, which need only the rustc, and nothing else.
///
/// `Err` hands back an info-only invocation, which goes straight to rustc unchanged.
pub(super) fn with_remaps_info(
    mut argv: Vec<OsString>,
    ntools: usize,
    cwd: &Path,
    env: &[(String, String)],
    state_dir: &Path,
) -> Result<Remapped, Vec<OsString>> {
    let rustc = Path::new(&argv[ntools - 1]).to_path_buf();
    let parsed = match args::parse(&argv[ntools..], cwd) {
        args::Parsed::Args(a) if a.info_only => return Err(argv),
        args::Parsed::Args(a) => Some(a),
        args::Parsed::Unsupported(_) => None,
    };
    let info = rustc_info(&rustc, cwd, env, state_dir);
    let fifo_jobserver = info
        .as_ref()
        .and_then(|i| i.release.as_deref())
        .is_some_and(reads_fifo_jobserver);
    let release = info.as_ref().and_then(|i| i.release.clone());
    let mut unlock = false;
    let ours = match parsed {
        Some(mut parsed) => {
            if is_proc_macro(&parsed) {
                parsed.target_cfg = target_cfg(&rustc, &parsed, info.as_ref(), env);
            }
            for arg in proc_macro_install_name(&parsed) {
                argv.push("-C".into());
                argv.push(arg);
            }
            let mut roots = Roots::of(&parsed, env);
            let cargo = crate::sys::parent_pid() as u32;
            let mode = crate::dev::mode_of(state_dir, env, cwd, roots.target.as_deref(), cargo);
            let added =
                crate::dev::added(&mode, &parsed, &roots, env, release.as_deref(), state_dir);
            argv.extend(added.args.into_iter().map(OsString::from));
            unlock = added.unlock;
            if parsed.incremental {
                // Never cached or shared (the daemon passes incremental compiles through), so
                // the checkout remap would buy nothing and only hide the user's own sources
                // from debuggers and coverage tools.
                roots.src = None;
            }
            wrapper_remaps(info, &parsed, &roots)
        }
        // Not UTF-8: nothing (a `--sysroot` could not be read).
        None => {
            let user: Option<Vec<String>> = argv[ntools..]
                .iter()
                .map(|a| a.to_str().map(str::to_owned))
                .collect();
            match user {
                Some(user) => {
                    let bare = args::RustcArgs {
                        argv: user,
                        cwd: cwd.to_path_buf(),
                        ..Default::default()
                    };
                    wrapper_remaps(info, &bare, &Roots::default())
                }
                None => Vec::new(),
            }
        }
    };
    argv.splice(ntools..ntools, ours);
    Ok(Remapped {
        argv,
        fifo_jobserver,
        unlock,
    })
}

/// [`with_remaps_info`]'s command line alone.
#[cfg(test)]
pub(super) fn with_remaps(
    argv: Vec<OsString>,
    ntools: usize,
    cwd: &Path,
    env: &[(String, String)],
    state_dir: &Path,
) -> Result<Vec<OsString>, Vec<OsString>> {
    with_remaps_info(argv, ntools, cwd, env, state_dir).map(|r| r.argv)
}

/// The command line with the wrapper's arguments ([`with_remaps_info`]), and what was learned
/// about its rustc on the way.
pub(super) struct Remapped {
    pub(super) argv: Vec<OsString>,
    /// The rustc reads a `fifo:` jobserver ([`reads_fifo_jobserver`]); false if unknown.
    pub(super) fifo_jobserver: bool,
    /// It has to run with `RUSTC_BOOTSTRAP=1` ([`crate::dev`]).
    pub(super) unlock: bool,
}

/// Whether a rustc of `release` (`rustc -vV`'s `release:`) reads a `--jobserver-auth=fifo:`
/// jobserver. Its bundled `jobserver` crate learnt the form in 0.1.26, first shipped in
/// stable 1.69.0 (1.68.2 has 0.1.24); prereleases count from 1.70. An older rustc fails to
/// read it and makes a jobserver of its own, dropping cargo's limit as well.
fn reads_fifo_jobserver(release: &str) -> bool {
    let (version, pre) = match release.split_once('-') {
        Some((v, _)) => (v, true),
        None => (release, false),
    };
    let mut parts = version.split('.').map(|p| p.parse::<u64>());
    let (Some(Ok(major)), Some(Ok(minor))) = (parts.next(), parts.next()) else {
        return false;
    };
    let first = if pre { 70 } else { 69 };
    (major, minor) >= (1, first)
}

/// Whether `rustdoc` reads a `fifo:` jobserver ([`reads_fifo_jobserver`]): by the release of
/// the `rustc` beside it, its toolchain's own or the same rustup's proxy. Unknown: no.
pub(super) fn rustdoc_reads_fifo(
    rustdoc: &Path,
    cwd: &Path,
    env: &[(String, String)],
    state_dir: &Path,
) -> bool {
    let rustc = rustdoc.with_file_name(crate::sys::fs::exe_name("rustc"));
    rustc_info(&rustc, cwd, env, state_dir)
        .and_then(|i| i.release)
        .is_some_and(|r| reads_fifo_jobserver(&r))
}

/// What the wrapper needs from `rustc -vV`, `rustc --print sysroot` and `rustc --print cfg`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RustcInfo {
    commit_hash: Option<String>,
    sysroot: Option<PathBuf>,
    /// `host:` of `rustc -vV`.
    host: Option<String>,
    /// The host's [`TargetCfg`], if `rustc --print cfg` gave one.
    host_cfg: Option<Arc<TargetCfg>>,
    /// `release:` of `rustc -vV`.
    release: Option<String>,
}

/// The version of [`RustcMemo`]'s format: a memo of another version is probed again.
const MEMO_VERSION: u32 = 1;

/// The on-disk memo of a [`RustcInfo`], with the sysroot snapshot it was taken under.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct RustcMemo {
    version: u32,
    commit_hash: Option<String>,
    sysroot: PathBuf,
    host: String,
    host_cfg: Option<TargetCfg>,
    release: Option<String>,
    /// BLAKE3 (hex) of [`crate::toolchain::snapshot`] when probed.
    snapshot: String,
    /// The `librustc_driver-*` dylib, if the sysroot has one.
    driver: Option<PathBuf>,
    /// (dev, ino, size, mtime ns) of `bin/rustc`, the driver and `lib/rustlib/<host>/lib`,
    /// taken with the snapshot: while all three match, the memo is trusted without
    /// walking the sysroot.
    stats: [Option<StatId>; 3],
}

/// A file's (dev, ino, size, mtime in ns).
type StatId = (u64, u64, u64, i128);

fn stat_id(p: &Path) -> Option<StatId> {
    use crate::sys::fs::MetadataExt;
    let m = std::fs::metadata(p).ok()?;
    let st = crate::sys::fs::stat_of(p, &m).ok()?;
    let mtime = i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec());
    Some((st.dev, st.ino, m.size(), mtime))
}

/// The driver dylib of `sysroot` ([`toolchain::drivers`]).
fn driver_of(sysroot: &Path) -> Option<PathBuf> {
    let (_, path) = toolchain::drivers(sysroot, cfg!(windows))
        .ok()?
        .into_iter()
        .next()?;
    Some(path)
}

/// The three `stat`s a memo is trusted on.
fn memo_stats(sysroot: &Path, host: &str, driver: Option<&Path>) -> [Option<StatId>; 3] {
    [
        stat_id(&crate::sys::fs::exe_path(&sysroot.join("bin/rustc"))),
        driver.and_then(stat_id),
        stat_id(&sysroot.join("lib/rustlib").join(host).join("lib")),
    ]
}

#[cfg(test)]
thread_local! {
    /// Sysroot walks ([`crate::toolchain::snapshot`]) this thread's `rustc_info` made.
    static WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// [`key::wrapper_remaps`] for `args` and `roots`, with `info`'s sysroot and commit hash (from
/// [`rustc_info`]; no source remaps without them), as rustc arguments.
fn wrapper_remaps(info: Option<RustcInfo>, args: &args::RustcArgs, roots: &Roots) -> Vec<OsString> {
    let (sysroot, hash) = info.map_or((None, None), |i| (i.sysroot, i.commit_hash));
    key::wrapper_remaps(args, roots, sysroot.as_deref(), hash.as_deref())
        .iter()
        .map(|(from, to)| remap(from, to))
        .collect()
}

/// [`RustcInfo`] for `rustc` as cargo gave it, through the daemon's toolchain resolution
/// ([`crate::toolchain::memo_key`], [`crate::toolchain::probe_rustc`]'s two runs, then `--print
/// cfg`): run as given (a rustup proxy dispatches on its name), memoized in
/// `<state_dir>/rustc-info/<hex>` and trusted while three `stat`s it recorded match (`bin/rustc`,
/// the driver, `lib/rustlib/<host>/lib`: no sysroot walk), else while the sysroot
/// [`crate::toolchain::snapshot`] is unchanged (a warm call runs no rustc; an in-place update is
/// probed again). `None` if `rustc -vV` fails; no sysroot if only `--print sysroot` does.
fn rustc_info(
    rustc: &Path,
    cwd: &Path,
    env: &[(String, String)],
    state_dir: &Path,
) -> Option<RustcInfo> {
    use crate::toolchain;
    let key = toolchain::memo_key(&[rustc.to_path_buf()], env, cwd);
    let memo = state_dir
        .join("rustc-info")
        .join(crate::hashcache::hex(&toolchain::memo_digest(&key)));
    // Without the dylib deps (they need `otool`): the commit hash and sysroot can only change
    // with `bin/rustc`, the driver or std, which the snapshot covers.
    let snap = |sysroot: &Path, host: &str| {
        #[cfg(test)]
        WALKS.with(|w| w.set(w.get() + 1));
        toolchain::snapshot(sysroot, host, &[])
            .ok()
            .map(|b| crate::hashcache::hex(blake3::hash(&b).as_bytes()))
    };
    let info = |m: RustcMemo| RustcInfo {
        commit_hash: m.commit_hash,
        sysroot: Some(m.sysroot),
        host: Some(m.host),
        host_cfg: m.host_cfg.map(Arc::new),
        release: m.release,
    };
    // The snapshot taken to check a memo whose stats changed, for the memo written below.
    let mut taken: Option<(PathBuf, String, String)> = None;
    if let Some(mut m) = std::fs::read(&memo)
        .ok()
        .and_then(|b| serde_json::from_slice::<RustcMemo>(&b).ok())
        .filter(|m| m.version == MEMO_VERSION)
    {
        // Three stats, no walk, while nothing changed.
        let now = memo_stats(&m.sysroot, &m.host, m.driver.as_deref());
        if now == m.stats {
            return Some(info(m));
        }
        // Something was touched: the walk decides.
        if let Some(s) = snap(&m.sysroot, &m.host) {
            if s == m.snapshot {
                m.stats = now;
                write_memo(state_dir, &memo, &m);
                return Some(info(m));
            }
            taken = Some((m.sysroot.clone(), m.host.clone(), s));
        }
    }
    let vv = toolchain::rustc_vv(rustc, env, cwd).ok()?;
    let commit_hash = toolchain::commit_hash(&vv);
    // A failed `--print sysroot` still leaves the hash for a `--sysroot` argument.
    let sysroot = toolchain::rustc_sysroot(rustc, env, cwd)
        .ok()
        .filter(|s| s.is_absolute());
    let host_cfg = toolchain::print_cfg(rustc, None, env, cwd).ok();
    // Best effort: without a memo (no sysroot, no host, no cfg, no snapshot, unwritable dir)
    // the next call asks rustc again.
    let host = toolchain::field(&vv, "host:");
    let release = toolchain::field(&vv, "release:");
    if let (Some(sysroot), Some(host)) = (&sysroot, host.clone())
        && host_cfg.is_some()
    {
        // Stats first: a change after them shows at the next check.
        let driver = driver_of(sysroot);
        let stats = memo_stats(sysroot, &host, driver.as_deref());
        let snapshot = match taken {
            Some((s, h, snapshot)) if s == *sysroot && h == host => Some(snapshot),
            _ => snap(sysroot, &host),
        };
        if let Some(snapshot) = snapshot {
            let m = RustcMemo {
                version: MEMO_VERSION,
                commit_hash: commit_hash.clone(),
                sysroot: sysroot.clone(),
                host,
                host_cfg: host_cfg.clone(),
                release: release.clone(),
                snapshot,
                driver,
                stats,
            };
            write_memo(state_dir, &memo, &m);
        }
    }
    Some(RustcInfo {
        commit_hash,
        sysroot,
        host,
        host_cfg: host_cfg.map(Arc::new),
        release,
    })
}

/// Write `m` to `memo` (aside, then renamed). Best effort.
fn write_memo(state_dir: &Path, memo: &Path, m: &RustcMemo) {
    let Ok(bytes) = serde_json::to_vec(m) else {
        return;
    };
    let _ = config::create_state_dir(state_dir)
        .and_then(|()| std::fs::create_dir_all(state_dir.join("rustc-info")))
        .and_then(|()| {
            let mut tmp = memo.to_path_buf().into_os_string();
            tmp.push(format!(".{}.tmp", std::process::id()));
            std::fs::write(&tmp, &bytes)?;
            std::fs::rename(&tmp, memo).inspect_err(|_| {
                let _ = std::fs::remove_file(&tmp);
            })
        });
}

/// A proc-macro crate compile (not its test harness): the only kind whose target cfg the
/// wrapper needs ([`proc_macro_install_name`]).
fn is_proc_macro(parsed: &args::RustcArgs) -> bool {
    !parsed.test && parsed.crate_types == [args::CrateType::ProcMacro]
}

/// The compile's [`TargetCfg`]: the memoized host cfg from `info` when it targets the host, else
/// `rustc --print cfg --target <target>` run now (cross-compiled proc macros are rare). `None`
/// if rustc can't say.
fn target_cfg(
    rustc: &Path,
    parsed: &args::RustcArgs,
    info: Option<&RustcInfo>,
    env: &[(String, String)],
) -> Option<Arc<TargetCfg>> {
    let host = info.and_then(|i| i.host.as_deref());
    match parsed.target.as_deref() {
        None => info?.host_cfg.clone(),
        Some(t) if Some(t) == host => info?.host_cfg.clone(),
        Some(t) => toolchain::print_cfg(rustc, Some(t), env, &parsed.cwd)
            .ok()
            .map(Arc::new),
    }
}

/// On Apple targets a dylib's install name (`LC_ID_DYLIB`) defaults to its output path, so a
/// proc macro built in one target dir names that dir and could never be shared. Proc macros are
/// only `dlopen`ed by rustc, by path, so `@rpath/<file name>` is as good and the same in every
/// target dir. Not for `dylib`/`cdylib`, which users may link against. The `-C` values that set
/// it, in the form the linker takes ([`link_driver`]): `-Wl,`-joined through a C compiler, the
/// bare option pair for ld64 itself. None if the target cfg ([`args::RustcArgs::target_cfg`]) is
/// not known or not Apple's, if the command line already sets an install name
/// ([`sets_install_name`]), or if the linker flavor is another platform's.
fn proc_macro_install_name(parsed: &args::RustcArgs) -> Vec<OsString> {
    use crate::args::EmitKind;
    if !is_proc_macro(parsed)
        || !parsed
            .target_cfg
            .as_deref()
            .is_some_and(TargetCfg::is_apple)
        || sets_install_name(&parsed.argv)
    {
        return Vec::new();
    }
    let link = parsed
        .emit
        .iter()
        .find(|e| e.kind == EmitKind::Link)
        .and_then(|e| e.path.clone())
        .or_else(|| parsed.output.clone())
        .or_else(|| {
            crate::outputs::expected_outputs(parsed)
                .into_iter()
                .find(|p| p.extension().is_some_and(|x| x == "dylib"))
        });
    let Some(file) = link.as_deref().and_then(Path::file_name) else {
        return Vec::new();
    };
    let mut name = OsString::from("@rpath/");
    name.push(file);
    let link_arg = |v: &std::ffi::OsStr| {
        let mut a = OsString::from("link-arg=");
        a.push(v);
        a
    };
    match link_driver(parsed) {
        LinkDriver::Cc => {
            let mut v = OsString::from("-Wl,-install_name,");
            v.push(&name);
            vec![link_arg(&v)]
        }
        LinkDriver::Ld => vec![link_arg("-install_name".as_ref()), link_arg(&name)],
        LinkDriver::Other => Vec::new(),
    }
}

/// How rustc runs an Apple target's linker ([`link_driver`]).
#[derive(Debug, PartialEq, Eq)]
enum LinkDriver {
    /// Through a C compiler (`cc`, `clang`: the Apple targets' default): link args go to it,
    /// and linker options need `-Wl,`.
    Cc,
    /// ld64 or ld64.lld directly: link args are linker options as they are.
    Ld,
    /// A flavor of another platform (the link fails either way): no install name.
    Other,
}

/// How rustc will run the linker for `parsed`, as rustc 1.88..=1.101 infers it: the last
/// `-C linker-flavor` wins over everything (the legacy names, and the unstable `<os>[-lld][-cc]`
/// ones); else a `-C linker`'s file stem gives the hint rustc takes from it (a trailing
/// `-<digits>` dropped: `clang-18` is `clang`), and a name it draws no hint from keeps the
/// target's default, a C compiler.
fn link_driver(parsed: &args::RustcArgs) -> LinkDriver {
    if let Some(flavor) = last_codegen(&parsed.argv, "linker-flavor") {
        return match flavor.as_str() {
            "gcc" | "em" => LinkDriver::Cc,
            f if f.ends_with("-cc") => LinkDriver::Cc,
            "ld" | "ld64.lld" | "darwin" | "darwin-lld" => LinkDriver::Ld,
            _ => LinkDriver::Other,
        };
    }
    let Some(stem) = parsed
        .linker
        .as_deref()
        .and_then(Path::file_stem)
        .and_then(|s| s.to_str())
    else {
        return LinkDriver::Cc;
    };
    let stem = match stem.split_once('-') {
        Some((name, v)) if !v.is_empty() && v.bytes().all(|c| c.is_ascii_digit()) => name,
        _ => stem,
    };
    let direct = ["wasm-ld", "lld", "rust-lld", "lld-link", "ld", "link"].contains(&stem)
        || stem.ends_with("-wasm-ld")
        || stem.ends_with("-ld");
    if direct {
        LinkDriver::Ld
    } else {
        LinkDriver::Cc
    }
}

/// The value of the last `-C <name>=<value>` in `argv` ([`args::flag_values`]).
fn last_codegen(argv: &[String], name: &str) -> Option<String> {
    args::flag_values(argv, &["-C", "--codegen"])
        .iter()
        .rev()
        .find_map(|o| Some(o.strip_prefix(name)?.strip_prefix('=')?.to_string()))
}

/// Whether the command line sets an install name itself: a `-C link-arg(s)` (or
/// `-Z pre-link-arg(s)`) value passing the linker's `-install_name` (or `-dylib_install_name`)
/// option, `-Wl,`-joined or as its own argument, or `-Z osx-rpath-install-name`. Text that only
/// contains "install_name" (a path) is not an option.
pub(crate) fn sets_install_name(argv: &[String]) -> bool {
    let install_name = |o: &str| matches!(o, "-install_name" | "-dylib_install_name");
    let link_arg = |v: &str| {
        v.split_whitespace()
            .any(|word| match word.strip_prefix("-Wl,") {
                Some(list) => list.split(',').any(install_name),
                None => install_name(word),
            })
    };
    key::link_arg_values(argv).iter().any(|v| link_arg(v))
        || args::flag_values(argv, &["-Z"])
            .iter()
            .any(|v| v.split('=').next() == Some("osx-rpath-install-name"))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::test_util::os;
    use std::process::Command;

    fn macos_args(extra: &[&str]) -> args::RustcArgs {
        let mut v = vec![
            "--crate-name",
            "pm",
            "--edition=2021",
            "src/lib.rs",
            "--emit=dep-info,metadata,link",
            "--out-dir",
            "/w/t/debug/build/pm/abc/out",
            "-C",
            "extra-filename=-abc",
            "--target",
            "aarch64-apple-darwin",
        ];
        v.extend_from_slice(extra);
        let mut a = args::parse(&os(&v), Path::new("/w")).unwrap();
        a.target_cfg = Some(cfg("macos"));
        a
    }

    fn cfg(os: &str) -> Arc<TargetCfg> {
        Arc::new(TargetCfg {
            os: os.into(),
            family: "unix".into(),
            env: String::new(),
            names: None,
        })
    }

    /// The install name's `-C` values, space-joined; `None` without one.
    fn install_name(extra: &[&str]) -> Option<String> {
        let got = proc_macro_install_name(&macos_args(extra));
        let got: Vec<String> = got.into_iter().map(|a| a.into_string().unwrap()).collect();
        (!got.is_empty()).then(|| got.join(" "))
    }

    /// The `-Wl,` form only when rustc drives the linker through a C compiler; the bare
    /// `-install_name <name>` pair when it runs ld64 or ld64.lld itself (`-C linker-flavor`,
    /// or a `-C linker` whose name says so, as rustc infers it); none for a flavor of another
    /// platform.
    #[test]
    fn install_name_follows_the_linker_flavor() {
        let cc = Some("link-arg=-Wl,-install_name,@rpath/libpm-abc.dylib".to_string());
        let direct = Some("link-arg=-install_name link-arg=@rpath/libpm-abc.dylib".to_string());
        let pm = |extra: &[&str]| {
            let mut v = vec!["--crate-type", "proc-macro"];
            v.extend_from_slice(extra);
            install_name(&v)
        };
        for extra in [
            &[][..],
            &["-C", "linker=clang"][..],
            &["-C", "linker=/usr/bin/cc"][..],
            &["-Clinker=/opt/x/aarch64-apple-darwin-gcc"][..],
            &["-C", "linker=/opt/x/clang-18"][..],
            // A name rustc draws no hint from: the target's default, a C compiler.
            &["-C", "linker=/opt/x/my-link-wrapper"][..],
            &["-C", "linker=/opt/x/ld64.lld"][..],
            &["-C", "linker-flavor=gcc"][..],
            &["-C", "linker-flavor=darwin-cc"][..],
            &["-C", "linker-flavor=darwin-lld-cc"][..],
            &["-C", "linker=rust-lld", "-C", "linker-flavor=darwin-lld-cc"][..],
        ] {
            assert_eq!(pm(extra), cc, "{extra:?}");
        }
        for extra in [
            &["-C", "linker-flavor=darwin-lld"][..],
            &["-C", "linker-flavor=ld64.lld"][..],
            &["-Clinker-flavor=ld"][..],
            &["--codegen", "linker-flavor=darwin"][..],
            &["-C", "linker_flavor=darwin"][..],
            &["-C", "linker=rust-lld"][..],
            &["-C", "linker=/usr/bin/ld"][..],
            &["-C", "linker=/opt/x/aarch64-apple-darwin-ld"][..],
            &["-C", "linker=/opt/x/ld.lld"][..],
            &["-C", "linker=lld"][..],
            &["-C", "linker-flavor=gcc", "-C", "linker-flavor=ld64.lld"][..],
            &["-C", "linker=clang", "-C", "linker-flavor=darwin-lld"][..],
        ] {
            assert_eq!(pm(extra), direct, "{extra:?}");
        }
        for extra in [
            &["-C", "linker-flavor=msvc"][..],
            &["-C", "linker-flavor=wasm-ld"][..],
            &["-C", "linker-flavor=bpf-linker"][..],
        ] {
            assert_eq!(pm(extra), None, "{extra:?}");
        }
    }

    #[test]
    fn rpath_install_name_only_for_macos_proc_macros() {
        let want = Some("link-arg=-Wl,-install_name,@rpath/libpm-abc.dylib".to_string());
        assert_eq!(install_name(&["--crate-type", "proc-macro"]), want);
        for t in ["lib", "rlib", "bin", "dylib", "cdylib", "staticlib"] {
            assert_eq!(install_name(&["--crate-type", t]), None, "{t}");
        }
        assert_eq!(install_name(&[]), None, "default crate type is bin");
        assert_eq!(
            install_name(&["--crate-type", "proc-macro", "--test"]),
            None,
            "a test harness is a bin"
        );
        // Linux has no install names, and an unknown target gets none.
        let mut linux = macos_args(&["--crate-type", "proc-macro"]);
        linux.target_cfg = Some(cfg("linux"));
        assert!(proc_macro_install_name(&linux).is_empty());
        linux.target_cfg = None;
        assert!(proc_macro_install_name(&linux).is_empty());
        // `-o` names the file.
        assert_eq!(
            install_name(&["--crate-type", "proc-macro", "-o", "/w/x/custom.dylib"]),
            Some("link-arg=-Wl,-install_name,@rpath/custom.dylib".to_string())
        );
    }

    #[test]
    fn rpath_install_name_skipped_when_already_set() {
        for extra in [
            &["-C", "link-arg=-Wl,-install_name,/opt/libpm.dylib"][..],
            &["-Clink-args=-Wl,-install_name,@loader_path/x.dylib"][..],
            &["-Zosx-rpath-install-name"][..],
            &["-Z", "osx-rpath-install-name"][..],
            &["-Zosx_rpath_install_name"][..],
            &["-C", "link_arg=-Wl,-install_name,/opt/libpm.dylib"][..],
            &["-C", "link-arg=-Xlinker", "-C", "link-arg=-install_name"][..],
            &["-Clink-args=-Wl,-dylib_install_name,/x -Wl,-rpath,/y"][..],
        ] {
            let mut v = vec!["--crate-type", "proc-macro"];
            v.extend_from_slice(extra);
            assert_eq!(install_name(&v), None, "{extra:?}");
        }
    }

    /// Only the linker option counts, not the text in a path.
    #[test]
    fn install_name_in_a_path_is_not_a_skip() {
        let want = Some("link-arg=-Wl,-install_name,@rpath/libpm-abc.dylib".to_string());
        for extra in [
            &["-C", "link-arg=/x/install_name_dir/foo.o"][..],
            &["-Clink-args=-L/x/osx-rpath-install-name -Wl,-rpath,/install_name"][..],
            &["--cfg", "install_name"][..],
        ] {
            let mut v = vec!["--crate-type", "proc-macro"];
            v.extend_from_slice(extra);
            assert_eq!(install_name(&v), want, "{extra:?}");
        }
    }

    /// The wrapper's remaps come first and complete, whatever the user's remaps
    /// (theirs, after them, win where they match); the user's arguments follow unchanged.
    #[test]
    fn wrapper_prefix_complete_whatever_the_user_remaps() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path().join("ws");
        let state = d.path().join("state");
        let t = ws.join("target");
        let ours = |user: &str| {
            let mut argv = member_compile(&ws, NO_RUSTC, "a/src/lib.rs");
            argv.push(user.into());
            let got = with_remaps(argv.clone(), 1, &ws, &[], &state).unwrap();
            let k = got.len() - argv.len();
            assert_eq!(got[0], argv[0]);
            assert_eq!(&got[k + 1..], &argv[1..], "the user's args, last");
            got[1..k + 1].to_vec()
        };
        for user in [
            format!("--remap-path-prefix={}=/mine", t.display()),
            format!("--remap-path-prefix={}/=/mine", t.display()),
            format!("--remap-path-prefix={}=/co", ws.display()),
            format!("--remap-path-prefix={}=/mmrc-src", ws.display()),
            format!("--remap-path-prefix={}=/mmrc-target", t.display()),
            format!("--remap-path-prefix={}=~", d.path().display()),
            format!("--remap-path-prefix={}/debug=/x", t.display()),
            "--remap-path-prefix=/elsewhere=/x".to_string(),
        ] {
            assert_eq!(ours(&user), root_remaps(&ws), "{user}");
        }
    }

    /// With a real rustc and the target dir inside the checkout (cargo's default
    /// layout): the path rustc writes for a file in the target dir is the user's rewrite when
    /// the user remaps the target dir or a dir inside it, and ours otherwise.
    #[test]
    fn real_rustc_prints_the_user_remap_of_the_target_dir() {
        let d = tempfile::tempdir().unwrap();
        // Symlinks resolved, as the wrapper sees its cwd.
        let ws = d.path().canonicalize().unwrap().join("ws");
        let state = d.path().join("state");
        let t = ws.join("target");
        let argv = member_compile(&ws, "rustc", "a/src/main.rs");
        let out = t.join("debug/build/a/abc/out");
        let g = out.join("g.rs");
        std::fs::write(&g, "const G: &str = file!();\n").unwrap();
        std::fs::create_dir_all(ws.join("a/src")).unwrap();
        std::fs::write(
            ws.join("a/src/main.rs"),
            format!(
                "include!({:?});\nfn main() {{ println!(\"{{G}}\"); }}\n",
                g.to_str().unwrap()
            ),
        )
        .unwrap();
        let printed = |user: &[String]| {
            let mut argv = argv.clone();
            let i = argv.iter().position(|a| a == "lib").unwrap();
            argv[i] = "bin".into();
            argv.extend(user.iter().map(OsString::from));
            let got = with_remaps(argv, 1, &ws, &[], &state).unwrap();
            let rustc = Command::new(&got[0])
                .env("MMRC_DISABLE", "1")
                .args(&got[1..])
                .current_dir(&ws)
                .output()
                .unwrap();
            assert!(rustc.status.success(), "{rustc:?}");
            let run = Command::new(out.join("a")).output().unwrap();
            String::from_utf8(run.stdout).unwrap().trim().to_string()
        };
        assert_eq!(
            printed(&[]),
            "/mmrc-target/debug/build/a/abc/out/g.rs",
            "ours without a user remap"
        );
        let mine = format!("--remap-path-prefix={}=/mine", t.display());
        assert_eq!(printed(&[mine]), "/mine/debug/build/a/abc/out/g.rs");
        let inner = format!("--remap-path-prefix={}/debug=/dbg", t.display());
        assert_eq!(printed(&[inner]), "/dbg/build/a/abc/out/g.rs");
        // A user remap with our checkout remap's very text, after ours, wins too: target
        // paths then carry their place in the checkout, which the daemon must key.
        let same_as_ours = format!("--remap-path-prefix={}=/mmrc-src", ws.display());
        assert_eq!(
            printed(&[same_as_ours]),
            "/mmrc-src/target/debug/build/a/abc/out/g.rs"
        );
    }

    /// What a real rustc needs from this process's environment: its PATH, and where rustup keeps
    /// its toolchains when that is not the default place.
    fn toolchain_env() -> Vec<(String, String)> {
        ["PATH", "RUSTUP_HOME"]
            .into_iter()
            .filter_map(|k| Some((k.to_string(), std::env::var(k).ok()?)))
            .collect()
    }

    /// With a real rustc: a checkout inside its target dir (as `cargo package` verifies
    /// one), at different places in two target dirs (`t1/package/foo`, `t2/x/foo`). The
    /// wrapper's checkout remap comes after its target dir remap, so the checkout's paths read
    /// `/mmrc-src/...` in both: the outputs are identical and so are the prekeys.
    #[test]
    fn real_rustc_checkout_inside_target_dir_shares() {
        let d = tempfile::tempdir().unwrap();
        // Symlinks resolved, as the wrapper sees its cwd.
        let root = d.path().canonicalize().unwrap();
        let state = root.join("state");
        let build = |t: &Path, at: &str| {
            let ws = t.join(at);
            let out = t.join("debug/deps");
            std::fs::create_dir_all(ws.join("src")).unwrap();
            std::fs::create_dir_all(&out).unwrap();
            std::fs::write(t.join(".rustc_info.json"), "{}").unwrap();
            std::fs::write(
                ws.join("src/lib.rs"),
                "pub const F: &str = file!();\n\
                 pub fn f(x: Option<u8>) -> u8 { x.unwrap() }\n",
            )
            .unwrap();
            let argv = os(&[
                "rustc",
                "--crate-name",
                "foo",
                "--edition=2021",
                "src/lib.rs",
                "--crate-type",
                "lib",
                "--emit=link",
                "-C",
                "metadata=abc",
                "--out-dir",
                out.to_str().unwrap(),
            ]);
            let mut env = toolchain_env();
            env.push(("CARGO_MANIFEST_DIR".to_string(), ws.display().to_string()));
            let got = with_remaps(argv, 1, &ws, &env, &state).unwrap();
            let rustc = Command::new(&got[0])
                .env("MMRC_DISABLE", "1")
                .args(&got[1..])
                .current_dir(&ws)
                .output()
                .unwrap();
            assert!(rustc.status.success(), "{rustc:?}");
            let rlib = std::fs::read(out.join("libfoo.rlib")).unwrap();
            let parsed = args::parse(&got[1..], &ws).unwrap();
            let info = rustc_info(Path::new("rustc"), &ws, &env, &state).unwrap();
            let tc = toolchain::Toolchain {
                fingerprint: [7; 32],
                cross_base: [0; 32],
                link_tools: [0; 32],
                host: info.host.unwrap(),
                release: "1.100.0".into(),
                commit: info.commit_hash.unwrap_or_default(),
                sysroot: info.sysroot.unwrap(),
            };
            let roots = Roots::of(&parsed, &env);
            assert_eq!(roots.src.as_deref(), Some(ws.as_path()));
            assert_eq!(roots.target.as_deref(), Some(t));
            assert!(!key::user_remap_overlaps(&parsed, &roots, &tc));
            let link = key::LinkMemo::fixed(key::HostLinkInfo::default());
            let hc = crate::hashcache::HashCache::new();
            let k = key::prekey(&tc, &parsed, &env, &[], false, &hc, &link).unwrap();
            (rlib, k)
        };
        let (a, ka) = build(&root.join("t1"), "package/foo");
        let (b, kb) = build(&root.join("t2"), "x/foo");
        let has = |rlib: &[u8], s: &str| rlib.windows(s.len()).any(|w| w == s.as_bytes());
        assert!(has(&a, "/mmrc-src/src/lib.rs"), "the checkout's remap wins");
        assert!(!has(&a, "/mmrc-target/package"));
        assert!(a == b, "identical outputs");
        assert_eq!(ka, kb, "equal prekeys");
    }

    /// What the daemon would store for one compile of [`layout_unit`]: the key it is stored
    /// under (the full key, or its bound key when an output or the `.d` names a root, as
    /// [`crate::daemon::ingest::ingest`] decides) and every output it would hand another
    /// request under that key: the outputs' bytes, the `.d` normalized, and what a bin prints.
    struct Stored {
        key: crate::Digest,
        outputs: Vec<(&'static str, Vec<u8>)>,
    }

    /// One layout of [`layout_unit`]: its lib and its bin, the lib's prekey, and whether the lib
    /// is bound to its roots.
    struct LayoutUnit {
        name: &'static str,
        lib: Stored,
        bin: Stored,
        key: crate::Digest,
        bound: bool,
    }

    /// Run `argv` (tools first) through [`with_remaps`] and the PATH rustc in `ws` with `env`,
    /// and model what the daemon stores for it, reading `outputs` (label, file) back.
    fn layout_compile(
        name: &str,
        argv: Vec<OsString>,
        ws: &Path,
        env: &[(String, String)],
        state: &Path,
        outputs: &[(&'static str, PathBuf)],
    ) -> (Stored, crate::Digest, bool) {
        use crate::daemon::ingest;
        let got = with_remaps(argv, 1, ws, env, state).unwrap();
        let rustc = Command::new(&got[0])
            .args(&got[1..])
            .envs(env.iter().cloned())
            .env("MMRC_DISABLE", "1")
            .current_dir(ws)
            .output()
            .unwrap();
        assert!(rustc.status.success(), "{name}: {rustc:?}");
        let parsed = args::parse(&got[1..], ws).unwrap();
        let info = rustc_info(Path::new("rustc"), ws, env, state).unwrap();
        let tc = toolchain::Toolchain {
            fingerprint: [7; 32],
            cross_base: [0; 32],
            link_tools: [0; 32],
            host: info.host.unwrap(),
            release: "1.100.0".into(),
            commit: info.commit_hash.unwrap_or_default(),
            sysroot: info.sysroot.unwrap(),
        };
        let roots = Roots::of(&parsed, env);
        let bound = key::bound_to_roots(&parsed, &roots, &tc);
        let link = key::LinkMemo::fixed(key::HostLinkInfo::default());
        let hc = crate::hashcache::HashCache::new();
        let prekey = key::prekey(&tc, &parsed, env, &[], false, &hc, &link).unwrap();
        let abs = ingest::read_abs_manifest(&parsed).unwrap().unwrap();
        let manifest = ingest::normalize_manifest(&abs, &roots).unwrap();
        let full = key::full_key(&prekey, &manifest, env, &hc, &roots).unwrap();
        let needles = ingest::needles(&roots);
        let has = |hay: &[u8]| {
            needles
                .iter()
                .any(|n| hay.windows(n.len()).any(|w| w == n.as_slice()))
        };
        let mut dir_bound = ingest::mentions_target(&manifest, &needles);
        let mut stored = vec![
            // Stored as `ingest` stores them.
            ("stdout", roots.normalize_bytes(&rustc.stdout)),
            ("stderr", roots.normalize_bytes(&rustc.stderr)),
        ];
        for (label, file) in outputs {
            let bytes = std::fs::read(file).unwrap();
            if file.extension().is_some_and(|x| x == "d") {
                // Stored normalized, as `ingest` does.
                let norm = ingest::rewrite_dep_info(&bytes, &roots, &Roots::default()).unwrap();
                dir_bound |= has(&norm);
                stored.push((*label, norm));
            } else {
                dir_bound |= ingest::scan(file, &needles) == crate::store::Occurrence::Bound;
                stored.push((*label, bytes));
            }
        }
        let key = if dir_bound {
            key::bound_key(&full, &roots)
        } else {
            full
        };
        let stored = Stored {
            key,
            outputs: stored,
        };
        (stored, prekey, bound)
    }

    /// Compile crate `foo` (a lib) and `bar` (a bin) in checkout `ws` (rustc's cwd, canonical)
    /// into target dir `t` (as cargo would spell it in `--out-dir` and `OUT_DIR`) through
    /// [`with_remaps`] and the PATH rustc: `foo` with debuginfo, emitting its rlib, rmeta and
    /// `.d`, its paths from `file!()` of the relative input, an `include!` through
    /// `CARGO_MANIFEST_DIR` and one through `OUT_DIR`; `bar` printing `env!("OUT_DIR")`.
    fn layout_unit(name: &'static str, ws: &Path, t: &Path, state: &Path) -> LayoutUnit {
        layout_unit_in(name, ws, t, ws, state)
    }

    /// [`layout_unit`] with `CARGO_MANIFEST_DIR` spelled `manifest_dir`, which holds `g.rs`.
    fn layout_unit_in(
        name: &'static str,
        ws: &Path,
        t: &Path,
        manifest_dir: &Path,
        state: &Path,
    ) -> LayoutUnit {
        let out = t.join("debug/deps");
        let out_dir = t.join("debug/build/foo-1/out");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(manifest_dir.join("src")).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::write(t.join(".rustc_info.json"), "{}").unwrap();
        std::fs::write(
            ws.join("src/lib.rs"),
            "pub const F: &str = file!();\n\
             include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/src/g.rs\"));\n\
             include!(concat!(env!(\"OUT_DIR\"), \"/o.rs\"));\n\
             pub fn f(x: Option<u8>) -> u8 { x.unwrap() }\n",
        )
        .unwrap();
        std::fs::write(
            manifest_dir.join("src/g.rs"),
            "pub const G: &str = file!();\nfn unused_g() {}\n",
        )
        .unwrap();
        std::fs::write(ws.join("src/main.rs"), MAIN_PRINTS_OUT_DIR).unwrap();
        std::fs::write(
            out_dir.join("o.rs"),
            "pub const O: &str = file!();\nfn unused_o() {}\n",
        )
        .unwrap();
        let mut env = toolchain_env();
        env.push((
            "CARGO_MANIFEST_DIR".to_string(),
            manifest_dir.display().to_string(),
        ));
        env.push(("OUT_DIR".to_string(), out_dir.display().to_string()));
        let compile = |krate: &str, input: &str, kind: &str, emit: &str, debuginfo: &str| {
            os(&[
                "rustc",
                "--crate-name",
                krate,
                "--edition=2021",
                "--error-format=json",
                input,
                "--crate-type",
                kind,
                &format!("--emit={emit}"),
                "-C",
                &format!("debuginfo={debuginfo}"),
                "-C",
                "metadata=abc",
                "--out-dir",
                out.to_str().unwrap(),
            ])
        };
        let (lib, key, bound) = layout_compile(
            name,
            compile("foo", "src/lib.rs", "lib", "dep-info,metadata,link", "2"),
            ws,
            &env,
            state,
            &[
                ("rlib", out.join("libfoo.rlib")),
                ("rmeta", out.join("libfoo.rmeta")),
                ("lib .d", out.join("foo.d")),
            ],
        );
        let warned = |(l, b): &(&str, Vec<u8>)| *l == "stderr" && !b.is_empty();
        assert!(lib.outputs.iter().any(warned), "{name}: the lib warns");
        // No debuginfo: a bin's debug map names its own object files, which the daemon shares
        // on purpose (`Occurrence::DebugMapOnly`).
        let (mut bin, _, _) = layout_compile(
            name,
            compile("bar", "src/main.rs", "bin", "dep-info,link", "0"),
            ws,
            &env,
            state,
            &[("bin", out.join("bar")), ("bin .d", out.join("bar.d"))],
        );
        let run = Command::new(out.join("bar")).output().unwrap();
        assert!(run.status.success(), "{name}: {run:?}");
        bin.outputs.push(("bin stdout", run.stdout));
        LayoutUnit {
            name,
            lib,
            bin,
            key,
            bound,
        }
    }

    /// A bin printing its `OUT_DIR`.
    const MAIN_PRINTS_OUT_DIR: &str = "fn main() { println!(\"{}\", env!(\"OUT_DIR\")); }\n";

    /// The target dir cargo spells for a package at `ws` with `CARGO_TARGET_DIR=<dir>` (`env`)
    /// or `build.target-dir = "<dir>"` in `<ws>/.cargo/config.toml`, as its rustc invocation's
    /// `--out-dir` shows ([`key::target_dir`]). Real cargo, offline, in a temp `CARGO_HOME`, with
    /// a wrapper logging rustc's arguments.
    fn cargo_target_spelling(ws: &Path, dir: &str, env: bool, tmp: &Path) -> PathBuf {
        use crate::sys::fs::PermissionsExt;
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            "[package]\nname = \"spell\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(ws.join("src/lib.rs"), "").unwrap();
        let log = tmp.join("argv.log");
        let wrapper = tmp.join("log-wrapper");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\ncase \"$*\" in *--crate-name*) printf '%s\\n' \"$@\" > {};; esac\n\
                 exec \"$@\"\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let mut c = Command::new(cargo);
        c.args(["build", "--offline", "-q"])
            .current_dir(ws)
            .env("CARGO_HOME", tmp.join("cargo-home"))
            .env("RUSTC_WRAPPER", &wrapper)
            .env("RUSTC", "rustc")
            .env("MMRC_DISABLE", "1");
        for v in [
            "CARGO_TARGET_DIR",
            "CARGO_BUILD_TARGET_DIR",
            "CARGO_BUILD_BUILD_DIR",
            "RUSTC_WORKSPACE_WRAPPER",
            "RUSTFLAGS",
            "CARGO_ENCODED_RUSTFLAGS",
            "CARGO_BUILD_RUSTFLAGS",
            "CARGO_INCREMENTAL",
        ] {
            c.env_remove(v);
        }
        if env {
            c.env("CARGO_TARGET_DIR", dir);
        } else {
            std::fs::create_dir_all(ws.join(".cargo")).unwrap();
            std::fs::write(
                ws.join(".cargo/config.toml"),
                format!("[build]\ntarget-dir = {dir:?}\n"),
            )
            .unwrap();
        }
        let o = c.output().unwrap();
        assert!(o.status.success(), "cargo: {o:?}");
        let argv: Vec<OsString> = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .skip(1)
            .map(OsString::from)
            .collect();
        let parsed = args::parse(&argv, ws).unwrap();
        key::target_dir(&parsed).expect("cargo's target dir")
    }

    /// With a real rustc: checkout
    /// and target dir laid out every way (nested either way at several depths, disjoint, equal,
    /// through symlinks, the target dir spelled with `//`, `/./` or `..`, cargo's own `../x`
    /// spellings of `CARGO_TARGET_DIR` and `build.target-dir`, one dir spelled two ways, a
    /// nested checkout named only by components), one lib and one bin each in its own dir. No
    /// two may be stored under one key with any output different (rlib, rmeta, `.d`, rustc's
    /// stdout and stderr as stored, the bin and what it prints); the equal layouts share however
    /// the target dir is spelled, `..` included, and nothing is bound.
    #[test]
    fn real_rustc_root_layouts_never_share_different_bytes() {
        let d = tempfile::tempdir().unwrap();
        // Symlinks resolved, as the wrapper sees its cwd.
        let root = d.path().canonicalize().unwrap();
        let state = root.join("state");
        let dir = |name: &str| root.join(name);
        let spelled = |s: String| PathBuf::from(s);
        let mut units = Vec::new();
        let mut add = |name: &'static str, ws: PathBuf, t: PathBuf| {
            units.push(layout_unit(name, &ws, &t, &state));
        };
        // The target dir inside the checkout.
        add("tic1", dir("tic1/w"), dir("tic1/w/target"));
        add("tic2", dir("tic2/w"), dir("tic2/w/x/y/tgt"));
        // The checkout inside the target dir.
        add("cit1", dir("cit1/t/package/foo-0.1.0"), dir("cit1/t"));
        add("cit2", dir("cit2/t/a/b/c/d/foo"), dir("cit2/t"));
        let dbl2 = dir("citdbl/dbl2");
        add(
            "citdbl",
            dbl2.join("package/foo"),
            spelled(format!("{}//dbl2", dir("citdbl").display())),
        );
        // Disjoint.
        add("dj1", dir("dj1/w"), dir("dj1/t"));
        add("dj2", dir("dj2/w"), dir("dj2/other/t2"));
        // Equal, spelled as the cwd, with `//` and with `/./`.
        add("id1", dir("id1/ws"), dir("id1/ws"));
        add("id2", dir("id2/deeper/ws"), dir("id2/deeper/ws"));
        add(
            "iddbl",
            dir("iddbl/dbl1/ws"),
            spelled(format!("{}/dbl1//ws", dir("iddbl").display())),
        );
        add(
            "iddot",
            dir("iddot/ws"),
            spelled(format!("{}/./ws", dir("iddot").display())),
        );
        // Through symlinks: a target dir linked to the dir holding the checkout, and a linked
        // `target` inside the checkout.
        std::fs::create_dir_all(dir("symreal/real")).unwrap();
        crate::sys::fs::symlink(dir("symreal/real"), dir("symreal/link")).unwrap();
        add("symreal", dir("symreal/real/ws"), dir("symreal/link"));
        std::fs::create_dir_all(dir("symtic/w")).unwrap();
        std::fs::create_dir_all(dir("symtic/elsewhere")).unwrap();
        crate::sys::fs::symlink(dir("symtic/elsewhere"), dir("symtic/w/target")).unwrap();
        add("symtic", dir("symtic/w"), dir("symtic/w/target"));
        // A target dir spelled with `..`, twice.
        for name in ["dotdot1", "dotdot2"] {
            std::fs::create_dir_all(dir(name).join("w/x")).unwrap();
            add(name, dir(name).join("w"), dir(name).join("w/x/../target"));
        }
        // `../x` as cargo spells it, from `CARGO_TARGET_DIR` and `build.target-dir`.
        for (name, env) in [
            ("upenv1", true),
            ("upenv2", true),
            ("upcfg1", false),
            ("upcfg2", false),
        ] {
            let ws = dir(name).join("w");
            let tmp = dir(&format!("{name}-cargo"));
            std::fs::create_dir_all(&tmp).unwrap();
            let t = cargo_target_spelling(&ws, "../x", env, &tmp);
            assert_eq!(t, ws.join("../x"), "{name}: cargo keeps `..`");
            assert_eq!(
                t.as_os_str(),
                ws.join("../x").as_os_str(),
                "{name}: verbatim"
            );
            add(name, ws, t);
        }
        // One target dir spelled two ways (`t/a`, `t/.//a`) for one checkout.
        add("sp1", dir("sp/w"), dir("sp/t/a"));
        add(
            "sp2",
            dir("sp/w"),
            spelled(format!("{}/.//a", dir("sp/t").display())),
        );
        // Byte vs component: text naming the checkout `<t>/pkg`
        // only by components (`<t>/./pkg`) gets the checkout's remap from rustc; the same text
        // where `<t>/pkg` is not the checkout gets the target dir's.
        for (name, ws, t) in [("xa", "xa/t/pkg", "xa/t"), ("xb", "xb/u/zzz", "xb/u")] {
            let md = spelled(format!("{}/./pkg", dir(t).display()));
            units.push(layout_unit_in(name, &dir(ws), &dir(t), &md, &state));
        }

        let mut collisions = Vec::new();
        for (i, a) in units.iter().enumerate() {
            for b in &units[i + 1..] {
                for (x, y) in [(&a.lib, &b.lib), (&b.bin, &a.bin)] {
                    if x.key != y.key {
                        continue;
                    }
                    for ((label, xb), (_, yb)) in x.outputs.iter().zip(&y.outputs) {
                        if xb != yb {
                            collisions.push((a.name, b.name, *label));
                        }
                    }
                }
            }
        }
        assert_eq!(collisions, [], "stored under one key, different outputs");
        let unit = |name: &str| units.iter().find(|u| u.name == name).unwrap();
        for u in &units {
            assert!(!u.bound, "{} bound", u.name);
        }
        let shares = |group: &[&str]| {
            for name in &group[1..] {
                let (a, b) = (unit(group[0]), unit(name));
                assert_eq!(a.key, b.key, "{} and {name} share a prekey", group[0]);
                assert_eq!(
                    a.lib.key, b.lib.key,
                    "{} and {name} share the lib",
                    group[0]
                );
                assert!(a.lib.outputs == b.lib.outputs, "{} and {name}", group[0]);
            }
        };
        shares(&["id1", "id2", "iddbl", "iddot"]);
        shares(&[
            "tic1", "tic2", "dj1", "dj2", "symreal", "symtic", "dotdot1", "dotdot2", "upenv1",
            "upenv2", "upcfg1", "upcfg2", "sp1", "sp2",
        ]);
        shares(&["cit1", "cit2", "citdbl"]);
        // A bin printing its target dir is bound to it as spelled.
        assert_ne!(unit("sp1").bin.key, unit("sp2").bin.key);
    }

    /// The source remaps [`wrapper_remaps`] gives for `rustc` as the wrapper asks it.
    fn remaps_for(rustc: &Path, parsed: &args::RustcArgs, state: &Path) -> Vec<OsString> {
        wrapper_remaps(
            rustc_info(rustc, &parsed.cwd, &[], state),
            parsed,
            &Roots::default(),
        )
    }

    /// A tool that does not exist: no rust-src remap (its `-vV` fails).
    const NO_RUSTC: &str = "/nonexistent/mmrc-test/rustc";

    /// The install name for a proc macro whose host target is Apple's (the fake rustc's cfg)
    /// comes after the user's args; the remaps before them.
    #[test]
    fn rpath_install_name_appended_after_the_user_args() {
        let d = tempfile::tempdir().unwrap();
        let rustc = fake_rustc(d.path(), &d.path().join("sysroot"));
        let t = d.path().join("t");
        let out = t.join("debug/build/pm/abc/out");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(t.join(".rustc_info.json"), "{}").unwrap();
        let argv = os(&[
            rustc.to_str().unwrap(),
            "--crate-name",
            "pm",
            "--crate-type",
            "proc-macro",
            "src/lib.rs",
            "--out-dir",
            out.to_str().unwrap(),
        ]);
        let got = with_remaps(argv.clone(), 1, d.path(), &[], &d.path().join("state")).unwrap();
        let mut want = os(&[
            rustc.to_str().unwrap(),
            &format!("--remap-path-prefix={}=/mmrc-src", d.path().display()),
            &format!("--remap-path-prefix={}=/mmrc-target", t.display()),
        ]);
        want.extend_from_slice(&argv[1..]);
        want.extend(os(&["-C", "link-arg=-Wl,-install_name,@rpath/libpm.dylib"]));
        assert_eq!(got, want);
    }

    /// A checkout `ws` with its target dir inside, and a compile of member `a` in it.
    fn member_compile(ws: &Path, tool: &str, input: &str) -> Vec<OsString> {
        let out = ws.join("target/debug/build/a/abc/out");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(ws.join("target/.rustc_info.json"), "{}").unwrap();
        os(&[
            tool,
            "--crate-name",
            "a",
            input,
            "--crate-type",
            "lib",
            "--out-dir",
            out.to_str().unwrap(),
        ])
    }

    /// An incremental compile (never cached or shared) keeps the user's checkout paths
    /// in its debuginfo, as plain cargo does: no checkout remap; the target dir's stays.
    #[test]
    fn incremental_compile_keeps_checkout_paths() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path().join("ws");
        let state = d.path().join("state");
        let plain = member_compile(&ws, NO_RUSTC, "a/src/lib.rs");
        let mut inc = plain.clone();
        inc.extend(os(&["-C", "incremental=/tmp/inc"]));
        let prefix = |argv: Vec<OsString>| {
            let n = argv.len();
            let got = with_remaps(argv, 1, &ws, &[], &state).unwrap();
            got[1..got.len() - n + 1].to_vec()
        };
        assert_eq!(prefix(plain), root_remaps(&ws));
        assert_eq!(prefix(inc), root_remaps(&ws)[1..]);
    }

    /// The wrapper's remaps of [`member_compile`]'s checkout and target dir, in order.
    fn root_remaps(ws: &Path) -> Vec<OsString> {
        os(&[
            &format!("--remap-path-prefix={}=/mmrc-src", ws.display()),
            &format!("--remap-path-prefix={}/target=/mmrc-target", ws.display()),
        ])
    }

    /// Every prefix carries `CARGO_HOME` (`$CARGO_HOME`, else `$HOME/.cargo`, both
    /// normalized) after the source remaps and before the root remaps: to itself, or to the real
    /// one from an overlay (`MMRC_CARGO_HOME_REAL`), after the real one to itself. None for a
    /// relative `CARGO_HOME` or without `HOME`.
    #[test]
    fn cargo_home_element_in_every_prefix() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path().join("ws");
        let state = d.path().join("state");
        let prefix = |vars: &[(&str, &str)]| {
            let argv = member_compile(&ws, NO_RUSTC, "a/src/lib.rs");
            let env: Vec<(String, String)> = vars
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            let got = with_remaps(argv.clone(), 1, &ws, &env, &state).unwrap();
            got[1..got.len() + 1 - argv.len()].to_vec()
        };
        let roots = root_remaps(&ws);
        let with = |from: &str, to: &str| {
            let mut v = vec![OsString::from(format!("--remap-path-prefix={from}={to}"))];
            v.extend(roots.clone());
            v
        };
        assert_eq!(prefix(&[("CARGO_HOME", "/h/ch")]), with("/h/ch", "/h/ch"));
        assert_eq!(prefix(&[("HOME", "/h")]), with("/h/.cargo", "/h/.cargo"));
        assert_eq!(
            prefix(&[("HOME", "/h"), ("CARGO_HOME", "/c//./x/")]),
            with("/c/x", "/c/x")
        );
        // From an overlay, the real one to itself first.
        let mut overlay = vec![OsString::from("--remap-path-prefix=/h/.cargo=/h/.cargo")];
        overlay.extend(with("/st/cargo-home/1-2-0", "/h/.cargo"));
        assert_eq!(
            prefix(&[
                ("CARGO_HOME", "/st/cargo-home/1-2-0"),
                ("MMRC_CARGO_HOME_REAL", "/h/.cargo")
            ]),
            overlay
        );
        assert_eq!(prefix(&[("CARGO_HOME", "rel"), ("HOME", "/h")]), roots);
        assert_eq!(prefix(&[("CARGO_HOME", "/")]), roots);
        assert_eq!(prefix(&[]), roots);
    }

    #[test]
    fn src_remap_precedes_target_remap() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path().join("ws");
        let argv = member_compile(&ws, NO_RUSTC, "a/src/lib.rs");
        let got = with_remaps(argv.clone(), 1, &ws, &[], &d.path().join("state")).unwrap();
        let mut want = vec![
            argv[0].clone(),
            format!("--remap-path-prefix={}=/mmrc-src", ws.display()).into(),
            format!("--remap-path-prefix={}/target=/mmrc-target", ws.display()).into(),
        ];
        want.extend_from_slice(&argv[1..]);
        assert_eq!(got, want);
    }

    #[test]
    fn no_src_remap_for_absolute_input() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path().join("ws");
        let input = ws.join("a/src/lib.rs");
        let argv = member_compile(&ws, NO_RUSTC, input.to_str().unwrap());
        let n = argv.len();
        let got = with_remaps(argv.clone(), 1, &ws, &[], &d.path().join("state")).unwrap();
        // The package's own dir, to itself.
        let ws_text = ws.display();
        assert_eq!(
            got[1..3],
            [
                OsString::from(format!("--remap-path-prefix={ws_text}={ws_text}")),
                OsString::from(format!("--remap-path-prefix={ws_text}/target=/mmrc-target")),
            ]
        );
        assert_eq!(&got[3..], &argv[1..]);
        // Nor when cargo says rustc runs elsewhere.
        let argv = member_compile(&ws, NO_RUSTC, "a/src/lib.rs");
        let env = [(
            "CARGO_RUSTC_CURRENT_DIR".to_string(),
            "/elsewhere".to_string(),
        )];
        let got = with_remaps(argv, 1, &ws, &env, &d.path().join("state")).unwrap();
        assert_eq!(got.len(), n + 1);
    }

    /// A fake rustc that logs each run to `<dir>/runs.txt`, answers `-vV` with host `x` and the
    /// commit hash in `<dir>/hash.txt` (`abc` to start with), `--print cfg` with macOS's, and
    /// `--print sysroot` with `sysroot` (given a `bin/rustc` and a host std dir, so it has a
    /// snapshot).
    fn fake_rustc(dir: &Path, sysroot: &Path) -> PathBuf {
        use crate::sys::fs::PermissionsExt;
        std::fs::create_dir_all(sysroot.join("bin")).unwrap();
        std::fs::write(sysroot.join("bin/rustc"), "rustc v1").unwrap();
        std::fs::create_dir_all(sysroot.join("lib/rustlib/x/lib")).unwrap();
        std::fs::write(sysroot.join("lib/rustlib/x/lib/libstd-1.rlib"), "std").unwrap();
        std::fs::write(dir.join("hash.txt"), "abc\n").unwrap();
        let p = dir.join("fakerustc");
        std::fs::write(
            &p,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\n\
                 case \"$1 $2\" in '--print cfg') printf 'target_family=\"unix\"\\ntarget_os=\"macos\"\\n'; exit;; esac\n\
                 case \"$1\" in\n\
                 -vV) read h < '{}'; r=1.0.0; [ -f '{}' ] && read r < '{}'; \
                 printf 'rustc 1.0.0\\nbinary: rustc\\ncommit-hash: %s\\nhost: x\\nrelease: %s\\n' \"$h\" \"$r\";;\n\
                 --print) echo '{}';;\n\
                 esac\n",
                dir.join("runs.txt").display(),
                dir.join("hash.txt").display(),
                dir.join("release.txt").display(),
                dir.join("release.txt").display(),
                sysroot.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn runs(dir: &Path) -> usize {
        std::fs::read_to_string(dir.join("runs.txt"))
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }

    /// A command line the parser doesn't know (a newer rustc's flag) still
    /// gets the sysroot remaps, which need only the rustc; nothing that needs the parse.
    #[test]
    fn unsupported_command_line_keeps_the_sysroot_remaps() {
        let d = tempfile::tempdir().unwrap();
        let sysroot = d.path().join("sysroot");
        std::fs::create_dir_all(sysroot.join("lib/rustlib/src/rust")).unwrap();
        let rustc = fake_rustc(d.path(), &sysroot);
        let ws = d.path().join("ws");
        let state = d.path().join("state");
        let mut argv = member_compile(&ws, rustc.to_str().unwrap(), "a/src/lib.rs");
        argv.push("--some-future-flag".into());
        assert!(matches!(
            args::parse(&argv[1..], &ws),
            args::Parsed::Unsupported(_)
        ));
        let want = format!(
            "--remap-path-prefix={}/lib/rustlib/src/rust=/rustc/abc",
            sysroot.display()
        );
        let got = with_remaps(argv.clone(), 1, &ws, &[], &state).unwrap();
        assert_eq!(got[1], OsString::from(&want));
        assert_eq!(&got[2..], &argv[1..], "nothing else added");
        // A `--sysroot` argument names the sysroot, as for a parsed command line.
        let other = d.path().join("other");
        std::fs::create_dir_all(other.join("lib/rustlib/src/rust")).unwrap();
        argv.push(OsString::from(format!("--sysroot={}", other.display())));
        let got = with_remaps(argv.clone(), 1, &ws, &[], &state).unwrap();
        let want = format!(
            "--remap-path-prefix={}/lib/rustlib/src/rust=/rustc/abc",
            other.display()
        );
        assert_eq!(got[1], OsString::from(&want));
    }

    /// A rustc is told about a `fifo:` jobserver only if its release reads one (its bundled
    /// jobserver crate, 0.1.26, shipped in 1.69): an older one would drop cargo's jobserver
    /// for its own. Unknown (no `rustc -vV`): not told.
    #[test]
    fn fifo_jobserver_only_for_releases_that_read_it() {
        for (release, ok) in [
            ("1.69.0", true),
            ("1.70.0-nightly", true),
            ("1.100.1", true),
            ("2.0.0", true),
            ("1.69.0-beta.3", false),
            ("1.69.0-nightly", false),
            ("1.68.2", false),
            ("1.0.0", false),
            ("junk", false),
        ] {
            assert_eq!(reads_fifo_jobserver(release), ok, "{release}");
        }
        let d = tempfile::tempdir().unwrap();
        let rustc = fake_rustc(d.path(), &d.path().join("sysroot"));
        let ws = d.path().join("ws");
        let argv = member_compile(&ws, rustc.to_str().unwrap(), "a/src/lib.rs");
        let fifo = |state: &str| {
            let r = with_remaps_info(argv.clone(), 1, &ws, &[], &d.path().join(state));
            r.unwrap().fifo_jobserver
        };
        assert!(!fifo("s1"), "release 1.0.0");
        std::fs::write(d.path().join("release.txt"), "1.75.0\n").unwrap();
        assert!(fifo("s2"));
        assert!(fifo("s2"), "from the memo");
        let none = member_compile(&ws, NO_RUSTC, "a/src/lib.rs");
        let r = with_remaps_info(none, 1, &ws, &[], &d.path().join("s3")).unwrap();
        assert!(!r.fifo_jobserver, "no rustc -vV");
        // A rustdoc, by the rustc beside it.
        let beside = |state: &str| {
            let rustdoc = rustc.with_file_name(crate::sys::fs::exe_name("rustdoc"));
            rustdoc_reads_fifo(&rustdoc, &ws, &[], &d.path().join(state))
        };
        assert!(!beside("s4"), "no rustc there");
        crate::sys::fs::symlink(&rustc, rustc.with_file_name("rustc")).unwrap();
        assert!(beside("s5"));
        std::fs::write(d.path().join("release.txt"), "1.68.2\n").unwrap();
        assert!(!beside("s6"));
        let alone = d.path().join("elsewhere/rustdoc");
        assert!(!rustdoc_reads_fifo(&alone, &ws, &[], &d.path().join("s5")));
    }

    #[test]
    fn rust_src_remap_prepended_when_dir_exists() {
        let d = tempfile::tempdir().unwrap();
        let sysroot = d.path().join("sysroot");
        std::fs::create_dir_all(sysroot.join("lib/rustlib/src/rust")).unwrap();
        let rustc = fake_rustc(d.path(), &sysroot);
        let ws = d.path().join("ws");
        let state = d.path().join("state");
        let argv = member_compile(&ws, rustc.to_str().unwrap(), "a/src/lib.rs");
        let want = format!(
            "--remap-path-prefix={}/lib/rustlib/src/rust=/rustc/abc",
            sysroot.display()
        );
        let got = with_remaps(argv.clone(), 1, &ws, &[], &state).unwrap();
        assert_eq!(got[1], OsString::from(&want));
        assert_eq!(&got[2..4], &root_remaps(&ws)[..]);
        assert_eq!(&got[4..], &argv[1..]);
        let cold = runs(d.path());
        assert!(cold >= 1, "the fake rustc never ran");
        // Warm: memoized under the state dir, no rustc runs at all.
        let again = with_remaps(argv, 1, &ws, &[], &state).unwrap();
        assert_eq!(again, got);
        assert_eq!(runs(d.path()), cold, "a warm call ran rustc");
        // The clippy form: the rustc is the second tool.
        let mut clippy = os(&["/x/clippy-driver"]);
        clippy.extend(member_compile(&ws, rustc.to_str().unwrap(), "a/src/lib.rs"));
        let got = with_remaps(clippy, 2, &ws, &[], &state).unwrap();
        assert_eq!(got[2], OsString::from(&want));
    }

    /// Rustc-dev's `lib/rustlib/rustc-src/rust` gets `=/rustc-dev/<hash>` at the
    /// fixed position right after the rust-src remap (first without rust-src), on every path.
    #[test]
    fn rustc_src_remap_follows_rust_src_remap() {
        let d = tempfile::tempdir().unwrap();
        let sysroot = d.path().join("sysroot");
        std::fs::create_dir_all(sysroot.join("lib/rustlib/src/rust")).unwrap();
        std::fs::create_dir_all(sysroot.join("lib/rustlib/rustc-src/rust")).unwrap();
        let rustc = fake_rustc(d.path(), &sysroot);
        let ws = d.path().join("ws");
        let state = d.path().join("state");
        let argv = member_compile(&ws, rustc.to_str().unwrap(), "a/src/lib.rs");
        let rs = OsString::from(format!(
            "--remap-path-prefix={}/lib/rustlib/src/rust=/rustc/abc",
            sysroot.display()
        ));
        let rc = OsString::from(format!(
            "--remap-path-prefix={}/lib/rustlib/rustc-src/rust=/rustc-dev/abc",
            sysroot.display()
        ));
        let got = with_remaps(argv.clone(), 1, &ws, &[], &state).unwrap();
        assert_eq!(&got[1..3], &[rs.clone(), rc.clone()]);
        assert_eq!(&got[3..5], &root_remaps(&ws)[..]);
        assert_eq!(&got[5..], &argv[1..]);
        // The clippy form.
        let mut clippy = os(&["/x/clippy-driver"]);
        clippy.extend(argv.iter().cloned());
        let got = with_remaps(clippy, 2, &ws, &[], &state).unwrap();
        assert_eq!(&got[2..4], &[rs, rc.clone()]);
        // Without rust-src, the rustc-src remap is first (a fresh state dir: no memo).
        std::fs::remove_dir_all(sysroot.join("lib/rustlib/src")).unwrap();
        let got = with_remaps(argv.clone(), 1, &ws, &[], &d.path().join("state2")).unwrap();
        assert_eq!(got[1], rc);
        assert_eq!(&got[2..4], &root_remaps(&ws)[..]);
        assert_eq!(&got[4..], &argv[1..]);
    }

    /// A rustc whose `--print sysroot` fails still names its commit hash,
    /// so a `--sysroot` argument still gets the remap. Nothing is memoized without a sysroot.
    #[test]
    fn rust_src_remap_from_sysroot_flag_when_print_sysroot_fails() {
        use crate::sys::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let rustc = fake_rustc(d.path(), &d.path().join("sysroot"));
        let script = std::fs::read_to_string(&rustc).unwrap();
        let broken = script.replace("--print) echo", "--print) exit 1; echo");
        assert_ne!(broken, script);
        std::fs::write(&rustc, broken).unwrap();
        std::fs::set_permissions(&rustc, std::fs::Permissions::from_mode(0o755)).unwrap();
        let ws = d.path().join("ws");
        let state = d.path().join("state");
        let other = d.path().join("other");
        std::fs::create_dir_all(other.join("lib/rustlib/src/rust")).unwrap();
        let mut argv = member_compile(&ws, rustc.to_str().unwrap(), "a/src/lib.rs");
        argv.push(OsString::from(format!("--sysroot={}", other.display())));
        let parsed = args::parse(&argv[1..], &ws).unwrap();
        assert_eq!(
            remaps_for(&rustc, &parsed, &state),
            vec![OsString::from(format!(
                "--remap-path-prefix={}/lib/rustlib/src/rust=/rustc/abc",
                other.display()
            ))]
        );
        assert!(
            !state.join("rustc-info").exists(),
            "memoized without a sysroot"
        );
    }

    #[test]
    fn no_rust_src_remap_without_dir() {
        let d = tempfile::tempdir().unwrap();
        let sysroot = d.path().join("sysroot");
        std::fs::create_dir_all(sysroot.join("lib/rustlib")).unwrap();
        let rustc = fake_rustc(d.path(), &sysroot);
        let ws = d.path().join("ws");
        let state = d.path().join("state");
        let argv = member_compile(&ws, rustc.to_str().unwrap(), "a/src/lib.rs");
        let parsed = args::parse(&argv[1..], &ws).unwrap();
        assert_eq!(remaps_for(&rustc, &parsed, &state), Vec::<OsString>::new());
        // A `--sysroot` argument that has the dir is used instead of rustc's own sysroot.
        let other = d.path().join("other");
        std::fs::create_dir_all(other.join("lib/rustlib/src/rust")).unwrap();
        let mut with_flag = argv.clone();
        with_flag.push(OsString::from(format!("--sysroot={}", other.display())));
        let parsed = args::parse(&with_flag[1..], &ws).unwrap();
        assert_eq!(
            remaps_for(&rustc, &parsed, &state),
            vec![OsString::from(format!(
                "--remap-path-prefix={}/lib/rustlib/src/rust=/rustc/abc",
                other.display()
            ))]
        );
        // No commit hash, or a rustc that fails: none.
        let bad = d.path().join("bad");
        std::fs::write(&bad, "#!/bin/sh\nexit 1\n").unwrap();
        {
            use crate::sys::fs::PermissionsExt;
            std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(remaps_for(&bad, &parsed, &state), Vec::<OsString>::new());
    }

    /// The memo is checked against the sysroot snapshot, like the daemon's toolchain memo:
    /// an in-place update (same rustc path, new build) is probed again.
    #[test]
    fn rustc_info_memo_invalidated_by_snapshot_change() {
        let d = tempfile::tempdir().unwrap();
        let sysroot = d.path().join("sysroot");
        let rustc = fake_rustc(d.path(), &sysroot);
        let state = d.path().join("state");
        let hash = || rustc_info(&rustc, d.path(), &[], &state).and_then(|i| i.commit_hash);
        assert_eq!(hash().as_deref(), Some("abc"));
        let cold = runs(d.path());
        // Same toolchain: memoized, even though the fake would now answer differently.
        std::fs::write(d.path().join("hash.txt"), "def\n").unwrap();
        assert_eq!(hash().as_deref(), Some("abc"));
        assert_eq!(runs(d.path()), cold, "a warm call ran rustc");
        // The toolchain was updated in place: probed again.
        std::fs::write(sysroot.join("bin/rustc"), "rustc v2, rebuilt").unwrap();
        assert_eq!(hash().as_deref(), Some("def"));
        assert!(runs(d.path()) > cold);
        // So is a changed std dir.
        std::fs::write(d.path().join("hash.txt"), "0f0\n").unwrap();
        std::fs::write(sysroot.join("lib/rustlib/x/lib/libstd-2.rlib"), "std 2").unwrap();
        assert_eq!(hash().as_deref(), Some("0f0"));
    }

    /// A `--print cfg` that failed once is asked again at the next call, not remembered as an
    /// unknown host cfg.
    #[test]
    fn rustc_info_without_the_host_cfg_is_not_memoized() {
        let d = tempfile::tempdir().unwrap();
        let rustc = fake_rustc(d.path(), &d.path().join("sysroot"));
        let fail = d.path().join("fail");
        let script = std::fs::read_to_string(&rustc).unwrap().replace(
            "'--print cfg')",
            &format!("'--print cfg') [ -f '{}' ] && exit 1;", fail.display()),
        );
        std::fs::write(&rustc, script).unwrap();
        std::fs::write(&fail, "").unwrap();
        let state = d.path().join("state");
        let cfg = || rustc_info(&rustc, d.path(), &[], &state).unwrap().host_cfg;
        assert!(cfg().is_none());
        std::fs::remove_file(&fail).unwrap();
        assert!(cfg().is_some());
        let warm = runs(d.path());
        assert!(cfg().is_some());
        assert_eq!(runs(d.path()), warm, "a warm call ran rustc");
    }

    /// A warm memo is trusted on three `stat`s, without walking the sysroot; a
    /// touched `bin/rustc` costs one walk (and, the snapshot having changed, a probe).
    #[test]
    fn sysroot_memo_trusted_on_three_stats() {
        let d = tempfile::tempdir().unwrap();
        let sysroot = d.path().join("sysroot");
        let rustc = fake_rustc(d.path(), &sysroot);
        std::fs::create_dir_all(sysroot.join("lib")).unwrap();
        std::fs::write(sysroot.join("lib/librustc_driver-abc.dylib"), "driver").unwrap();
        let state = d.path().join("state");
        let walks = || WALKS.with(|w| w.get());
        let hash = || rustc_info(&rustc, d.path(), &[], &state).and_then(|i| i.commit_hash);
        assert_eq!(hash().as_deref(), Some("abc"));
        let cold = runs(d.path());
        let before = walks();
        for _ in 0..3 {
            assert_eq!(hash().as_deref(), Some("abc"));
        }
        assert_eq!(walks(), before, "a warm memo walked the sysroot");
        assert_eq!(runs(d.path()), cold, "a warm call ran rustc");
        // A new mtime on bin/rustc: one walk, which sees the change.
        let f = std::fs::File::options()
            .write(true)
            .open(sysroot.join("bin/rustc"))
            .unwrap();
        f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5))
            .unwrap();
        drop(f);
        let before = walks();
        assert_eq!(hash().as_deref(), Some("abc"));
        assert_eq!(walks() - before, 1, "one walk for a touched rustc");
        // And warm again.
        let before = walks();
        assert_eq!(hash().as_deref(), Some("abc"));
        assert_eq!(walks(), before);
        // A touched driver is seen too.
        let f = std::fs::File::options()
            .write(true)
            .open(sysroot.join("lib/librustc_driver-abc.dylib"))
            .unwrap();
        f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(9))
            .unwrap();
        drop(f);
        let before = walks();
        hash();
        assert_eq!(walks() - before, 1, "one walk for a touched driver");
    }

    /// A rustup-style proxy (a symlink named `rustc` to a multiplexer that dispatches on its
    /// name) is run as given, not as the binary it links to.
    #[test]
    fn rustc_info_runs_a_symlinked_proxy_as_given() {
        use crate::sys::fs::PermissionsExt;
        let env: Vec<(String, String)> = std::env::vars().collect();
        let real = crate::toolchain::resolve(Path::new("rustc"), &env, Path::new("."));
        let vv = Command::new(&real).arg("-vV").output().unwrap();
        let want = crate::toolchain::field(&String::from_utf8_lossy(&vv.stdout), "commit-hash:")
            .expect("the test rustc names a commit hash");
        let d = tempfile::tempdir().unwrap();
        let rustup = d.path().join("rustup");
        std::fs::write(
            &rustup,
            format!(
                "#!/bin/sh\ncase \"${{0##*/}}\" in rustc) exec '{}' \"$@\";; esac\necho 'rustup 1.29.3 (fake)'\n",
                real.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&rustup, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::create_dir(d.path().join("bin")).unwrap();
        let proxy = d.path().join("bin/rustc");
        crate::sys::fs::symlink("../rustup", &proxy).unwrap();
        let info = rustc_info(&proxy, d.path(), &env, &d.path().join("state")).unwrap();
        assert_eq!(info.commit_hash.as_deref(), Some(want.as_str()));
    }
}
