//! Request classification and stored text, against an in-process
//! daemon driven by fake wrappers that run the real `rustc` from PATH.

use mmrc::config::Config;
use mmrc::key::{SRC_PLACEHOLDER, TARGET_PLACEHOLDER};
use mmrc::protocol::{Request, ServerMsg};
use std::path::Path;

use crate::common;

use common::inproc::*;

/// Every passthrough reason's key in `stats.json`.
const REASONS: [&str; 10] = [
    "incremental",
    "local_only",
    "packed_debuginfo",
    "side_files",
    "workspace_wrapper",
    "no_dep_info",
    "unparseable",
    "unknown_flag",
    "stdout",
    "disabled",
];

fn reasons(h: &Harness) -> Vec<u64> {
    let v = h.state.stats.snapshot().passthrough_reasons;
    REASONS.iter().map(|r| v[*r]).collect()
}

/// The lib unit in target dir `t` with `edit` applied to its rustc arguments.
fn unit_with(h: &Harness, t: &Path, edit: impl FnOnce(&mut Vec<String>)) -> Request {
    let mut args = lib_args(t, "foo");
    edit(&mut args);
    request(&h.ws, args, env_for(t))
}

/// An in-process request carries the environment a scrubbed subprocess
/// would, not the developer's: the test `HOME` and `CARGO_HOME`, and no `MMRC_*` but the
/// harness's own (`MMRC_DISABLE`, `MMRC_CARGO_HOME_REAL` from a pooled outer run, ...).
#[test]
fn request_env_is_scrubbed() {
    let t = tempfile::tempdir().unwrap();
    let env = env_for(t.path());
    let get = |k: &str| {
        env.iter()
            .rev()
            .find(|(h, _)| h == k)
            .map(|(_, v)| v.clone())
    };
    let path = |p: std::path::PathBuf| Some(p.display().to_string());
    assert_eq!(get("HOME"), path(common::harness::test_default_home()));
    assert_eq!(get("CARGO_HOME"), path(common::harness::test_cargo_home()));
    let ours = [
        "MMRC_TEST_ROOTS",
        "MMRC_TEST_MEM",
        "MMRC_TEST_FREE_BYTES",
        "MMRC_TEST_REAL_CARGO_HOME",
        "MMRC_TEST_PARENT",
    ];
    for (k, _) in &env {
        assert!(
            !k.starts_with("MMRC") || ours.contains(&k.as_str()),
            "{k} leaked into a request"
        );
        assert!(!k.starts_with("RUSTC"), "{k} leaked into a request");
    }
}

/// Each kind of passthrough is counted under its own reason and nowhere else; the total is
/// their sum. An unknown flag is one of them.
#[test]
fn each_passthrough_counted_under_its_reason() {
    let h = Harness::start(
        Config {
            cores: Some(4),
            local_only: vec!["lonely".into()],
            ..Config::default()
        },
        |_| {},
    );
    let t = h.target("t");
    let set = |args: &mut Vec<String>, flag: &str, value: &str| {
        let i = args.iter().position(|a| a == flag).unwrap();
        args[i + 1] = value.into();
    };
    let requests: Vec<(&str, Request)> = vec![
        (
            "incremental",
            unit_with(&h, &t, |a| {
                a.extend(["-C".into(), format!("incremental={}", s(&t.join("inc")))])
            }),
        ),
        (
            "local_only",
            unit_with(&h, &t, |a| set(a, "--crate-name", "lonely")),
        ),
        (
            "packed_debuginfo",
            unit_with(&h, &t, |a| a.push("-Csplit-debuginfo=packed".into())),
        ),
        (
            "side_files",
            unit_with(&h, &t, |a| a.push("-Csave-temps".into())),
        ),
        ("workspace_wrapper", {
            let mut r = unit(&h, &t);
            r.tools = vec!["/opt/bin/my-wrapper".into()];
            r.args.insert(0, "rustc".into());
            r
        }),
        (
            "no_dep_info",
            unit_with(&h, &t, |a| {
                let i = a.iter().position(|x| x.starts_with("--emit=")).unwrap();
                a[i] = "--emit=metadata,link".into();
            }),
        ),
        (
            "unparseable",
            unit_with(&h, &t, |a| set(a, "--crate-type", "no-such-type")),
        ),
        (
            "unknown_flag",
            unit_with(&h, &t, |a| {
                a.insert(0, "VALUE".into());
                a.insert(0, "--new-flag".into());
            }),
        ),
        (
            "stdout",
            unit_with(&h, &t, |a| a.extend(["-o".into(), "-".into()])),
        ),
        ("disabled", {
            let mut r = unit(&h, &t);
            r.env.push(("MMRC_DISABLE".into(), "1".into()));
            r
        }),
    ];
    assert_eq!(requests.len(), REASONS.len());
    for (reason, req) in requests {
        let before = reasons(&h);
        let mut c = h.connect(req);
        assert_eq!(c.recv_decision(), c.run_local(false), "{reason}");
        drop(c);
        let after = reasons(&h);
        for (i, r) in REASONS.iter().enumerate() {
            let want = before[i] + u64::from(*r == reason);
            assert_eq!(after[i], want, "{r} after a {reason} request");
        }
    }
    assert_eq!(reasons(&h), vec![1; REASONS.len()]);
    // Doctor's unknown-flag hint names it (the carried need).
    assert_eq!(h.status().last_unknown_flag.as_deref(), Some("--new-flag"));
    assert_eq!(h.stat("passthrough"), REASONS.len() as u64);
    assert_eq!(h.stat("requests"), REASONS.len() as u64);
    assert_eq!(h.stat("local_uncached"), 0);
}

