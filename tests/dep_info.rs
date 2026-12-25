//! Target dirs and checkouts whose paths need escaping in rustc's dep-info: cached
//! and shared like any other, with every `.d` mmrc writes byte-equal to the one rustc would
//! write there.
//!
//! The first two run real `cargo` on copies of `tests/fixtures/ws` (see `tests/e2e.rs`). The
//! follower test drives an in-process daemon with the real `rustc` (`tests/daemon_flow.rs`):
//! a follower that has committed to the leader's rmeta while the leader's compile goes
//! unstored can't be produced on demand through cargo.

use crate::common;

use common::harness::*;
use common::inproc;
use mmrc::protocol::ServerMsg;
use std::path::Path;

/// `cargo build -p app` in `ws` with target dir `t`, then a no-op rebuild: cargo must find
/// every unit fresh (it reads the `.d` files mmrc wrote), so the daemon sees no request.
fn build_then_fresh(d: &Daemon, ws: &Path, t: &Path) {
    ok(&mut cargo(ws, t, &d.dir, &["build", "-p", "app"]), "build");
    let before = d.stats();
    ok(
        &mut cargo(ws, t, &d.dir, &["build", "-p", "app"]),
        "rebuild",
    );
    let after = d.stats();
    assert_eq!(
        delta(&after, &before, "requests"),
        0,
        "rebuild was not fresh: {before} -> {after}"
    );
}

#[test]
fn target_dir_with_space_is_cached() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let ws = w.checkout("ws");
    let (a, b) = (w.root.join("my target"), w.root.join("my target 2"));
    build_then_fresh(&d, &ws, &a);
    let before = d.stats();
    assert_eq!(n(&before, "local_cached"), APP_UNITS, "{before}");
    build_then_fresh(&d, &ws, &b);
    let after = d.stats();
    assert_eq!(compiled_delta(&after, &before), 0, "{before} -> {after}");
    assert_eq!(delta(&after, &before, "hits"), APP_UNITS, "{after}");
    assert_eq!(n(&after, "passthrough"), 0, "{after}");
    assert_eq!(run_bin(&a, "app"), APP_OUTPUT_V1);
    assert_eq!(run_bin(&b, "app"), APP_OUTPUT_V1);
}

#[test]
fn checkouts_with_spaces_share() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let (a, b) = (w.checkout("a b"), w.checkout("c d"));
    // Each checkout's target dir inside it: both roots need escaping.
    let (ta, tb) = (a.join("tar get"), b.join("tar get"));
    build_then_fresh(&d, &a, &ta);
    let before = d.stats();
    assert_eq!(compiled(&before), APP_UNITS, "{before}");
    build_then_fresh(&d, &b, &tb);
    let after = d.stats();
    assert_eq!(compiled_delta(&after, &before), 0, "{before} -> {after}");
    assert_eq!(n(&after, "passthrough"), 0, "{after}");
    assert_eq!(run_bin(&ta, "app"), APP_OUTPUT_V1);
    assert_eq!(run_bin(&tb, "app"), APP_OUTPUT_V1);
}

/// A follower committed to the leader's rmeta, whose leader then goes unstored (a racy edit),
/// copies the leader's outputs: its `.d` is rewritten structurally into its own target dir.
#[test]
fn follower_copy_rewrites_structured_dep_info() {
    let h = inproc::Harness::default();
    let (ta, tb) = (h.target("t A"), h.target("t B"));
    let ra = inproc::unit(&h, &ta);
    let rb = inproc::unit(&h, &tb);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let mut c2 = h.connect(rb.clone());
    assert_eq!(c2.recv_decision(), ServerMsg::Follow);
    let compiled = inproc::compile(&ra);
    let cut = compiled.after_rmeta();
    compiled.send_lines(&mut c1, 0..cut);
    loop {
        match c2.recv() {
            ServerMsg::Heartbeat => continue,
            ServerMsg::Stderr(_) => break, // committed: got its rmeta
            m => panic!("expected the rmeta artifact line, got {m:?}"),
        }
    }
    // An input edited after the leader started: its compile is not stored.
    std::fs::write(inproc::out_dir(&ta).join("gen.rs"), inproc::GEN_RS).unwrap();
    compiled.finish(&mut c1, cut);
    let r = c2.relay();
    assert_eq!(r.end, Some(ServerMsg::Done { code: 0 }));
    assert_eq!(h.stat("racy_skips"), 1);
    assert_eq!(h.stat("follower_reruns"), 0);
    let copied = std::fs::read(inproc::dep_info(&tb)).unwrap();

    // What rustc itself writes in the follower's target dir.
    let own = inproc::compile(&rb);
    assert_eq!(own.code, 0);
    let rustc = std::fs::read(inproc::dep_info(&tb)).unwrap();
    assert_eq!(
        String::from_utf8_lossy(&copied),
        String::from_utf8_lossy(&rustc)
    );
    assert_eq!(copied, rustc);
    let text = String::from_utf8(rustc).unwrap();
    let out = inproc::out_dir(&tb);
    let dep = format!("{}/gen.rs", inproc::s(&out)).replace(' ', "\\ ");
    assert!(text.contains(&format!(" {dep}\n")), "{text}");
    // rustc escapes the backslashes in an env-dep value.
    let env = format!(
        "\n# env-dep:OUT_DIR={}\n",
        inproc::s(&out).replace('\\', "\\\\")
    );
    assert!(text.contains(&env), "{text}");
}
