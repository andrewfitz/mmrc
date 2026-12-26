//! A registry or git package built in a pool slot, by its real paths. Cargo runs there with a
//! link as `CARGO_HOME` (`slot-<i>.cargo-home`, [`crate::pool`]), so what it hands a compile or a
//! build script names the package through that link, another one in each slot. rustc's remaps
//! reach the paths it records itself, not a path a crate has as a value
//! (`env!("CARGO_MANIFEST_DIR")`, its docs' images) nor those a C compiler writes: such outputs
//! were each slot's own, and with them every crate built on them. The link leads to the package
//! under the real `CARGO_HOME`, whose path is the same in all slots and in a build without one.

use crate::key::{self, REAL_CARGO_HOME_VAR};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// The variables cargo names the package's place by. Cargo sets them itself for each compile and
/// build script, so its fingerprints leave out what a `.d` says of them.
const PLACE_VARS: [&str; 2] = ["CARGO_MANIFEST_DIR", "CARGO_MANIFEST_PATH"];

/// A run's `CARGO_HOME` link and the real one.
struct Homes {
    link: PathBuf,
    real: PathBuf,
}

impl Homes {
    /// Those of the environment `env`, if its `CARGO_HOME` is a link's and its package lies there.
    fn of(env: &[(String, String)]) -> Option<Homes> {
        let (link, real) = key::cargo_home(env).filter(|(link, real)| link != real)?;
        let package = crate::envutil::lookup(env, PLACE_VARS[0])?;
        let homes = Homes { link, real };
        homes.in_real(Path::new(package))?;
        Some(homes)
    }

    /// `p`, a path under the link, under the real `CARGO_HOME`: `None` for any other path, and
    /// unless both are the same file now (a cargo that extracts a package again puts it in the
    /// run's own overlay, [`crate::fetch`]).
    fn in_real(&self, p: &Path) -> Option<PathBuf> {
        let twin = self.real.join(p.strip_prefix(&self.link).ok()?);
        (p.canonicalize().ok()? == twin.canonicalize().ok()?).then_some(twin)
    }

    /// The argument `a` with the path it is, or has after its last `=`, moved to the real
    /// `CARGO_HOME`. `None` if it names the link otherwise, or a path that can't be moved.
    fn arg(&self, a: &OsStr) -> Option<OsString> {
        let link = self.link.to_str()?;
        let Some(s) = a.to_str() else {
            return Some(a.to_os_string());
        };
        if !s.contains(link) {
            return Some(a.to_os_string());
        }
        let at = if s.starts_with(link) {
            0
        } else {
            s.rfind('=')? + 1
        };
        let (head, path) = s.split_at(at);
        if head.contains(link) {
            return None;
        }
        let mut out = OsString::from(head);
        out.push(self.in_real(Path::new(path))?);
        Some(out)
    }
}

/// Variables to set (`Some`) or unset for a compile.
type Vars = Vec<(String, Option<OsString>)>;

/// What a compile (`args`, environment `env`) of a package under a slot's `CARGO_HOME` link is
/// without the slot: its arguments, and the variables that change (`None`: unset). It is then
/// the compile a plain cargo runs, key and outputs alike. `None` for any other compile, and when
/// an argument names the link in a way not understood: it stays as cargo ran it.
pub(super) fn plain_compile(
    args: &[OsString],
    env: &[(String, String)],
) -> Option<(Vec<OsString>, Vars)> {
    let homes = Homes::of(env)?;
    let args = args.iter().map(|a| homes.arg(a)).collect::<Option<_>>()?;
    let mut vars = place_vars(&homes, env);
    vars.extend(script_values(&homes, env));
    vars.push(("CARGO_HOME".into(), Some(homes.real.into_os_string())));
    vars.push((REAL_CARGO_HOME_VAR.into(), None));
    Some((args, vars))
}

/// The variables that change for a build script (environment `env`) of a package under a slot's
/// `CARGO_HOME` link, so that what it builds and prints names the package's real place. Its
/// `CARGO_HOME` stays the link: a cargo it starts takes that run's locks, not the shared ones.
pub(crate) fn script_vars(env: &[(String, String)]) -> Vars {
    Homes::of(env).map_or_else(Vec::new, |h| place_vars(&h, env))
}

