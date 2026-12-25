//! What differs between the platforms mmrc compiles on: how this machine links,
//! and how a peer's scratch dir is kept out of the debug info it writes.

use crate::key::HostLinkInfo;
use crate::remote::linkid::{LinkIdentity, Stamp, stands, which};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

/// The platform-specific facts.
pub trait Platform: Sync {
    /// This machine's link identity as a client, with `env` added to the host tools'
    /// environment. `None` when `env` chooses tools or link arguments of this machine's own,
    /// which a peer never gets ([`driver_env`]).
    fn link_identity(&self, env: &[(String, String)]) -> Option<LinkIdentity>;
    /// This machine's developer dir and link identity as a peer (`developer_dir` is the
    /// config's). The dir is empty where there are none (Linux).
    fn peer_link_identity(&self, developer_dir: Option<&Path>) -> Option<(PathBuf, LinkIdentity)>;
    /// What the link identity for `env` (and developer dir `developer_dir`) is read from, as
    /// it is on disk now: when it changes, the identity is computed again. Only
    /// stats, no process: it is asked per job.
    fn link_stamp(&self, env: &[(String, String)], developer_dir: Option<&Path>) -> Stamp;
    /// The rustc arguments that strip a peer's `scratch` dir from the debug map.
    fn debug_map_args(&self, scratch: &Path) -> Vec<String>;
}

/// This machine's developer dir and link identity as a peer
/// ([`Platform::peer_link_identity`]), memoized by the configured developer dir and
/// [`Platform::link_stamp`]: a config reload that changes `developer_dir`, or an Xcode, Command
/// Line Tools, compiler, linker or libc update while the daemon runs, is seen by the next
/// `Welcome` or job; so is, some time later, a tool that could not run ([`stands`]).
#[derive(Debug, Default)]
pub struct PeerLink(Mutex<Option<PeerLinkMemo>>);

#[derive(Debug)]
struct PeerLinkMemo {
    configured: Option<PathBuf>,
    stamp: Stamp,
    at: Instant,
    value: Option<(PathBuf, LinkIdentity)>,
}

impl PeerLink {
    /// The identity for the config's `developer_dir` (`configured`), computed again if either
    /// it or the stamp changed since.
    pub fn get(&self, configured: Option<&Path>) -> Option<(PathBuf, LinkIdentity)> {
        self.get_on(current(), configured)
    }

    /// [`PeerLink::get`] on platform `p`.
    pub(crate) fn get_on(
        &self,
        p: &dyn Platform,
        configured: Option<&Path>,
    ) -> Option<(PathBuf, LinkIdentity)> {
        let lock = || self.0.lock().unwrap_or_else(|e| e.into_inner());
        let stamp = p.link_stamp(&[], configured);
        if let Some(m) = lock().as_ref()
            && m.configured.as_deref() == configured
            && m.stamp == stamp
            && stands(m.value.as_ref().map(|(_, id)| id), m.at)
        {
            return m.value.clone();
        }
        let value = p.peer_link_identity(configured);
        *lock() = Some(PeerLinkMemo {
            configured: configured.map(Path::to_path_buf),
            stamp,
            at: Instant::now(),
            value: value.clone(),
        });
        value
    }

    /// What was computed last, if anything was (`Some(None)`: no identity).
    pub fn last(&self) -> Option<Option<(PathBuf, LinkIdentity)>> {
        let g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        g.as_ref().map(|m| m.value.clone())
    }
}

/// Whether `env` sets one of [`crate::key::LINKER_ENV`] that a peer doesn't get: the dirs the
/// compiler driver takes its `ld` from ([`crate::key::DRIVER_TOOL_ENV`]), or what Nix's `cc` adds
/// to a link.
fn driver_env(env: &[(String, String)]) -> bool {
    (crate::key::LINKER_ENV.iter())
        .any(|v| *v != "LD_RUN_PATH" && crate::envutil::lookup(env, v).is_some())
}

