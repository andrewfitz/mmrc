//! Link identity: whether a peer links exactly as this machine would.

use crate::envutil::lookup;
use crate::key::{command_output, host_link_info};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The linker and SDK a machine links with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkIdentity {
    pub cc: String,
    pub ld: String,
    pub sdk_version: String,
    pub os_build: String,
}

impl LinkIdentity {
    /// `Ok` if a unit linked under `other` links exactly as under `self`: `cc`, `ld` and
    /// `sdk_version` (the macOS SDK, or the Linux libc) are equal and known (`os_build` is
    /// informational). Otherwise the first difference, as `"<field>: <self> vs <other>"`. A
    /// field neither side could read (empty, or `unavailable ...`) matches nothing: equal
    /// ignorance proves no equal linker.
    pub fn compatible(&self, other: &LinkIdentity) -> Result<(), String> {
        for (name, a, b) in [
            ("cc", &self.cc, &other.cc),
            ("ld", &self.ld, &other.ld),
            ("sdk_version", &self.sdk_version, &other.sdk_version),
        ] {
            if a != b {
                return Err(format!("{name}: {a} vs {b}"));
            }
            if !known(a) {
                return Err(format!("{name}: unknown ({a:?})"));
            }
        }
        Ok(())
    }

    /// Whether every field that [`LinkIdentity::compatible`] compares is known.
    fn whole(&self) -> bool {
        [&self.cc, &self.ld, &self.sdk_version]
            .into_iter()
            .all(|f| known(f))
    }
}

/// Whether a link identity field says something: not empty, not a tool's `unavailable ...`.
fn known(field: &str) -> bool {
    !field.trim().is_empty() && !field.starts_with("unavailable")
}

/// How long an identity that is missing, or lacks a field, is kept: a tool that could not run
/// (no process could start just then) may run later with no file of its [`Stamp`] changed.
const UNREAD_KEPT: Duration = Duration::from_secs(60);

/// Whether the memoized identity `id`, read at `at`, stands while its [`Stamp`] is the same.
pub(crate) fn stands(id: Option<&LinkIdentity>, at: Instant) -> bool {
    id.is_some_and(LinkIdentity::whole) || at.elapsed() < UNREAD_KEPT
}

/// (dev, ino, size, mtime s, mtime ns, ctime s, ctime ns) of a file.
type FileStamp = (u64, u64, u64, i64, i64, i64, i64);

/// The files a link identity is read from, as they are on disk now: each path, with its
/// [`FileStamp`] (`None` if it is missing). A tool or SDK updated in place (an Xcode or
/// Command Line Tools update, a gcc, binutils or libc upgrade), a different one first on
/// `PATH`, or a re-pointed `xcode-select` changes it: a memoized identity whose stamp no longer
/// matches is computed again, as the key's link facts are.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Stamp(Vec<(PathBuf, Option<FileStamp>)>);

impl Stamp {
    /// The stamp of `paths` (symlinks followed: re-pointing one changes the file stamped).
    pub fn of(paths: impl IntoIterator<Item = PathBuf>) -> Stamp {
        use crate::sys::fs::MetadataExt;
        Stamp(
            paths
                .into_iter()
                .map(|p| {
                    let m = std::fs::metadata(&p).ok().map(|m| {
                        let size = m.size();
                        let (dev, ino) = if cfg!(windows) {
                            crate::sys::fs::file_id(&p).unwrap_or((m.dev(), m.ino()))
                        } else {
                            (m.dev(), m.ino())
                        };
                        (
                            dev,
                            ino,
                            size,
                            m.mtime(),
                            m.mtime_nsec(),
                            m.ctime(),
                            m.ctime_nsec(),
                        )
                    });
                    (p, m)
                })
                .collect(),
        )
    }
}

/// Where `prog` runs from for a host tool run with `env` added to the daemon's own environment:
/// the first dir of `PATH` (`env`'s, else the daemon's) holding it.
pub fn which(prog: &str, env: &[(String, String)]) -> Option<PathBuf> {
    let path = lookup(env, "PATH")
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PATH"))?;
    std::env::split_paths(&path)
        .map(|d| crate::sys::fs::exe_path(&d.join(prog)))
        .find(|p| p.is_file())
}

