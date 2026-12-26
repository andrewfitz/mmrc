//! What mmrc knows of its own build: the binary names it, and the library holds none of it (no
//! path of the checkout, no build identity or time), so its compile is shared between
//! checkouts, target dirs and commits.

use std::path::PathBuf;
use std::process::Command;

/// `mmrc --version --protocols` names this build (`git describe` of the checkout it was built
/// from) and the time its sources were committed.
#[test]
fn binary_names_its_build() {
    let out = Command::new(env!("CARGO_BIN_EXE_mmrc"))
        .args(["--version", "--protocols"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let v = String::from_utf8_lossy(&out.stdout);
    let first = format!(
        "mmrc {} ({})",
        env!("CARGO_PKG_VERSION"),
        env!("BUILD_IDENTITY")
    );
    assert_eq!(v.lines().next(), Some(first.as_str()));
    let built = format!("built {}", env!("BUILD_TIME"));
    assert!(v.lines().any(|l| l == built), "{v}");
    assert!(env!("BUILD_TIME").parse::<u64>().unwrap() > 1_600_000_000);
}

/// A build of the published package says when its version was released, not when it was
/// compiled: `Cargo.toml` names that time, and for this version.
#[test]
fn this_version_says_when_it_was_released() {
    let toml = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")).unwrap();
    let toml: toml_edit::DocumentMut = toml.parse().unwrap();
    let released = toml["package"]["metadata"]["released"].as_table().unwrap();
    let (version, time) = released.iter().next().unwrap();
    assert_eq!(
        version,
        env!("CARGO_PKG_VERSION"),
        "set it with each version"
    );
    assert_eq!(released.len(), 1);
    assert!(time.as_integer().unwrap() > 1_700_000_000);
}

/// The library alone knows no build until one is handed to it.
#[test]
fn library_build_unset_until_set() {
    assert_eq!(mmrc::build(), env!("CARGO_PKG_VERSION"));
    assert_eq!(mmrc::build_time(), 0);
    assert!(mmrc::build_checkout().is_none());
}

/// The newest `libmmrc-*.rlib` of this build: beside this test binary, in a `deps` dir beside
/// it or above, or in a unit's `out` dir of the package's build dirs.
fn newest_lib_rlib() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let mut dirs: Vec<PathBuf> = Vec::new();
    for a in exe.ancestors().skip(1).take(4) {
        dirs.push(a.to_path_buf());
        dirs.push(a.join("deps"));
        let units = std::fs::read_dir(a).into_iter().flatten();
        dirs.extend(units.filter_map(Result::ok).map(|u| u.path().join("out")));
    }
    dirs.iter()
        .filter_map(|d| std::fs::read_dir(d).ok())
        .flatten()
        .filter_map(Result::ok)
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.starts_with("libmmrc-") && name.ends_with(".rlib")
        })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .max()
        .map(|(_, p)| p)
}

/// The library's rlib holds neither the checkout's path nor the build's identity.
#[test]
fn lib_rlib_holds_no_build_facts() {
    let Some(rlib) = newest_lib_rlib() else {
        panic!("no libmmrc rlib near {:?}", std::env::current_exe());
    };
    let bytes = std::fs::read(&rlib).unwrap();
    let has = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
    let identity = env!("BUILD_IDENTITY");
    if identity != env!("CARGO_PKG_VERSION") {
        assert!(
            !has(identity.as_bytes()),
            "{} holds {identity}",
            rlib.display()
        );
    }
    // Without mmrc's remaps the debug info names the checkout anyway. With them it names
    // source files under `/mmrc-src/src`.
    if !has(b"/mmrc-src/src") && !has(b"/mmrc-src\\src") {
        eprintln!(
            "{} was built without mmrc's path remaps: its paths not checked",
            rlib.display()
        );
        return;
    }
    let checkout = env!("CARGO_MANIFEST_DIR").as_bytes();
    assert!(
        !has(checkout),
        "{} holds the checkout path {}",
        rlib.display(),
        env!("CARGO_MANIFEST_DIR")
    );
}