/// The link identity a linking unit of `args` (environment `env`) needs on a peer, on
/// platform `p`: `None` when its link args choose the linker
/// ([`crate::key::linker_choice_args`]: a `-B` dir, `-fuse-ld=`, `--ld-path=`), a file of this
/// machine's that the key holds by content and a peer never gets, as for
/// [`crate::key::DRIVER_TOOL_ENV`].
pub fn unit_link_identity(
    p: &dyn Platform,
    args: &crate::args::RustcArgs,
    env: &[(String, String)],
) -> Option<LinkIdentity> {
    if !crate::key::linker_choice_args(&args.argv).is_empty() {
        return None;
    }
    p.link_identity(env)
}

/// macOS: delegates to [`crate::remote::linkid`].
#[derive(Debug)]
pub struct MacOs;

impl Platform for MacOs {
    fn link_identity(&self, env: &[(String, String)]) -> Option<LinkIdentity> {
        if driver_env(env) {
            return None;
        }
        Some(crate::remote::linkid::identity(env))
    }

    fn peer_link_identity(&self, developer_dir: Option<&Path>) -> Option<(PathBuf, LinkIdentity)> {
        crate::remote::linkid::peer_identity(developer_dir)
    }

    fn link_stamp(&self, env: &[(String, String)], developer_dir: Option<&Path>) -> Stamp {
        crate::remote::linkid::mac_stamp(env, developer_dir)
    }

    fn debug_map_args(&self, scratch: &Path) -> Vec<String> {
        vec![
            "-C".to_string(),
            format!("link-arg=-Wl,-oso_prefix,{}", scratch.display()),
        ]
    }
}

/// Linux: the link identity is line 1 of `cc --version` (with the target `cc -dumpmachine`
/// names) and of `ld --version`, the libc's
/// version as the SDK (`cc` links against this machine's libc and crt files, so a glibc 2.41
/// peer's binary may not run on a glibc 2.39 client) and the kernel release as the OS build.
/// ELF has no debug map: no arguments.
#[derive(Debug)]
pub struct Linux;

impl Platform for Linux {
    fn link_identity(&self, env: &[(String, String)]) -> Option<LinkIdentity> {
        if driver_env(env) {
            return None;
        }
        static MEMO: LinuxMemo = LinuxMemo(Mutex::new(None));
        MEMO.get(
            env,
            self.link_stamp(env, None),
            &|prog, args| first_line(prog, args, env),
            &|| crate::key::host_link_info(env),
        )
    }

    /// No developer dir on Linux: the path is empty, and the tools run with the daemon's own
    /// environment (its `PATH`).
    fn peer_link_identity(&self, developer_dir: Option<&Path>) -> Option<(PathBuf, LinkIdentity)> {
        let _ = developer_dir;
        Some((PathBuf::new(), self.link_identity(&[])?))
    }

    /// The `cc`, `ld` and `ldd` on `PATH` (`env`'s, else the daemon's), symlinks followed:
    /// a gcc, binutils or libc package upgrade replaces them.
    fn link_stamp(&self, env: &[(String, String)], developer_dir: Option<&Path>) -> Stamp {
        let _ = developer_dir;
        Stamp::of(
            ["cc", "ld", "ldd"]
                .into_iter()
                .filter_map(|t| which(t, env)),
        )
    }

    fn debug_map_args(&self, scratch: &Path) -> Vec<String> {
        let _ = scratch;
        Vec::new()
    }
}

/// Line 1 of a host tool's stdout, run with `env` added; `None` if it can't run, fails or
/// prints nothing.
fn first_line(prog: &str, args: &[&str], env: &[(String, String)]) -> Option<String> {
    let out = std::process::Command::new(prog)
        .args(args)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().next().unwrap_or_default().trim();
    (out.status.success() && !line.is_empty()).then(|| line.to_string())
}