/// The default developer dirs, in [`developer_dir`]'s order after the configured one and
/// `xcode-select`'s.
const DEFAULT_DEVELOPER_DIRS: [&str; 2] = [
    "/Applications/Xcode.app/Contents/Developer",
    "/Library/Developer/CommandLineTools",
];

/// Where `xcode-select -s` records the selected developer dir (a symlink to it).
const XCODE_SELECT_LINK: &str = "/var/db/xcode_select_link";

/// Where Xcode records that its license was accepted: until then its tools fail.
const XCODE_LICENSE: &str = "/Library/Preferences/com.apple.dt.Xcode.plist";

/// macOS: the [`Stamp`] of what decides the link identity for host tools run with `env` added
/// (developer dir `configured` too, for a peer): in every developer dir that may be used (the
/// `DEVELOPER_DIR` in `env`, `configured`, `xcode-select`'s, the defaults) its `clang`, `ld`
/// and SDKs, the `SDKROOT` in `env`, the `cc` and `ld` on `PATH`, and [`XCODE_LICENSE`]. Only
/// stats: no process.
pub fn mac_stamp(env: &[(String, String)], configured: Option<&Path>) -> Stamp {
    let mut devs: Vec<PathBuf> = Vec::new();
    devs.extend(lookup(env, "DEVELOPER_DIR").map(PathBuf::from));
    devs.extend(configured.map(Path::to_path_buf));
    devs.extend(std::fs::read_link(XCODE_SELECT_LINK).ok());
    devs.extend(DEFAULT_DEVELOPER_DIRS.map(PathBuf::from));
    let mut paths = Vec::new();
    for d in &devs {
        for f in [
            "usr/bin/clang",
            "usr/bin/ld",
            "Toolchains/XcodeDefault.xctoolchain/usr/bin/clang",
            "Toolchains/XcodeDefault.xctoolchain/usr/bin/ld",
            "SDKs/MacOSX.sdk",
            "Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk",
        ] {
            paths.push(d.join(f));
        }
    }
    paths.extend(lookup(env, "SDKROOT").map(PathBuf::from));
    paths.extend(which("cc", env));
    paths.extend(which("ld", env));
    paths.push(PathBuf::from(XCODE_LICENSE));
    Stamp::of(paths)
}

/// First line of `text`, trimmed.
fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or_default().trim().to_string()
}

/// First line of a host tool's stdout (`stderr` false) or stderr, or why there is none.
fn tool_line(prog: &str, args: &[&str], env: &[(String, String)], stderr: bool) -> String {
    match command_output(prog, args, env) {
        Ok((o, e)) => {
            let line = first_line(if stderr { &e } else { &o });
            if line.is_empty() {
                "unavailable (empty)".to_string()
            } else {
                line
            }
        }
        Err(e) => e,
    }
}

/// What decides [`identity`] for an environment: its `DEVELOPER_DIR` and `SDKROOT`, and the
/// `cc` and `ld` its `PATH` resolves to (canonical).
type IdentityKey = (
    Option<String>,
    Option<String>,
    Option<PathBuf>,
    Option<PathBuf>,
);

/// The [`IdentityKey`] of `env`: two `PATH`s that resolve the same `cc` and `ld` (per-worktree
/// direnv dirs, project bins) share an identity (keyed on the whole `PATH`, each one cost a
/// fresh `cc --version`, `ld -v`, `xcrun` and `sw_vers`).
fn identity_key(env: &[(String, String)]) -> IdentityKey {
    let tool = |name: &str| which(name, env).map(|p| std::fs::canonicalize(&p).unwrap_or(p));
    (
        lookup(env, "DEVELOPER_DIR").map(str::to_string),
        lookup(env, "SDKROOT").map(str::to_string),
        tool("cc"),
        tool("ld"),
    )
}