/// Go to the real place of the current dir if it is in the package of `env` under a slot's
/// `CARGO_HOME` link. Cargo starts a package's compiles and build script in its dir. Unix names
/// that dir by its real path whatever led there; Windows by the link, which the key and the
/// outputs then had. Called before [`apply`] changes what `env` was read from.
pub(crate) fn enter_real(env: &[(String, String)]) {
    let real = Homes::of(env).and_then(|h| h.in_real(&std::env::current_dir().ok()?));
    if let Some(dir) = real {
        let _ = std::env::set_current_dir(dir);
    }
}

/// [`PLACE_VARS`] of `env` under the real `CARGO_HOME`.
fn place_vars(homes: &Homes, env: &[(String, String)]) -> Vars {
    PLACE_VARS
        .into_iter()
        .filter_map(|k| {
            let p = homes.in_real(Path::new(crate::envutil::lookup(env, k)?))?;
            Some((k.to_string(), Some(p.into_os_string())))
        })
        .collect()
}

/// The other variables of `env` that name the package's dir under the link, wherever in their
/// value (`file://<dir>/images`), with its real place: what its build script printed when the
/// script was still told the link. Cargo hands that on until the script runs again.
fn script_values(homes: &Homes, env: &[(String, String)]) -> Vars {
    let dir = crate::envutil::lookup(env, PLACE_VARS[0]);
    let Some((dir, real)) = dir.and_then(|d| {
        let real = homes.in_real(Path::new(d))?;
        Some((d, real.to_str()?.to_string()))
    }) else {
        return Vec::new();
    };
    let moved = |v: &str| {
        if v == dir {
            return real.clone();
        }
        // Windows takes `/` too.
        (['/', std::path::MAIN_SEPARATOR].into_iter()).fold(v.to_string(), |v, sep| {
            v.replace(&format!("{dir}{sep}"), &format!("{real}{sep}"))
        })
    };
    env.iter()
        .filter(|(k, _)| !PLACE_VARS.contains(&k.as_str()))
        .filter_map(|(k, v)| {
            let to = moved(v);
            (to != *v).then(|| (k.clone(), Some(OsString::from(to))))
        })
        .collect()
}