/// The Linux link identity from `run(prog, args)` (line 1 of the tool's stdout) and `host`
/// (the key's host link facts: the libc as `ldd --version` names it, glibc on stdout and musl
/// on stderr, and `uname -r`): `None` without a working `cc`, which means no linking unit goes
/// remote. The cc line ends with the target the cc links for, in parentheses, when it names
/// one. The libc text is put on one line.
fn linux_identity(
    run: &dyn Fn(&str, &[&str]) -> Option<String>,
    host: &dyn Fn() -> HostLinkInfo,
) -> Option<LinkIdentity> {
    let mut cc = run("cc", &["--version"])?;
    if let Some(machine) = run("cc", &["-dumpmachine"]) {
        cc = format!("{cc} ({machine})");
    }
    let host = host();
    Some(LinkIdentity {
        cc,
        ld: run("ld", &["--version"]).unwrap_or_else(|| "unavailable".to_string()),
        sdk_version: host
            .sdk_version
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
        os_build: host.os_build,
    })
}

/// The variables of a compile's environment that decide which `cc` and `ld` run and what
/// they say (the rest, such as `CARGO_PKG_NAME`, differ per unit and change nothing).
const LINUX_TOOL_ENV: [&str; 4] = [
    "PATH",
    "LD_LIBRARY_PATH",
    "COMPILER_PATH",
    "GCC_EXEC_PREFIX",
];

/// Linux link identities memoized by [`LINUX_TOOL_ENV`] (each identity costs five
/// processes, and a queued leader may ask for one at every peer `Load`), at most
/// [`LINUX_MEMO_CAP`] environments (beyond, it starts over); one is computed again once its
/// tools' [`Stamp`] changes.
struct LinuxMemo(Mutex<Option<HashMap<ToolEnv, Stamped>>>);

/// The values of [`LINUX_TOOL_ENV`], in order.
type ToolEnv = Vec<Option<String>>;

/// An identity (`None`: no working linker) with the stamp of the tools it came from, and when.
type Stamped<T = LinkIdentity> = (Stamp, Instant, Option<T>);

const LINUX_MEMO_CAP: usize = 64;

impl LinuxMemo {
    /// The identity for `env` whose tools stamp `stamp`, from `run` and `host` (as
    /// [`linux_identity`]) the first time, and again once the stamp differs or the identity no
    /// longer [`stands`].
    fn get(
        &self,
        env: &[(String, String)],
        stamp: Stamp,
        run: &dyn Fn(&str, &[&str]) -> Option<String>,
        host: &dyn Fn() -> HostLinkInfo,
    ) -> Option<LinkIdentity> {
        let key: ToolEnv = LINUX_TOOL_ENV
            .iter()
            .map(|k| crate::envutil::lookup(env, k).map(str::to_string))
            .collect();
        let lock = || self.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((s, at, id)) = lock().as_ref().and_then(|m| m.get(&key))
            && *s == stamp
            && stands(id.as_ref(), *at)
        {
            return id.clone();
        }
        let id = linux_identity(run, host);
        let mut g = lock();
        let m = g.get_or_insert_with(HashMap::new);
        if m.len() >= LINUX_MEMO_CAP && !m.contains_key(&key) {
            m.clear();
        }
        m.insert(key, (stamp, Instant::now(), id.clone()));
        id
    }
}

/// Windows with the MSVC tools: the link identity is the MSVC tools' version and build (the
/// host and target dirs of their `link.exe`), line 1 of `link.exe`'s banner and the Windows
/// SDK's version (the import libraries it links against), as rustc finds them for this
/// machine's host ([`crate::sys::msvc_link`]); the developer dir is the MSVC tools' dir. A PE
/// names its PDB by file name only: no arguments.
#[derive(Debug)]
pub struct Windows;