/// This machine's link identity with `env` added to the host tools' environment: line 1 of
/// `cc --version`, line 1 of `ld -v`'s stderr, and [`host_link_info`]. Memoized by
/// [`identity_key`], and computed again once the files it comes from change ([`mac_stamp`],
/// off macOS the libc's too, [`crate::key::libc_files`]), or soon where a tool could not run
/// ([`stands`]).
pub fn identity(env: &[(String, String)]) -> LinkIdentity {
    type Memo = HashMap<IdentityKey, ((Stamp, Stamp), Instant, LinkIdentity)>;
    static MEMO: OnceLock<Mutex<Memo>> = OnceLock::new();
    let memo = MEMO.get_or_init(Default::default);
    let lock = || memo.lock().unwrap_or_else(|p| p.into_inner());
    let key = identity_key(env);
    let libc = if cfg!(target_os = "macos") {
        Stamp::default()
    } else {
        Stamp::of(crate::key::libc_files(env))
    };
    let stamp = (mac_stamp(env, None), libc);
    if let Some((s, at, id)) = lock().get(&key)
        && *s == stamp
        && stands(Some(id), *at)
    {
        return id.clone();
    }
    let info = host_link_info(env);
    let id = LinkIdentity {
        cc: tool_line("cc", &["--version"], env, false),
        ld: tool_line("ld", &["-v"], env, true),
        sdk_version: info.sdk_version,
        os_build: info.os_build,
    };
    let mut m = lock();
    if m.len() >= IDENTITY_MEMO_CAP && !m.contains_key(&key) {
        m.clear();
    }
    m.insert(key, (stamp, Instant::now(), id.clone()));
    id
}

/// Environments [`identity`] keeps identities for (beyond, it starts over).
const IDENTITY_MEMO_CAP: usize = 64;

/// stdout of a successful run of `prog`, trimmed; `None` if it failed or printed nothing.
fn stdout_of(prog: &str, args: &[&str], env: &[(&str, &Path)]) -> Option<String> {
    let out = Command::new(prog)
        .args(args)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !s.is_empty()).then_some(s)
}

/// The developer dir `xcode-select -p` names, if it names one.
pub fn xcode_select() -> Option<PathBuf> {
    stdout_of("xcode-select", &["-p"], &[]).map(PathBuf::from)
}

/// The developer dir to link with: the first of the configured dir,
/// `select()`, `/Applications/Xcode.app/Contents/Developer` and
/// `/Library/Developer/CommandLineTools` for which `probe` holds.
pub fn developer_dir(
    configured: Option<&Path>,
    select: &dyn Fn() -> Option<PathBuf>,
    probe: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    configured
        .map(Path::to_path_buf)
        .into_iter()
        .chain(std::iter::once_with(select).flatten())
        .chain(DEFAULT_DEVELOPER_DIRS.map(PathBuf::from))
        .find(|d| probe(d))
}

/// The SDK path `xcrun` resolves with `DEVELOPER_DIR=dev`.
fn sdk_path(dev: &Path) -> Option<String> {
    stdout_of(
        "xcrun",
        &["--sdk", "macosx", "--show-sdk-path"],
        &[("DEVELOPER_DIR", dev)],
    )
}

/// Whether `xcrun --sdk macosx --show-sdk-path` resolves an SDK with `DEVELOPER_DIR=dev`.
pub fn sdk_probe(dev: &Path) -> bool {
    sdk_path(dev).is_some()
}

/// `DEVELOPER_DIR` and `SDKROOT` for linking with developer dir `dev`.
pub fn toolchain_env(dev: &Path) -> std::io::Result<Vec<(String, String)>> {
    let sdk = sdk_path(dev).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("no macOS SDK under developer dir {}", dev.display()),
        )
    })?;
    Ok(vec![
        ("DEVELOPER_DIR".to_string(), dev.display().to_string()),
        ("SDKROOT".to_string(), sdk),
    ])
}

