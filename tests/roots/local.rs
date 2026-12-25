//! The tests of one machine: the wrapper, the daemon, the store, setup, the shim.

#[path = "../common/mod.rs"]
mod common;

#[path = "../admission.rs"]
mod admission;
#[path = "../classify.rs"]
mod classify;
#[path = "../control.rs"]
mod control;
#[path = "../daemon_flow.rs"]
mod daemon_flow;
#[path = "../dep_info.rs"]
mod dep_info;
#[path = "../dev.rs"]
mod dev;
#[path = "../e2e.rs"]
mod e2e;
#[path = "../extras.rs"]
mod extras;
#[path = "../incremental.rs"]
mod incremental;
#[path = "../janitor.rs"]
mod janitor;
#[path = "../jobserver.rs"]
mod jobserver;
#[path = "../native_libs.rs"]
mod native_libs;
#[path = "../notices.rs"]
mod notices;
#[path = "../pool.rs"]
mod pool;
#[path = "../rustc_link.rs"]
mod rustc_link;
#[path = "../script_cache.rs"]
mod script_cache;
#[path = "../setup.rs"]
mod setup;
#[path = "../spawn.rs"]
mod spawn;
#[path = "../store_flow.rs"]
mod store_flow;
#[path = "../tidy.rs"]
mod tidy;
#[path = "../unadmitted.rs"]
mod unadmitted;
#[path = "../wrapper.rs"]
mod wrapper;

/// Run from a git hook, no git a test starts works on the repository the hook is for.
#[test]
fn tests_never_see_an_outer_git_dir() {
    for k in ["GIT_DIR", "GIT_INDEX_FILE", "GIT_WORK_TREE"] {
        assert!(common::harness::scrubbed(k.as_ref()), "{k}");
    }
}

/// The dirs of a test process that was killed go at the next run; those of a running one, and
/// anything else, stay.
#[test]
fn scratch_dirs_of_gone_processes_go() {
    let tmp = tempfile::tempdir().unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("--list")
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let gone = child.id();
    child.wait().unwrap();
    let dir = |name: String| {
        let d = tmp.path().join(name);
        std::fs::create_dir_all(d.join("state")).unwrap();
        d
    };
    let left = dir(format!("rfe-{gone}-abc"));
    let kept = [
        dir(format!("rfe-{}-abc", std::process::id())),
        dir(format!("rfe-{gone}-abcd")),
        dir(format!("own-{gone}-abc")),
        dir("rfe-0-abc".into()),
        dir("rfeabc".into()),
    ];
    common::scratch::sweep(tmp.path());
    assert!(!left.exists());
    for k in kept {
        assert!(k.exists(), "{k:?}");
    }
    let mine = common::scratch::Scratch::new("rft");
    let name = mine.path().file_name().unwrap().to_str().unwrap();
    let start = format!("rft-{}-", std::process::id());
    assert!(name.starts_with(&start), "{name}");
}

/// Cargo finds no test file by itself (`autotests = false`): one named nowhere would never run.
#[test]
fn every_test_file_is_in_a_binary() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let read = |p: &str| (std::fs::read_to_string(root.join(p)).unwrap()).replace('\r', "");
    let roots = read("tests/roots/local.rs") + &read("tests/roots/remote.rs");
    let manifest = read("Cargo.toml");
    let missing: Vec<String> = std::fs::read_dir(root.join("tests"))
        .unwrap()
        .filter_map(|e| {
            e.unwrap()
                .file_name()
                .to_str()?
                .strip_suffix(".rs")
                .map(String::from)
        })
        .filter(|f| {
            !roots.contains(&format!("#[path = \"../{f}.rs\"]\nmod {f};"))
                && !manifest.contains(&format!("[[test]]\nname = \"{f}\"\n"))
        })
        .collect();
    assert!(
        missing.is_empty(),
        "in no root of tests/roots and no [[test]]: {missing:?}"
    );
}