/// The MSVC link identity from `banner` (line 1 of `link.exe`'s banner), `tools_version`,
/// `tools_arch` (the host and target dirs of `link.exe`) and `sdk_version`: `None` without a
/// banner (no working `link.exe`), which means no linking unit goes remote.
pub fn msvc_identity(
    banner: Option<String>,
    tools_version: &str,
    tools_arch: &str,
    sdk_version: &str,
) -> Option<LinkIdentity> {
    let banner = banner?;
    let named = |what: &str, v: &str| {
        if v.is_empty() {
            format!("unavailable: no {what} version")
        } else {
            format!("{what} {v}")
        }
    };
    let cc = match named("MSVC", tools_version) {
        v if tools_version.is_empty() || tools_arch.is_empty() => v,
        v => format!("{v} ({tools_arch})"),
    };
    Some(LinkIdentity {
        cc,
        ld: banner,
        sdk_version: named("Windows SDK", sdk_version),
        os_build: String::new(),
    })
}

#[cfg(windows)]
impl Windows {
    /// The identity (with the MSVC tools' dir), memoized while `link.exe` stamps the same.
    fn identity(&self) -> Option<(PathBuf, LinkIdentity)> {
        static MEMO: Mutex<Option<Stamped<(PathBuf, LinkIdentity)>>> = Mutex::new(None);
        let found = crate::sys::msvc_link(&crate::remote::server::host_triple())?;
        let stamp = Stamp::of([found.link.clone()]);
        let lock = || MEMO.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((s, at, id)) = lock().as_ref()
            && *s == stamp
            && stands(id.as_ref().map(|(_, i)| i), *at)
        {
            return id.clone();
        }
        let banner = std::process::Command::new(&found.link)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .and_then(|o| {
                let text = String::from_utf8_lossy(&o.stdout).into_owned();
                (text.lines().map(str::trim))
                    .find(|l| !l.is_empty())
                    .map(str::to_string)
            });
        let dir = (found.link.ancestors())
            .find(|d| d.file_name().is_some_and(|n| n == "bin"))
            .and_then(Path::parent)
            .map_or_else(PathBuf::new, Path::to_path_buf);
        let id = msvc_identity(
            banner,
            &found.tools_version,
            &found.tools_arch,
            &found.sdk_version,
        )
        .map(|i| (dir, i));
        *lock() = Some((stamp, Instant::now(), id.clone()));
        id
    }
}

#[cfg(windows)]
impl Platform for Windows {
    /// `None` in a developer prompt: its `LIB` and the like say where `link.exe` looks for
    /// libraries, and a peer has other dirs.
    fn link_identity(&self, env: &[(String, String)]) -> Option<LinkIdentity> {
        let set = |v: &&str| crate::envutil::lookup(env, v).is_some_and(|x| !x.is_empty());
        if crate::key::MSVC_ENV.iter().any(set) {
            return None;
        }
        self.identity().map(|(_, id)| id)
    }

    fn peer_link_identity(&self, developer_dir: Option<&Path>) -> Option<(PathBuf, LinkIdentity)> {
        let _ = developer_dir;
        self.identity()
    }

    /// The `link.exe` found: an MSVC tools update installs another.
    fn link_stamp(&self, env: &[(String, String)], developer_dir: Option<&Path>) -> Stamp {
        let _ = (env, developer_dir);
        Stamp::of(crate::sys::msvc_link(&crate::remote::server::host_triple()).map(|m| m.link))
    }

    fn debug_map_args(&self, scratch: &Path) -> Vec<String> {
        let _ = scratch;
        Vec::new()
    }
}