/// Set `vars` in this process's environment.
///
/// # Safety
/// No other thread may run yet.
pub(crate) unsafe fn apply(vars: Vars) {
    for (k, v) in vars {
        crate::reexec::changing(OsStr::new(&k));
        // SAFETY: the caller's promise.
        unsafe {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::fs::symlink;

    /// A real `CARGO_HOME` with a package in it, and a slot's link to an overlay that links the
    /// package: (temp dir, link, real, package dir relative to either).
    fn slot() -> (tempfile::TempDir, PathBuf, PathBuf, &'static str) {
        let td = tempfile::tempdir().unwrap();
        let (real, overlay) = (
            td.path().join("home").join(".cargo"),
            td.path().join("overlay"),
        );
        let rel = if cfg!(windows) {
            r"registry\src\idx\reg-1.0.0"
        } else {
            "registry/src/idx/reg-1.0.0"
        };
        std::fs::create_dir_all(real.join(rel).join("src")).unwrap();
        std::fs::write(real.join(rel).join("src/lib.rs"), "").unwrap();
        std::fs::write(real.join(rel).join("Cargo.toml"), "").unwrap();
        std::fs::create_dir_all(overlay.join(rel).parent().unwrap()).unwrap();
        symlink(real.join(rel), overlay.join(rel)).unwrap();
        let link = td.path().join("pool").join("slot-1.cargo-home");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(&overlay, &link).unwrap();
        (td, link, real, rel)
    }

    fn s(p: &Path) -> String {
        p.to_str().unwrap().to_string()
    }

    fn env(link: &Path, real: &Path, package: &Path) -> Vec<(String, String)> {
        [
            ("CARGO_HOME", s(link)),
            (REAL_CARGO_HOME_VAR, s(real)),
            ("CARGO_MANIFEST_DIR", s(package)),
            ("CARGO_MANIFEST_PATH", s(&package.join("Cargo.toml"))),
        ]
        .map(|(k, v)| (k.to_string(), v))
        .to_vec()
    }

    fn os(a: &[String]) -> Vec<OsString> {
        a.iter().map(OsString::from).collect()
    }

    #[test]
    fn a_package_under_the_link_is_named_by_its_real_place() {
        let (_td, link, real, rel) = slot();
        let env = env(&link, &real, &link.join(rel));
        let compile = |home: &Path| {
            os(&[
                "--crate-name".into(),
                "reg".into(),
                s(&home.join(rel).join("src/lib.rs")),
                "-L".into(),
                format!("native={}", s(&home.join(rel))),
                format!("-Lnative={}", s(&home.join(rel))),
                "--extern=a=/t/liba.rmeta".into(),
            ])
        };
        let (args, vars) = plain_compile(&compile(&link), &env).unwrap();
        assert_eq!(args, compile(&real));
        let set = |p: PathBuf| Some(p.into_os_string());
        let places = vec![
            ("CARGO_MANIFEST_DIR".to_string(), set(real.join(rel))),
            (
                "CARGO_MANIFEST_PATH".to_string(),
                set(real.join(rel).join("Cargo.toml")),
            ),
        ];
        assert_eq!(vars[..2], places);
        assert_eq!(
            vars[2..],
            [
                ("CARGO_HOME".to_string(), set(real.clone())),
                (REAL_CARGO_HOME_VAR.to_string(), None)
            ]
        );
        assert_eq!(script_vars(&env), places, "a script keeps its CARGO_HOME");
    }

    /// What a build script printed while it was still told the link names the real place too, so
    /// a slot's old value makes no output of its own; other values stay.
    #[test]
    fn an_old_script_value_names_the_real_place() {
        let (_td, link, real, rel) = slot();
        let mut env = env(&link, &real, &link.join(rel));
        let url = |home: &Path| format!("file://{}/src/images", s(&home.join(rel)));
        let beside = format!("{}-x/a", s(&link.join(rel)));
        env.push(("DOCS".into(), url(&link)));
        env.push(("INCLUDE".into(), s(&link.join(rel).join("include"))));
        env.push(("ROOT".into(), s(&link.join(rel))));
        env.push(("BESIDE".into(), beside));
        let lib = os(&[s(&link.join(rel).join("src/lib.rs"))]);
        let (_, vars) = plain_compile(&lib, &env).unwrap();
        let of = |k: &str| {
            let v = vars.iter().find(|(n, _)| n == k)?;
            Some(v.1.clone()?.into_string().unwrap())
        };
        assert_eq!(of("DOCS"), Some(url(&real)));
        assert_eq!(of("INCLUDE"), Some(s(&real.join(rel).join("include"))));
        assert_eq!(of("ROOT"), Some(s(&real.join(rel))));
        assert_eq!(of("BESIDE"), None);
    }

    /// Everything else stays as cargo has it: a workspace's own crate, a run without a link, a
    /// package extracted again in the overlay (the real one may be another, or gone), and an
    /// argument that names the link where no path is looked for.
    #[test]
    fn any_other_compile_stays_as_it_is() {
        let (td, link, real, rel) = slot();
        let lib = os(&[s(&link.join(rel).join("src/lib.rs"))]);
        let linked = env(&link, &real, &link.join(rel));
        assert!(plain_compile(&lib, &linked).is_some());

        let own = env(&link, &real, &td.path().join("ws"));
        assert!(plain_compile(&lib, &own).is_none());
        assert!(script_vars(&own).is_empty());
        let plain = env(&real, &real, &real.join(rel));
        assert!(plain_compile(&lib, &plain).is_none());

        let odd = |a: String| plain_compile(&os(&[a]), &linked).is_none();
        assert!(odd(format!("-L{}", s(&link.join(rel)))));
        assert!(odd(format!("--remap-path-prefix={}=/x", s(&link))));
        assert!(odd(s(&link.join("registry/src/idx/gone-1.0.0/lib.rs"))));

        let at = link.canonicalize().unwrap().join(rel);
        if cfg!(windows) {
            std::fs::remove_dir(&at).unwrap();
        } else {
            std::fs::remove_file(&at).unwrap();
        }
        std::fs::create_dir_all(at.join("src")).unwrap();
        std::fs::write(at.join("src/lib.rs"), "").unwrap();
        assert!(plain_compile(&lib, &linked).is_none());
        assert!(script_vars(&linked).is_empty());
    }
}