/// This machine's developer dir and link identity as a peer (`configured` is the config's
/// `developer_dir`); `None` if no developer dir resolves an SDK.
pub fn peer_identity(configured: Option<&Path>) -> Option<(PathBuf, LinkIdentity)> {
    let dev = developer_dir(configured, &xcode_select, &sdk_probe)?;
    let env = toolchain_env(&dev).ok()?;
    Some((dev, identity(&env)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const XCODE: &str = "/Applications/Xcode.app/Contents/Developer";
    const CLT: &str = "/Library/Developer/CommandLineTools";

    fn id(cc: &str) -> LinkIdentity {
        LinkIdentity {
            cc: cc.into(),
            ld: "@(#)PROGRAM:ld PROJECT:ld-1".into(),
            sdk_version: "27.2".into(),
            os_build: "26B131".into(),
        }
    }

    #[test]
    fn compatible_names_first_difference() {
        let a = id("Apple clang version 21.0.0 (clang-2100.4.1.1)");
        let b = id("Apple clang version 21.0.0 (clang-2100.3.34.2)");
        let e = a.compatible(&b).unwrap_err();
        assert!(e.contains("(clang-2100.4.1.1)"), "{e}");
        assert!(e.contains("(clang-2100.3.34.2)"), "{e}");
        assert_eq!(
            e,
            "cc: Apple clang version 21.0.0 (clang-2100.4.1.1) vs \
             Apple clang version 21.0.0 (clang-2100.3.34.2)"
        );
        assert_eq!(a.compatible(&a), Ok(()));

        // `os_build` is informational; `ld` and `sdk_version` are not.
        let mut c = a.clone();
        c.os_build = "other".into();
        assert_eq!(a.compatible(&c), Ok(()));
        c.sdk_version = "26.0".into();
        assert_eq!(a.compatible(&c), Err("sdk_version: 27.2 vs 26.0".into()));
        c.ld = "ld-2".into();
        assert!(a.compatible(&c).unwrap_err().starts_with("ld: "));
    }

    /// A field neither side could read matches nothing (two machines whose `ld`
    /// or libc can't be asked are not proven to link alike).
    #[test]
    fn unknown_fields_are_never_compatible() {
        let a = id("cc 1");
        for unknown in ["", "unavailable (NotFound)", "unavailable (empty)"] {
            let mut u = a.clone();
            u.ld = unknown.into();
            assert!(u.compatible(&u).unwrap_err().starts_with("ld: unknown"));
            assert!(u.compatible(&a).is_err() && a.compatible(&u).is_err());
            let mut u = a.clone();
            u.sdk_version = unknown.into();
            assert!(u.compatible(&u).is_err(), "{unknown:?}");
        }
        assert_eq!(a.compatible(&a), Ok(()));
    }

    /// A stamp changes when a stamped file is replaced or appears, not when it is
    /// only read.
    #[cfg(unix)]
    #[test]
    fn stamp_sees_a_tool_replaced_in_place() {
        let td = tempfile::tempdir().unwrap();
        let tool = td.path().join("ld");
        let gone = td.path().join("cc");
        std::fs::write(&tool, "v1").unwrap();
        let paths = || [tool.clone(), gone.clone()];
        let a = Stamp::of(paths());
        assert_eq!(Stamp::of(paths()), a, "nothing changed");
        let _ = std::fs::read(&tool).unwrap();
        assert_eq!(Stamp::of(paths()), a, "read only");
        // An upgrade installs a new file over the old one.
        let new = td.path().join("ld.new");
        std::fs::write(&new, "v2").unwrap();
        std::fs::rename(&new, &tool).unwrap();
        let b = Stamp::of(paths());
        assert_ne!(b, a);
        std::fs::write(&gone, "cc").unwrap();
        assert_ne!(Stamp::of(paths()), b, "a tool that appeared");
    }

    /// The identity memo is keyed on the `cc` and `ld` a `PATH` resolves to, not
    /// on the `PATH` itself; `DEVELOPER_DIR` and `SDKROOT` stay in the key.
    #[cfg(unix)]
    #[test]
    fn identity_key_follows_the_resolved_tools() {
        let td = tempfile::tempdir().unwrap();
        let (tools, other, empty) = (
            td.path().join("t"),
            td.path().join("o"),
            td.path().join("e"),
        );
        for d in [&tools, &other, &empty] {
            std::fs::create_dir_all(d).unwrap();
        }
        for t in ["cc", "ld"] {
            std::fs::write(tools.join(t), t).unwrap();
            std::fs::write(other.join(t), t).unwrap();
        }
        // A project bin dir in front, holding neither tool.
        crate::sys::fs::symlink(tools.join("cc"), empty.join("cc-link")).unwrap();
        let path = |dirs: &[&PathBuf]| {
            let p = std::env::join_paths(dirs).unwrap();
            ("PATH".to_string(), p.to_str().unwrap().to_string())
        };
        let a = [path(&[&tools])];
        let b = [path(&[&empty, &tools])];
        assert_eq!(identity_key(&a), identity_key(&b));
        assert_eq!(
            identity_key(&a).2,
            Some(tools.join("cc").canonicalize().unwrap())
        );
        assert_ne!(identity_key(&a), identity_key(&[path(&[&other])]));
        let dev = ("DEVELOPER_DIR".to_string(), "/dev-a".to_string());
        assert_ne!(identity_key(&a), identity_key(&[a[0].clone(), dev]));
    }

    /// `which` looks in `env`'s `PATH` first, else the daemon's.
    #[cfg(unix)]
    #[test]
    fn which_uses_the_given_path() {
        let td = tempfile::tempdir().unwrap();
        let (a, b) = (td.path().join("a"), td.path().join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(b.join("tool"), "").unwrap();
        let path = std::env::join_paths([&a, &b]).unwrap();
        let env = [("PATH".to_string(), path.to_str().unwrap().to_string())];
        assert_eq!(which("tool", &env), Some(b.join("tool")));
        assert_eq!(which("mmrc-no-such-tool", &env), None);
        assert!(which("sh", &[]).is_some(), "the daemon's PATH");
    }

    #[test]
    fn developer_dir_skips_unusable_xcode_select() {
        let got = developer_dir(None, &|| Some(PathBuf::from(CLT)), &|p| p != Path::new(CLT));
        assert_eq!(got, Some(PathBuf::from(XCODE)));
    }

    #[test]
    fn developer_dir_prefers_configured_then_select() {
        let all = |_: &Path| true;
        let sel = || Some(PathBuf::from("/sel"));
        assert_eq!(
            developer_dir(Some(Path::new("/cfg")), &sel, &all),
            Some(PathBuf::from("/cfg"))
        );
        assert_eq!(developer_dir(None, &sel, &all), Some(PathBuf::from("/sel")));
        assert_eq!(
            developer_dir(None, &|| None, &|p| p == Path::new(CLT)),
            Some(PathBuf::from(CLT))
        );
        // An unusable configured dir falls through to the next candidate.
        assert_eq!(
            developer_dir(Some(Path::new("/cfg")), &sel, &|p| p != Path::new("/cfg")),
            Some(PathBuf::from("/sel"))
        );
    }

    #[test]
    fn developer_dir_none_when_nothing_probes() {
        let got = developer_dir(
            Some(Path::new("/cfg")),
            &|| Some(PathBuf::from(CLT)),
            &|_| false,
        );
        assert_eq!(got, None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn identity_of_this_machine_is_filled() {
        let (dev, id) = peer_identity(None).expect("this Mac has a developer dir");
        assert!(dev.is_dir(), "{}", dev.display());
        assert!(id.ld.starts_with("@(#)PROGRAM:ld"), "{}", id.ld);
        assert!(!id.sdk_version.is_empty());
        assert!(
            !id.sdk_version.starts_with("unavailable"),
            "{}",
            id.sdk_version
        );
        assert!(id.cc.contains("clang"), "{}", id.cc);
        assert!(!id.cc.contains('\n') && !id.ld.contains('\n'));
        assert!(!id.os_build.is_empty());
        // Memoized per (DEVELOPER_DIR, SDKROOT) and stable.
        let env = toolchain_env(&dev).unwrap();
        assert_eq!(identity(&env), id);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn toolchain_env_names_dev_dir_and_sdk() {
        let dev = developer_dir(None, &xcode_select, &sdk_probe).expect("developer dir");
        assert!(sdk_probe(&dev));
        assert_eq!(xcode_select().map(|p| p.is_dir()), Some(true));
        let env = toolchain_env(&dev).unwrap();
        assert_eq!(env[0], ("DEVELOPER_DIR".into(), dev.display().to_string()));
        assert_eq!(env[1].0, "SDKROOT");
        assert!(Path::new(&env[1].1).is_dir(), "{}", env[1].1);
        let bogus = Path::new("/nonexistent/mmrc-dev-dir");
        assert!(!sdk_probe(bogus));
        assert!(toolchain_env(bogus).is_err());
    }

    #[cfg(all(target_os = "macos", feature = "test-hooks"))]
    #[test]
    fn test_link_cc_hook_uses_peer_identity() {
        let h = crate::daemon::hooks::Hooks::from_env(&|k| {
            (k == "MMRC_TEST_LINK_CC").then(|| "clang-0".to_string())
        });
        let got = h.link_identity().expect("override set");
        let (_, mine) = peer_identity(None).expect("peer identity");
        assert_eq!(got.cc, "clang-0");
        assert_eq!(got.ld, mine.ld);
        assert_eq!(got.sdk_version, mine.sdk_version);
        assert_eq!(got.os_build, mine.os_build);
        assert!(
            got.compatible(&mine)
                .unwrap_err()
                .starts_with("cc: clang-0 vs ")
        );
    }
}