/// This machine's platform.
pub fn current() -> &'static dyn Platform {
    #[cfg(windows)]
    return &Windows;
    #[cfg(not(windows))]
    if cfg!(target_os = "macos") {
        &MacOs
    } else {
        &Linux
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MSVC link identities differ by the tools (their version and build), the linker and the
    /// SDK; without a linker banner there is none.
    #[test]
    fn msvc_identity_from_tools() {
        let banner = || Some("Microsoft (R) Incremental Linker Version 14.44.35207.1".to_string());
        let arm = "Hostarm64/arm64";
        let a = msvc_identity(banner(), "14.44.35207", arm, "10.0.26100.0").unwrap();
        assert_eq!(a.cc, "MSVC 14.44.35207 (Hostarm64/arm64)");
        assert_eq!(a.sdk_version, "Windows SDK 10.0.26100.0");
        assert_eq!(a.compatible(&a), Ok(()));
        let b = msvc_identity(banner(), "14.44.35207", arm, "10.0.22621.0").unwrap();
        assert!(a.compatible(&b).unwrap_err().starts_with("sdk_version"));
        let c = msvc_identity(banner(), "14.43.34808", arm, "10.0.26100.0").unwrap();
        assert!(a.compatible(&c).unwrap_err().starts_with("cc"));
        let x64 = msvc_identity(banner(), "14.44.35207", "Hostx64/x64", "10.0.26100.0").unwrap();
        assert!(
            a.compatible(&x64).unwrap_err().starts_with("cc"),
            "another build"
        );
        let none = msvc_identity(banner(), "14.44.35207", arm, "").unwrap();
        assert!(none.compatible(&none).is_err(), "no SDK matches nothing");
        assert_eq!(
            msvc_identity(None, "14.44.35207", arm, "10.0.26100.0"),
            None
        );
    }

    #[test]
    fn current_platform_debug_map_args() {
        let args = current().debug_map_args(Path::new("/s"));
        if cfg!(target_os = "macos") {
            assert_eq!(args, ["-C", "link-arg=-Wl,-oso_prefix,/s"]);
        } else {
            assert!(args.is_empty());
        }
    }

    fn tools(prog: &str, args: &[&str]) -> Option<String> {
        Some(match (prog, args) {
            ("cc", ["--version"]) => "cc (GCC) 14.2.1".to_string(),
            ("ld", ["--version"]) => "GNU ld (GNU Binutils) 2.43".to_string(),
            _ => return None,
        })
    }

    fn glibc(v: &str) -> HostLinkInfo {
        HostLinkInfo {
            sdk_version: format!("ldd (GNU libc) {v}"),
            os_build: "6.12.1-arch1".into(),
        }
    }

    #[test]
    fn linux_identity_from_tool_lines() {
        assert_eq!(
            linux_identity(&tools, &|| glibc("2.41")),
            Some(LinkIdentity {
                cc: "cc (GCC) 14.2.1".into(),
                ld: "GNU ld (GNU Binutils) 2.43".into(),
                sdk_version: "ldd (GNU libc) 2.41".into(),
                os_build: "6.12.1-arch1".into(),
            })
        );
        assert_eq!(
            linux_identity(&|_, _| None, &|| glibc("2.41")),
            None,
            "no cc: no linking"
        );
        assert!(Linux.debug_map_args(Path::new("/s")).is_empty());
    }

    /// The same gcc on two architectures links for two targets: the identities differ.
    #[test]
    fn linux_identity_names_the_cc_target() {
        let on = |machine: &'static str| {
            move |prog: &str, args: &[&str]| match (prog, args) {
                ("cc", ["-dumpmachine"]) => Some(machine.to_string()),
                _ => tools(prog, args),
            }
        };
        let x86 = linux_identity(&on("x86_64-linux-gnu"), &|| glibc("2.41")).unwrap();
        let arm = linux_identity(&on("aarch64-linux-gnu"), &|| glibc("2.41")).unwrap();
        assert_eq!(x86.cc, "cc (GCC) 14.2.1 (x86_64-linux-gnu)");
        assert_ne!(x86, arm);
    }

    /// Two Linux machines with the same gcc and binutils but another glibc (a
    /// rolling distro, say) don't link alike: a binary linked against the newer one may need
    /// symbol versions the older lacks. musl names its version on stderr, over lines.
    #[test]
    fn linux_identity_compares_the_libc() {
        let a = linux_identity(&tools, &|| glibc("2.41")).unwrap();
        let b = linux_identity(&tools, &|| glibc("2.39")).unwrap();
        assert_eq!(
            a.compatible(&b),
            Err("sdk_version: ldd (GNU libc) 2.41 vs ldd (GNU libc) 2.39".into())
        );
        assert_eq!(a.compatible(&a), Ok(()));
        let musl = |v: &str| HostLinkInfo {
            sdk_version: format!("musl libc (x86_64)\nVersion {v}\nDynamic Program Loader"),
            os_build: "6.6".into(),
        };
        let m = linux_identity(&tools, &|| musl("1.2.5")).unwrap();
        assert_eq!(
            m.sdk_version,
            "musl libc (x86_64) Version 1.2.5 Dynamic Program Loader"
        );
        let older = linux_identity(&tools, &|| musl("1.2.4")).unwrap();
        assert!(m.compatible(&older).is_err());
        assert!(m.compatible(&a).is_err(), "musl is not glibc");
        // No libc version known: nothing to compare, so no linking unit matches.
        let none = || HostLinkInfo {
            sdk_version: "unavailable (NotFound)".into(),
            os_build: "6.6".into(),
        };
        let u = linux_identity(&tools, &none).unwrap();
        assert!(u.compatible(&u).is_err());
    }

    /// A memoized identity is computed again once its tools' stamp changes (a
    /// gcc, binutils or libc upgrade while the daemon runs).
    #[test]
    fn linux_identity_recomputed_when_tools_change() {
        let memo = LinuxMemo(Mutex::new(None));
        let libc = std::sync::Mutex::new("2.39");
        let host = || glibc(*libc.lock().unwrap());
        let td = tempfile::tempdir().unwrap();
        let ldd = td.path().join("ldd");
        std::fs::write(&ldd, "2.39").unwrap();
        let stamp = || Stamp::of([ldd.clone()]);
        let a = memo.get(&[], stamp(), &tools, &host).unwrap();
        assert_eq!(a.sdk_version, "ldd (GNU libc) 2.39");
        // Upgraded in place: the memo is stale only until the stamp says so.
        *libc.lock().unwrap() = "2.41";
        assert_eq!(memo.get(&[], stamp(), &tools, &host), Some(a.clone()));
        let new = td.path().join("ldd.new");
        std::fs::write(&new, "2.41").unwrap();
        std::fs::rename(&new, &ldd).unwrap();
        let b = memo.get(&[], stamp(), &tools, &host).unwrap();
        assert_eq!(b.sdk_version, "ldd (GNU libc) 2.41");
    }

    /// A tool that could not run is asked again some time later, though no file changed; not at
    /// once, and what could be read is not read again.
    #[test]
    fn a_tool_that_could_not_run_is_asked_again() {
        let Some(old) = Instant::now().checked_sub(std::time::Duration::from_secs(3600)) else {
            return;
        };
        let memo = LinuxMemo(Mutex::new(None));
        let get = |run: &dyn Fn(&str, &[&str]) -> Option<String>| {
            memo.get(&[], Stamp::default(), run, &|| glibc("2.41"))
        };
        let age = || {
            for (_, at, _) in memo.0.lock().unwrap().as_mut().unwrap().values_mut() {
                *at = old;
            }
        };
        assert_eq!(get(&|_, _| None), None);
        assert_eq!(get(&tools), None, "not at once");
        age();
        let read = get(&tools);
        assert!(read.is_some());
        age();
        assert_eq!(get(&|_, _| None), read, "what was read stands");

        struct Later(std::sync::atomic::AtomicBool);
        impl Platform for Later {
            fn link_identity(&self, _: &[(String, String)]) -> Option<LinkIdentity> {
                None
            }
            fn peer_link_identity(&self, _: Option<&Path>) -> Option<(PathBuf, LinkIdentity)> {
                let ld = match self.0.load(std::sync::atomic::Ordering::SeqCst) {
                    true => "ld 1",
                    false => "unavailable (WouldBlock)",
                };
                let id = LinkIdentity {
                    cc: "cc 1".into(),
                    ld: ld.into(),
                    sdk_version: "1".into(),
                    os_build: String::new(),
                };
                Some((PathBuf::new(), id))
            }
            fn link_stamp(&self, _: &[(String, String)], _: Option<&Path>) -> Stamp {
                Stamp::default()
            }
            fn debug_map_args(&self, _: &Path) -> Vec<String> {
                Vec::new()
            }
        }
        let (p, link) = (Later(false.into()), PeerLink::default());
        let ld = || link.get_on(&p, None).unwrap().1.ld;
        let first = ld();
        p.0.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(ld(), first, "not at once");
        link.0.lock().unwrap().as_mut().unwrap().at = old;
        assert_eq!(ld(), "ld 1");
    }

    /// A platform whose identity and stamp the test sets, counting computations.
    struct Fake {
        stamp: Mutex<Stamp>,
        dev: PathBuf,
        computed: std::sync::atomic::AtomicUsize,
    }

    impl Platform for Fake {
        fn link_identity(&self, _: &[(String, String)]) -> Option<LinkIdentity> {
            None
        }
        fn peer_link_identity(&self, dev: Option<&Path>) -> Option<(PathBuf, LinkIdentity)> {
            let n = self
                .computed
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let id = LinkIdentity {
                cc: format!("cc {n}"),
                ld: "ld".into(),
                sdk_version: "1".into(),
                os_build: "b".into(),
            };
            Some((dev.map_or_else(|| self.dev.clone(), Path::to_path_buf), id))
        }
        fn link_stamp(&self, _: &[(String, String)], _: Option<&Path>) -> Stamp {
            self.stamp.lock().unwrap().clone()
        }
        fn debug_map_args(&self, _: &Path) -> Vec<String> {
            Vec::new()
        }
    }

    /// A peer's link identity is computed once per configured developer
    /// dir and stamp: again after a reload changes `developer_dir`, and after the tools
    /// change in place; not on every call.
    #[test]
    fn peer_link_follows_config_and_tools() {
        let td = tempfile::tempdir().unwrap();
        let tool = td.path().join("clang");
        std::fs::write(&tool, "1").unwrap();
        let p = Fake {
            stamp: Mutex::new(Stamp::of([tool.clone()])),
            dev: PathBuf::from("/dev-a"),
            computed: Default::default(),
        };
        let link = PeerLink::default();
        assert_eq!(link.last(), None, "nothing computed yet");
        let cc = |v: Option<(PathBuf, LinkIdentity)>| v.unwrap().1.cc;
        assert_eq!(cc(link.get_on(&p, None)), "cc 0");
        assert_eq!(cc(link.get_on(&p, None)), "cc 0", "memoized");
        assert_eq!(cc(link.last().flatten()), "cc 0");
        // A reload names another developer dir.
        let other = link.get_on(&p, Some(Path::new("/dev-b"))).unwrap();
        assert_eq!(
            (other.0.as_path(), other.1.cc.as_str()),
            (Path::new("/dev-b"), "cc 1")
        );
        assert_eq!(cc(link.get_on(&p, Some(Path::new("/dev-b")))), "cc 1");
        // The tools are updated in place.
        let new = td.path().join("clang.new");
        std::fs::write(&new, "2").unwrap();
        std::fs::rename(&new, &tool).unwrap();
        *p.stamp.lock().unwrap() = Stamp::of([tool.clone()]);
        assert_eq!(cc(link.get_on(&p, Some(Path::new("/dev-b")))), "cc 2");
        assert_eq!(cc(link.get_on(&p, Some(Path::new("/dev-b")))), "cc 2");
    }

    /// One `cc --version`, `cc -dumpmachine` and `ld` per tool environment, not per call: units
    /// whose environments differ only in what the tools don't read share them.
    #[test]
    fn linux_identity_memoized_by_tool_env() {
        let runs = std::sync::atomic::AtomicUsize::new(0);
        let run = |prog: &str, _: &[&str]| {
            runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Some(format!("{prog} 1"))
        };
        let memo = LinuxMemo(Mutex::new(None));
        let host = || glibc("2.41");
        let env = |path: &str, pkg: &str| {
            vec![
                ("PATH".to_string(), path.to_string()),
                ("CARGO_PKG_NAME".to_string(), pkg.to_string()),
            ]
        };
        let count = || runs.load(std::sync::atomic::Ordering::SeqCst);
        let a = memo.get(&env("/a", "x"), Stamp::default(), &run, &host);
        assert!(a.is_some());
        for _ in 0..10 {
            assert_eq!(memo.get(&env("/a", "y"), Stamp::default(), &run, &host), a);
        }
        assert_eq!(
            count(),
            3,
            "spawns for 11 identities of one tool environment"
        );
        memo.get(&env("/b", "x"), Stamp::default(), &run, &host);
        assert_eq!(count(), 6, "another PATH: other tools");
    }

    /// A compile whose environment chooses the driver's `ld` from dirs of its own has no
    /// identity a peer could match: its linking stays here, on both platforms.
    #[test]
    fn no_client_identity_when_the_driver_env_chooses_ld() {
        for p in [&Linux as &dyn Platform, &MacOs] {
            for var in [
                "COMPILER_PATH",
                "GCC_EXEC_PREFIX",
                "NIX_LDFLAGS",
                "NIX_CFLAGS_LINK",
            ] {
                let env = vec![(var.to_string(), "/opt/tools/".to_string())];
                assert_eq!(p.link_identity(&env), None, "{var}");
            }
        }
        if cfg!(target_os = "macos") {
            assert!(MacOs.link_identity(&[]).is_some());
        }
    }

    /// A unit whose link args choose the linker has no identity a peer could match.
    #[test]
    fn no_unit_identity_when_link_args_choose_the_linker() {
        struct Fixed;
        impl Platform for Fixed {
            fn link_identity(&self, _: &[(String, String)]) -> Option<LinkIdentity> {
                Some(LinkIdentity {
                    cc: "cc 1".into(),
                    ld: "ld 1".into(),
                    sdk_version: "1".into(),
                    os_build: String::new(),
                })
            }
            fn peer_link_identity(&self, _: Option<&Path>) -> Option<(PathBuf, LinkIdentity)> {
                None
            }
            fn link_stamp(&self, _: &[(String, String)], _: Option<&Path>) -> Stamp {
                Stamp::default()
            }
            fn debug_map_args(&self, _: &Path) -> Vec<String> {
                Vec::new()
            }
        }
        let args = |extra: &[&str]| {
            let mut v: Vec<std::ffi::OsString> = ["src/main.rs", "--crate-type", "bin"]
                .iter()
                .map(Into::into)
                .collect();
            v.extend(extra.iter().map(Into::into));
            match crate::args::parse(&v, Path::new("/w")) {
                crate::args::Parsed::Args(a) => a,
                crate::args::Parsed::Unsupported(r) => panic!("{r:?}"),
            }
        };
        assert!(unit_link_identity(&Fixed, &args(&[]), &[]).is_some());
        for chosen in [
            "link-arg=-B/opt/ld",
            "link-arg=-fuse-ld=lld",
            "link-args=-B /opt/ld",
            "link-arg=--ld-path=/opt/ld",
        ] {
            assert_eq!(
                unit_link_identity(&Fixed, &args(&["-C", chosen]), &[]),
                None,
                "{chosen}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_platform_identity_from_cc_and_ld() {
        let line = |prog: &str, arg: &str| {
            let out = std::process::Command::new(prog).arg(arg).output().unwrap();
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap()
                .trim()
                .to_string()
        };
        let id = Linux.link_identity(&[]).expect("cc on this machine");
        assert!(id.cc.starts_with(&line("cc", "--version")), "{}", id.cc);
        assert!(id.cc.contains(&line("cc", "-dumpmachine")), "{}", id.cc);
        assert_eq!(id.ld, line("ld", "--version"));
        let libc = crate::key::host_link_info(&[]).sdk_version;
        assert_eq!(
            id.sdk_version,
            libc.split_whitespace().collect::<Vec<_>>().join(" ")
        );
        assert!(!id.sdk_version.is_empty());
        assert_eq!(id.os_build, line("uname", "-r"));
        let (dev, peer) = Linux.peer_link_identity(None).unwrap();
        assert_eq!(dev, PathBuf::new());
        assert_eq!(peer, id);
    }
}