/// A unit whose target dir the user remaps (after the wrapper's prefix, so theirs wins) is
/// keyed to its target dir: an identical unit in another target dir, remapped the same way,
/// compiles again instead of hitting. Both are counted.
#[test]
fn user_remap_unit_bound_and_counted() {
    let h = Harness::default();
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let req = |t: &Path| {
        let mut args = lib_args(t, "foo");
        let ours = args.pop().unwrap();
        assert!(ours.ends_with("=/mmrc-target"), "{ours}");
        args.push(format!("--remap-path-prefix={}=/mine", s(t)));
        request(&h.ws, args, env_for(t))
    };
    let ra = req(&ta);
    let mut c = h.connect(ra.clone());
    assert_eq!(lead(&mut c, &ra).code, 0);
    drop(c);
    let rb = req(&tb);
    let mut c = h.connect(rb.clone());
    assert_eq!(
        c.recv_decision(),
        c.run_local(true),
        "shared across target dirs"
    );
    let out = compile(&rb);
    out.finish(&mut c, 0);
    drop(c);
    assert_eq!(h.stat("bound_by_user_remap"), 2);
    assert_eq!(h.stat("hits"), 0);
    // Within its own target dir it is still cached.
    let mut c = h.connect(req(&ta));
    assert_eq!(c.recv_decision(), ServerMsg::Hit);
    assert_eq!(c.relay().end, Some(ServerMsg::Done { code: 0 }));
    assert_eq!(h.stat("bound_by_user_remap"), 3);
}

/// A library whose warning quotes both placeholders' text.
const PLACEHOLDER_RS: &str = "#[deprecated(note = \"see @MMRC_SRC@/notes, @MMRC_TARGET@ and @@MMRC_SRC@@\")]\n\
     pub fn old() {}\n\
     pub fn uses_old() { old() }\n";

/// Compiler output that contains the placeholders' text is replayed byte for byte in
/// another checkout and target dir: only the real roots are rewritten.
#[test]
fn placeholder_text_in_stderr_replayed_verbatim() {
    let h = Harness::default();
    let wa = h.ws.clone();
    let wb = h.ws.with_file_name("ws-b");
    std::fs::create_dir_all(wb.join("src")).unwrap();
    for w in [&wa, &wb] {
        std::fs::write(w.join("src/lib.rs"), PLACEHOLDER_RS).unwrap();
    }
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let req = |w: &Path, t: &Path| {
        let mut env = env_for(t);
        env.retain(|(k, _)| k != "CARGO_MANIFEST_DIR");
        env.push(("CARGO_MANIFEST_DIR".into(), s(w)));
        request(w, lib_args(t, "foo"), env)
    };
    let ra = req(&wa, &ta);
    let mut c = h.connect(ra.clone());
    let led = lead(&mut c, &ra);
    assert_eq!(led.code, 0);
    let stderr = led.stderr();
    assert!(
        count(&stderr, SRC_PLACEHOLDER) >= 2,
        "{}",
        String::from_utf8_lossy(&stderr)
    );
    assert!(count(&stderr, TARGET_PLACEHOLDER) >= 1);
    drop(c);

    let rb = req(&wb, &tb);
    let mut c = h.connect(rb.clone());
    assert_eq!(c.recv_decision(), ServerMsg::Hit);
    let replayed = c.relay();
    assert_eq!(replayed.end, Some(ServerMsg::Done { code: 0 }));
    drop(c);
    // What rustc itself prints in checkout B.
    let direct = compile(&rb);
    assert_eq!(direct.code, 0);
    assert_eq!(
        String::from_utf8_lossy(&replayed.stderr),
        String::from_utf8_lossy(&direct.stderr())
    );
    assert_eq!(replayed.stdout, direct.stdout);
}

/// A passthrough still counts its rustup toolchain as used (the tidy pass
/// uninstalls a mmrc-installed toolchain no request used): one run with
/// `MMRC_DISABLE` under rustup's `RUSTUP_TOOLCHAIN`, and clippy's driver from a rustup
/// toolchain as the workspace wrapper.
#[test]
fn passthroughs_count_their_toolchain_as_used() {
    use mmrc::daemon::janitor::{TOOLCHAIN_USES, ToolchainUses};
    let h = Harness::default();
    let t = h.target("t");
    let home = h.tmp.path().join("rustup");
    let bin = home.join("toolchains/1.96.0-x86_64-unknown-linux-gnu/bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(home.join("settings.toml"), "").unwrap();
    std::fs::write(bin.join("clippy-driver"), "").unwrap();
    let mut disabled = unit(&h, &t);
    disabled.env.push(("MMRC_DISABLE".into(), "1".into()));
    disabled
        .env
        .push(("RUSTUP_TOOLCHAIN".into(), "1.97.0".into()));
    let mut clippy = unit(&h, &t);
    let rustc = clippy.tools.pop().unwrap();
    clippy.tools = vec![s(&bin.join("clippy-driver"))];
    clippy.args.insert(0, rustc);
    for req in [disabled, clippy] {
        let mut c = h.connect(req);
        assert_eq!(c.recv_decision(), c.run_local(false));
    }
    assert_eq!(h.stat("passthrough"), 2);
    h.state.janitor.save_at_exit();
    let used = ToolchainUses::open(&h.state.paths.dir.join(TOOLCHAIN_USES)).last();
    for name in ["1.97.0", "1.96.0-x86_64-unknown-linux-gnu"] {
        assert!(used.contains_key(name), "{name} not counted: {used:?}");
    }
}
