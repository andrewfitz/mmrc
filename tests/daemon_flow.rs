//! Daemon request handling: a real daemon (in-process, on a temp socket) driven by scripted fake
//! wrappers over `UnixStream`, compiling tiny crates with the real `rustc` from PATH. The fake
//! leader runs rustc itself, exactly as the wrapper would, and streams its output as frames.
//!
//! Target dirs are shaped like cargo 1.100's: `<t>/.rustc_info.json` and per-unit out dirs at
//! `<t>/debug/build/<pkg>/<16hex>/out`.

use mmrc::daemon::hooks::HookPoint;
use mmrc::depinfo::DepInfo;
use mmrc::key::{SRC_PLACEHOLDER, TARGET_PLACEHOLDER};
use mmrc::protocol::{ClientMsg, Request, ServerMsg, is_artifact_line, read_frame, write_frame};
use mmrc::store::OutputRef;
use mmrc::sys::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};

use crate::common;

use common::inproc::*;

#[test]
fn second_identical_request_hits() {
    let h = Harness::default();
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    let compiled = lead(&mut c1, &ra);
    assert_eq!(compiled.code, 0);
    drop(c1);

    let mut c2 = h.connect(unit(&h, &tb));
    assert_eq!(c2.recv_decision(), ServerMsg::Hit);
    let r = c2.relay();
    assert_eq!(r.end, Some(ServerMsg::Done { code: 0 }));
    assert_eq!(
        std::fs::read(rlib(&tb)).unwrap(),
        std::fs::read(rlib(&ta)).unwrap()
    );
    assert_eq!(
        std::fs::read(rmeta(&tb)).unwrap(),
        std::fs::read(rmeta(&ta)).unwrap()
    );
    // The warning is replayed once; artifact lines and the .d name this target dir.
    assert_eq!(
        count(&r.stderr, "unused_helper"),
        count(&compiled.stderr(), "unused_helper")
    );
    assert!(count(&r.stderr, "unused_helper") > 0);
    let arts = artifacts(&r.stderr);
    assert!(arts.contains(&(rmeta(&tb), "metadata".into())), "{arts:?}");
    assert!(arts.iter().all(|(p, _)| p.starts_with(&tb)), "{arts:?}");
    let d = std::fs::read_to_string(dep_info(&tb)).unwrap();
    assert!(d.contains(&format!("{}/gen.rs", s(&out_dir(&tb)))), "{d}");
    assert!(!d.contains(&s(&ta)), "{d}");
    assert!(!d.contains(TARGET_PLACEHOLDER), "{d}");
    assert_eq!(h.stat("hits"), 1);
    assert_eq!(h.stat("local_cached"), 1);
    assert!(
        h.stat("cpu_ms_saved") > 0,
        "a hit saves the original compile time"
    );
}

/// The farm's details list each request for a few seconds after it ended, with its outcome
/// and how long it took, oldest first: the compile, then the hit. The hit saved what the
/// compile's rustc took less its own time (never more than the whole request), counted
/// today and in the lifetime total too.
#[test]
fn ended_requests_show_their_outcome() {
    use mmrc::farm::JobEnd;
    let h = Harness::default();
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    let began = Instant::now();
    assert_eq!(lead(&mut c1, &ra).code, 0);
    let wall = began.elapsed();
    drop(c1);
    let mut c2 = h.connect(unit(&h, &tb));
    assert_eq!(c2.recv_decision(), ServerMsg::Hit);
    assert_eq!(c2.relay().end, Some(ServerMsg::Done { code: 0 }));
    drop(c2);
    let deadline = Instant::now() + Duration::from_secs(10);
    let jobs = loop {
        let jobs = h.state.farm.details(&h.state).jobs;
        if jobs.iter().filter(|j| j.ended.is_some()).count() == 2 || Instant::now() > deadline {
            break jobs;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let ends: Vec<(String, Option<JobEnd>)> = jobs
        .iter()
        .map(|j| (j.state.clone(), j.ended.as_ref().map(|e| e.end.clone())))
        .collect();
    assert_eq!(
        ends,
        [
            ("done".to_string(), Some(JobEnd::Done)),
            ("cache hit".to_string(), Some(JobEnd::Hit)),
        ],
        "{jobs:?}"
    );
    assert!(
        jobs.iter().all(|j| j.krate == "foo" && !j.cancellable),
        "{jobs:?}"
    );
    assert!(jobs[0].elapsed_ms > 0, "{jobs:?}");
    let saved = h.stat("cpu_ms_saved");
    assert!(
        saved > 0 && u128::from(saved) <= wall.as_millis(),
        "{saved} vs {wall:?}"
    );
    let f = h.state.saved.figures();
    assert_eq!((f.today_ms, f.total_ms), (saved, saved), "{f:?}");
    assert!(f.since > 0, "{f:?}");
}

#[test]
fn concurrent_identical_request_follows() {
    let h = Harness::default();
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    // Client 2 arrives while client 1 is mid-compile.
    let mut c2 = h.connect(unit(&h, &tb));
    assert_eq!(c2.recv_decision(), ServerMsg::Follow);
    let compiled = compile(&ra);
    compiled.finish(&mut c1, 0);
    let r = c2.relay();
    assert_eq!(r.end, Some(ServerMsg::Done { code: 0 }));
    assert_eq!(
        std::fs::read(rlib(&tb)).unwrap(),
        std::fs::read(rlib(&ta)).unwrap()
    );
    assert_eq!(
        count(&r.stderr, "unused_helper"),
        count(&compiled.stderr(), "unused_helper")
    );
    let arts = artifacts(&r.stderr);
    assert!(arts.contains(&(rmeta(&tb), "metadata".into())), "{arts:?}");
    assert!(arts.iter().all(|(p, _)| p.starts_with(&tb)), "{arts:?}");
    assert_eq!(h.stat("follows"), 1);
    assert_eq!(h.stat("follower_reruns"), 0);
}

/// A follower verifies the leader's `.d` against its own view when the rmeta notification
/// arrives and, on a match, gets its rmeta (cloned) and the artifact line before the leader ends.
#[test]
fn follower_verified_at_rmeta_gets_rmeta_before_leader_exits() {
    let h = Harness::default();
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let mut c2 = h.connect(unit(&h, &tb));
    assert_eq!(c2.recv_decision(), ServerMsg::Follow);
    let compiled = compile(&ra);
    let cut = compiled.after_rmeta();
    compiled.send_lines(&mut c1, 0..cut);
    // Before the leader exits, the follower receives exactly its own rmeta notification.
    let line = loop {
        match c2.recv() {
            ServerMsg::Heartbeat => continue,
            ServerMsg::Stderr(b) => break b,
            m => panic!("expected the rmeta artifact line, got {m:?}"),
        }
    };
    assert_eq!(
        is_artifact_line(&line),
        Some((rmeta(&tb), "metadata".to_string()))
    );
    assert_eq!(
        std::fs::read(rmeta(&tb)).unwrap(),
        std::fs::read(rmeta(&ta)).unwrap()
    );
    let rmeta_ino = mmrc::sys::fs::file_id(&rmeta(&tb)).unwrap();
    compiled.finish(&mut c1, cut);
    let r = c2.relay();
    assert_eq!(r.end, Some(ServerMsg::Done { code: 0 }));
    // The rmeta dependents may already be reading is not replaced (that would also make their
    // externs look racily changed).
    assert_eq!(mmrc::sys::fs::file_id(&rmeta(&tb)).unwrap(), rmeta_ino);
    // The rmeta line is not repeated; everything else arrives once.
    assert_eq!(count(&r.stderr, "\"emit\":\"metadata\""), 0);
    assert_eq!(
        count(&r.stderr, "unused_helper"),
        count(&compiled.stderr(), "unused_helper")
    );
    assert!(rlib(&tb).is_file());
}

/// A compile with several front-end threads can't be done over for the same metadata: a
/// follower gets its rmeta only with the rest, when the leader is done.
#[test]
fn a_threaded_leaders_rmeta_waits_for_its_end() {
    let h = Harness::default();
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let mut c2 = h.connect(unit(&h, &tb));
    assert_eq!(c2.recv_decision(), ServerMsg::Follow);
    c1.send(&ClientMsg::Started {
        pid: std::process::id(),
        threaded: true,
    });
    let compiled = compile(&ra);
    let cut = compiled.after_rmeta();
    compiled.send_lines(&mut c1, 0..cut);
    let until = Instant::now() + Duration::from_millis(500);
    while Instant::now() < until {
        assert!(!rmeta(&tb).exists(), "given before the leader ended");
        std::thread::sleep(Duration::from_millis(20));
    }
    compiled.finish(&mut c1, cut);
    let r = c2.relay();
    assert_eq!(r.end, Some(ServerMsg::Done { code: 0 }));
    assert_eq!(count(&r.stderr, "\"emit\":\"metadata\""), 1);
    assert_eq!(
        std::fs::read(rmeta(&tb)).unwrap(),
        std::fs::read(rmeta(&ta)).unwrap()
    );
    assert!(rlib(&tb).is_file());
}

/// A follower whose view differs (an `option_env!` variable the leader didn't have) leads its
/// own compile from rmeta time, before anything was forwarded.
#[test]
fn follower_mismatch_at_rmeta_leads_its_own() {
    let h = Harness::default();
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let mut env_b = env_for(&tb);
    env_b.push(("RF_TEST_FLAG".into(), "set".into()));
    let mut c2 = h.connect(request(&h.ws, lib_args(&tb, "foo"), env_b));
    assert_eq!(c2.recv_decision(), ServerMsg::Follow);
    let compiled = compile(&ra);
    let cut = compiled.after_rmeta();
    compiled.send_lines(&mut c1, 0..cut);
    let r = c2.relay();
    assert_eq!(r.end, Some(c2.run_local(true)));
    assert!(r.stderr.is_empty() && r.stdout.is_empty(), "{r:?}");
    assert!(!rmeta(&tb).exists());
    assert_eq!(h.stat("follower_rekeys"), 1);
    assert_eq!(h.stat("follower_reruns"), 0);
    compiled.finish(&mut c1, cut);
}

/// A source changes while a leader compiles for five followers: one of them compiles the new
/// source, the others and the next to ask get its stored result.
fn edit_mid_compile_compiles_once_more(edit: impl Fn(&Harness, &[PathBuf])) {
    let h = Harness::default();
    let targets = ["tA", "tB", "tC", "tD", "tE", "tF", "tG"].map(|t| h.target(t));
    let ra = unit(&h, &targets[0]);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let followers: Vec<(Request, Client)> = (targets[1..6].iter())
        .map(|t| {
            let r = unit(&h, t);
            let mut c = h.connect(r.clone());
            assert_eq!(c.recv_decision(), ServerMsg::Follow);
            (r, c)
        })
        .collect();
    let compiled = compile(&ra);
    std::thread::sleep(Duration::from_millis(20));
    edit(&h, &targets);
    compiled.finish(&mut c1, 0);
    let compiles: usize = std::thread::scope(|s| {
        let runs: Vec<_> = followers
            .into_iter()
            .map(|(r, mut c)| {
                s.spawn(move || match c.relay().end {
                    Some(ServerMsg::Done { code: 0 }) => 0,
                    Some(ServerMsg::RunLocal { cache, .. }) => {
                        let compiled = compile(&r);
                        assert_eq!(compiled.code, 0);
                        if cache {
                            compiled.finish(&mut c, 0);
                        }
                        1
                    }
                    end => panic!("{end:?}"),
                })
            })
            .collect();
        runs.into_iter().map(|t| t.join().unwrap()).sum()
    });
    assert_eq!(compiles, 1, "followers that ran rustc");
    assert_eq!(h.stat("follower_reruns"), 0);
    let mut last = h.connect(unit(&h, &targets[6]));
    assert_eq!(last.recv_decision(), ServerMsg::Hit);
    assert_eq!(last.relay().end, Some(ServerMsg::Done { code: 0 }));
    let new = std::fs::read(rlib(&targets[1])).unwrap();
    assert_ne!(new, std::fs::read(rlib(&targets[0])).unwrap());
    for t in &targets[2..] {
        assert_eq!(std::fs::read(rlib(t)).unwrap(), new, "{t:?}");
    }
}

#[test]
fn crate_root_edited_mid_compile_is_compiled_once_more() {
    edit_mid_compile_compiles_once_more(|h, _| {
        let new = format!("{LIB_RS}pub fn added() -> u32 {{ 7 }}\n");
        std::fs::write(h.ws.join("src/lib.rs"), new).unwrap();
    });
}

/// Another source than the crate root: the flights before and after the edit have one key.
#[test]
fn other_source_edited_mid_compile_is_compiled_once_more() {
    edit_mid_compile_compiles_once_more(|_, targets| {
        for t in targets {
            std::fs::write(out_dir(t).join("gen.rs"), "pub const GEN: u32 = 99;\n").unwrap();
        }
    });
}

/// A source edited in every compile it follows doesn't keep a follower waiting: after a few
/// it runs rustc itself.
#[test]
fn follower_of_an_ever_edited_source_runs_itself() {
    let h = Harness::default();
    let edit = |n: u32| {
        std::thread::sleep(Duration::from_millis(20));
        let new = format!("{LIB_RS}pub fn added() -> u32 {{ {n} }}\n");
        std::fs::write(h.ws.join("src/lib.rs"), new).unwrap();
    };
    let mut ra = unit(&h, &h.target("t0"));
    let mut leader = h.connect(ra.clone());
    assert_eq!(leader.recv_decision(), leader.run_local(true));
    let mut c = h.connect(unit(&h, &h.target("tF")));
    assert_eq!(c.recv_decision(), ServerMsg::Follow);
    for n in 1..=3 {
        let compiled = compile(&ra);
        edit(n);
        // The next leader, of the source as it is now.
        let rb = unit(&h, &h.target(&format!("t{n}")));
        let mut next = h.connect(rb.clone());
        assert_eq!(next.recv_decision(), next.run_local(true));
        compiled.finish(&mut leader, 0);
        loop {
            match c.recv() {
                ServerMsg::Heartbeat => {}
                ServerMsg::Follow => break,
                m => panic!("edit {n}: {m:?}"),
            }
        }
        (ra, leader) = (rb, next);
    }
    let compiled = compile(&ra);
    edit(4);
    compiled.finish(&mut leader, 0);
    assert_eq!(c.relay().end, Some(c.run_local(false)));
    assert_eq!(h.stat("follower_rekeys"), 3);
    assert_eq!(h.stat("follower_reruns"), 1);
}

/// A leader whose wrapper goes away leaves its follower to lead the unit's next
/// flight, which a third identical request follows.
#[test]
fn leader_disconnect_reelects_follower() {
    let h = Harness::default();
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let mut c1 = h.connect(unit(&h, &ta));
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let rb = unit(&h, &tb);
    let mut c2 = h.connect(rb.clone());
    assert_eq!(c2.recv_decision(), ServerMsg::Follow);
    drop(c1);
    let r = c2.relay();
    assert_eq!(r.end, Some(c2.run_local(true)), "re-elected leader");
    assert!(r.stderr.is_empty());
    assert_eq!(h.stat("reelections"), 1);
    // A third identical request is not stuck behind the dead flight: it follows the new one.
    let mut c3 = h.connect(unit(&h, &ta));
    assert_eq!(c3.recv_decision(), ServerMsg::Follow);
    let compiled = compile(&rb);
    compiled.finish(&mut c2, 0);
    let r = c3.relay();
    assert_eq!(r.end, Some(ServerMsg::Done { code: 0 }));
    assert!(rlib(&ta).is_file());
    assert_eq!(h.stat("follower_reruns"), 0);
    assert_eq!(h.stat("local_cached"), 2);
}

/// Each waiting build gets the error exactly once and the same exit code.
#[test]
fn failed_compile_followers_get_same_code_once() {
    let h = Harness::default();
    std::fs::write(h.ws.join("src/lib.rs"), BROKEN_RS).unwrap();
    let (ta, tb, tc) = (h.target("tA"), h.target("tB"), h.target("tC"));
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let mut c2 = h.connect(unit(&h, &tb));
    assert_eq!(c2.recv_decision(), ServerMsg::Follow);
    let mut c3 = h.connect(unit(&h, &tc));
    assert_eq!(c3.recv_decision(), ServerMsg::Follow);
    let compiled = lead_after_decision(&mut c1, &ra);
    assert_ne!(compiled.code, 0);
    let leader_err = compiled.stderr();
    assert!(count(&leader_err, "E0308") > 0);
    for c in [&mut c2, &mut c3] {
        let r = c.relay();
        assert_eq!(
            r.end,
            Some(ServerMsg::Done {
                code: compiled.code
            })
        );
        assert_eq!(count(&r.stderr, "E0308"), count(&leader_err, "E0308"));
        assert_eq!(
            count(&r.stderr, "\"$message_type\":\"diagnostic\""),
            count(&leader_err, "\"$message_type\":\"diagnostic\"")
        );
    }
    assert_eq!(h.stat("follower_reruns"), 0);
    // Failures are never cached.
    let mut c4 = h.connect(unit(&h, &tb));
    assert_eq!(c4.recv_decision(), c4.run_local(true));
}

/// Racy edit during the compile: rustc read the old `gen.rs`; it is changed
/// before ingest. Storing would file old outputs under the new content's key.
fn racy_edit_not_stored(backdate_mtime: bool) {
    let h = Harness::default();
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let compiled = compile(&ra);
    assert_eq!(compiled.code, 0);
    std::thread::sleep(Duration::from_millis(20));
    for t in [&ta, &tb] {
        let g = out_dir(t).join("gen.rs");
        std::fs::write(&g, "pub const GEN: u32 = 99;\n").unwrap();
        if backdate_mtime {
            // mtime says "an hour ago"; only ctime shows the change.
            let old = SystemTime::now() - Duration::from_secs(3600);
            std::fs::File::options()
                .write(true)
                .open(&g)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
    }
    compiled.finish(&mut c1, 0);
    assert_eq!(h.stat("racy_skips"), 1);
    let mut c2 = h.connect(unit(&h, &tb));
    assert_eq!(c2.recv_decision(), c2.run_local(true));
}

#[test]
fn racy_source_edit_not_stored() {
    racy_edit_not_stored(false);
}

/// The racy check uses ctime, which an editor (or `touch -m`) cannot set back.
#[test]
fn racy_edit_with_backdated_mtime_not_stored() {
    racy_edit_not_stored(true);
}

/// A waiting wrapper (queued or following) hears from the daemon at least every interval.
#[test]
fn heartbeats_while_queued_and_following() {
    let beat = Duration::from_millis(200);
    let h = Harness::start(cfg(1), |o| o.heartbeat = beat);
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    // A different unit waits for the only slot.
    let mut q = h.connect(request(&h.ws, lib_args(&tb, "bar"), env_for(&tb)));
    assert_eq!(q.recv_decision_or_queued(), ServerMsg::Queued);
    let mut f = h.connect(unit(&h, &tb));
    assert_eq!(f.recv_decision(), ServerMsg::Follow);
    for c in [&mut q, &mut f] {
        let mut last = Instant::now();
        for _ in 0..3 {
            assert_eq!(c.recv(), ServerMsg::Heartbeat);
            let gap = last.elapsed();
            // Generous bound for a loaded machine; the point is "periodic", not "precise".
            assert!(gap < beat * 15, "heartbeat gap {gap:?}");
            last = Instant::now();
        }
    }
    let _ = lead_after_decision(&mut c1, &ra);
    assert_eq!(q.recv_decision(), q.run_local(true));
    assert_eq!(f.relay().end, Some(ServerMsg::Done { code: 0 }));
}

impl Client {
    fn recv_decision_or_queued(&mut self) -> ServerMsg {
        loop {
            match self.recv() {
                ServerMsg::Heartbeat => continue,
                m => return m,
            }
        }
    }
}

fn lead_after_decision(c: &mut Client, req: &Request) -> Compiled {
    let out = compile(req);
    out.finish(c, 0);
    out
}

/// Manifests are stored absolute (rustc writes workspace paths relative to the cwd)
/// with the target dir as the placeholder.
#[test]
fn stored_manifests_are_absolute_and_normalized() {
    let h = Harness::default();
    let ta = h.target("tA");
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    lead(&mut c1, &ra);
    let root = h.state.stores.store_root(Some(&ta));
    let mut lists: Vec<Vec<DepInfo>> = vec![];
    for shard in std::fs::read_dir(root.join("manifests")).unwrap() {
        for f in std::fs::read_dir(shard.unwrap().path()).unwrap() {
            let bytes = std::fs::read(f.unwrap().path()).unwrap();
            // A format byte, then postcard.
            lists.push(postcard::from_bytes(&bytes[1..]).unwrap());
        }
    }
    assert_eq!(lists.len(), 1);
    let m = &lists[0][0];
    // The checkout is normalized too.
    assert!(
        m.files
            .contains(&PathBuf::from(format!("{SRC_PLACEHOLDER}/src/lib.rs"))),
        "{m:?}"
    );
    let gen_rs = format!("{TARGET_PLACEHOLDER}/debug/build/foo/{OUT_HASH}/out/gen.rs");
    assert!(m.files.contains(&PathBuf::from(&gen_rs)), "{m:?}");
    for f in &m.files {
        assert!(
            f.is_absolute() || f.starts_with(TARGET_PLACEHOLDER) || f.starts_with(SRC_PLACEHOLDER),
            "relative manifest path {f:?}"
        );
        assert!(!f.starts_with(&ta) && !f.starts_with(&h.ws), "{f:?}");
    }
    let out_dir_env = m.env.iter().find(|(k, _)| k == "OUT_DIR").unwrap();
    assert_eq!(
        out_dir_env.1.as_deref().map(Path::new),
        Some(Path::new(&format!(
            "{TARGET_PLACEHOLDER}/debug/build/foo/{OUT_HASH}/out"
        )))
    );
}

/// Targets on the default store's device share the default store, opened once (at startup,
/// in the background: its first eviction pass runs then).
#[test]
fn same_device_targets_share_default_store() {
    let h = Harness::default();
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    lead(&mut c1, &ra);
    let mut c2 = h.connect(unit(&h, &tb));
    assert_eq!(c2.recv_decision(), ServerMsg::Hit);
    let roots: Vec<PathBuf> = h
        .state
        .stores
        .open_stores()
        .iter()
        .map(|s| s.root().to_path_buf())
        .collect();
    assert_eq!(roots, vec![h.state.opts.store_root.clone()]);
    assert_eq!(
        h.state.stores.store_root(Some(&tb)),
        h.state.opts.store_root
    );
    assert_eq!(h.state.stores.store_root(None), h.state.opts.store_root);
}

/// A store that cannot be opened is a miss; the compile runs uncached and is counted.
#[test]
fn unopenable_store_runs_uncached() {
    let mut blocker = PathBuf::new();
    let h = Harness::start(cfg(4), |o| {
        blocker = o.store_root.with_file_name("blocker");
        std::fs::write(&blocker, b"a file, not a dir").unwrap();
        o.store_root = blocker.join("store");
    });
    let ta = h.target("tA");
    let mut c1 = h.connect(unit(&h, &ta));
    assert_eq!(c1.recv_decision(), c1.run_local(false));
    assert_eq!(h.stat("store_errors"), 1);
    assert_eq!(h.stat("local_uncached"), 1);
}

#[test]
fn incremental_and_local_only_run_uncached() {
    let mut c = cfg(4);
    c.local_only = vec!["foo".into()];
    let h = Harness::start(c, |_| {});
    let ta = h.target("tA");
    let mut c1 = h.connect(unit(&h, &ta));
    assert_eq!(c1.recv_decision(), c1.run_local(false));
    let mut args = lib_args(&ta, "bar");
    args.push("-C".into());
    args.push(format!("incremental={}", s(&ta.join("debug/incremental"))));
    let mut c2 = h.connect(request(&h.ws, args, env_for(&ta)));
    assert_eq!(c2.recv_decision(), c2.run_local(false));
    assert_eq!(h.stat("passthrough"), 2);
}

/// A wrapper of another protocol is told so by the hello, falls back to plain rustc, and the
/// daemon counts it. Builds are only informational.
#[test]
fn hello_mismatch_falls_back_and_counts() {
    use mmrc::protocol::{Channel, Hello, HelloReply, read_hello_reply, write_hello};
    let h = Harness::default();
    let mut s = UnixStream::connect(&h.state.paths.socket).unwrap();
    s.set_read_timeout(Some(PATIENCE)).unwrap();
    let theirs = Hello {
        channel: Channel::Local,
        protocol: mmrc::protocol::PROTOCOL_VERSION + 1,
        build: "other-build".into(),
        wire: 0,
        time: 0,
    };
    write_hello(&mut s, &theirs).unwrap();
    assert_eq!(
        read_hello_reply(&mut s, Channel::Local).unwrap(),
        HelloReply::Mismatch(Hello::ours(Channel::Local))
    );
    // Closed: no frame is read.
    assert!(read_frame::<_, ServerMsg>(&mut s).is_err());
    assert_eq!(h.stat("version_mismatch"), 1);
    assert_eq!(h.stat("requests"), 0);

    // Another build of the same protocol and wire is accepted.
    let mut s = UnixStream::connect(&h.state.paths.socket).unwrap();
    s.set_read_timeout(Some(PATIENCE)).unwrap();
    let same = Hello {
        build: "other-build".into(),
        time: 1,
        ..Hello::ours(Channel::Local)
    };
    write_hello(&mut s, &same).unwrap();
    assert_eq!(
        read_hello_reply(&mut s, Channel::Local).unwrap(),
        HelloReply::Accept
    );
    assert_eq!(h.stat("version_mismatch"), 1);

    // The same protocol and another wire is refused.
    let mut s = UnixStream::connect(&h.state.paths.socket).unwrap();
    s.set_read_timeout(Some(PATIENCE)).unwrap();
    let rewired = Hello {
        build: "other-build".into(),
        wire: Hello::ours(Channel::Local).wire ^ 1,
        ..Hello::ours(Channel::Local)
    };
    write_hello(&mut s, &rewired).unwrap();
    assert_eq!(
        read_hello_reply(&mut s, Channel::Local).unwrap(),
        HelloReply::Mismatch(Hello::ours(Channel::Local))
    );
    // Closed once counted.
    assert!(read_frame::<_, ServerMsg>(&mut s).is_err());
    assert_eq!(h.stat("version_mismatch"), 2);
}

#[test]
fn control_status_and_stats() {
    let h = Harness::default();
    let v = h.status();
    assert_eq!(v.slots_total, 4);
    assert_eq!(v.slots_in_use, 0);
    assert!(v.flights.is_empty());
    let v = h.stats();
    assert_eq!(v.hits, 0);
    assert_eq!(h.state.stats.requests.load(Ordering::Relaxed), 0);
}

/// The remote side's hooks: `status` lists peers, `stats` has the remote counters, the daemon knows its
/// node id (its key's), and a peer hello on the local socket is no peer's: peers come through
/// the farm's listener only.
#[test]
fn status_peers_and_peer_hello_hooks() {
    use mmrc::remote::proto::{PeerHello, Purpose};
    let h = Harness::default();
    assert_eq!(h.status().peers, []);
    let stats = h.stats();
    assert_eq!(stats.remote_fallbacks, 0);
    assert_eq!(stats.fallback_reasons["silence"], 0);
    assert_eq!(h.state.node, h.state.membership.node());
    assert_eq!(
        h.state.node,
        mmrc::net::identity::node_of(&h.state.membership.key())
    );
    assert!(h.state.peer_link.last().is_none(), "computed on first use");

    let mut s = UnixStream::connect(&h.state.paths.socket).unwrap();
    s.set_read_timeout(Some(PATIENCE)).unwrap();
    use mmrc::protocol::{Channel, HelloReply, client_hello};
    assert_eq!(
        client_hello(&mut s, Channel::Peer).unwrap(),
        HelloReply::Accept
    );
    let hello = PeerHello {
        metered: false,
        vpn: Default::default(),
        direct: Default::default(),
        version: env!("CARGO_PKG_VERSION").into(),
        node: h.state.node,
        purpose: Purpose::Control,
        port: 0,
    };
    let _ = write_frame(&mut s, &ClientMsg::Peer(hello));
    assert!(
        read_frame::<_, mmrc::remote::proto::PeerReply>(&mut s).is_err(),
        "closed unanswered"
    );
}

const BIN: &str = env!("CARGO_BIN_EXE_mmrc");

/// The real wrapper binary compiling the unit in target dir `t` against the harness daemon.
fn wrapper(h: &Harness, t: &Path) -> Command {
    let mut args = lib_args(t, "foo");
    args.pop(); // the wrapper appends the target remap itself
    let mut c = Command::new(BIN);
    common::harness::scrub(&mut c);
    c.arg("rustc")
        .args(args)
        .current_dir(&h.ws)
        .env_remove("CARGO_MAKEFLAGS")
        .env_remove("MAKEFLAGS")
        .env_remove("MFLAGS")
        .env_remove("RF_TEST_FLAG")
        .env("OUT_DIR", out_dir(t))
        .env("MMRC_SOCKET", &h.state.paths.socket)
        .env("MMRC_DIR", &h.state.paths.dir)
        .env("MMRC_AUTOSTART", "0")
        .stdin(Stdio::null());
    c
}

/// The wrapper/daemon contract end to end: leader run, hit in another target dir, and two
/// concurrent wrappers on a changed input sharing one compile.
#[test]
fn real_wrapper_leads_hits_and_shares() {
    let h = Harness::default();
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let first = wrapper(&h, &ta).output().unwrap();
    assert!(first.status.success(), "{first:?}");
    assert_eq!(
        h.stat("local_cached"),
        1,
        "the first run compiles under the daemon"
    );

    let second = wrapper(&h, &tb).output().unwrap();
    assert!(second.status.success(), "{second:?}");
    assert_eq!(h.stat("hits"), 1);
    assert_eq!(
        std::fs::read(rlib(&tb)).unwrap(),
        std::fs::read(rlib(&ta)).unwrap()
    );
    // Artifact lines are JSON: a path's backslashes are escaped there.
    let json = |t: &Path| s(t).replace('\\', "\\\\");
    let expected = String::from_utf8(first.stderr)
        .unwrap()
        .replace(&json(&ta), &json(&tb))
        .replace(&s(&ta), &s(&tb));
    assert_eq!(String::from_utf8(second.stderr).unwrap(), expected);

    // A changed generated file: a miss, compiled once for both target dirs.
    let (tc, td) = (h.target("tC"), h.target("tD"));
    for t in [&tc, &td] {
        std::fs::write(out_dir(t).join("gen.rs"), "pub const GEN: u32 = 7;\n").unwrap();
    }
    let c = wrapper(&h, &tc).spawn().unwrap();
    let d = wrapper(&h, &td).spawn().unwrap();
    assert!(c.wait_with_output().unwrap().status.success());
    assert!(d.wait_with_output().unwrap().status.success());
    assert_eq!(h.stat("local_cached"), 2);
    assert_eq!(h.stat("hits") + h.stat("follows"), 2);
    assert_eq!(h.stat("follower_reruns"), 0);
    assert_eq!(
        std::fs::read(rlib(&tc)).unwrap(),
        std::fs::read(rlib(&td)).unwrap()
    );
    assert_ne!(
        std::fs::read(rlib(&tc)).unwrap(),
        std::fs::read(rlib(&ta)).unwrap()
    );
}

/// An input edited after the leader started (rustc read v1, the leader's key would
/// be computed from v2) must not commit a follower whose view is v2.
#[test]
fn follower_not_committed_when_source_edited_after_leader_start() {
    let h = Harness::default();
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let compiled = compile(&ra); // reads gen.rs v1
    for t in [&ta, &tb] {
        std::fs::write(out_dir(t).join("gen.rs"), "pub const GEN: u32 = 2;\n").unwrap();
    }
    let mut c2 = h.connect(unit(&h, &tb));
    assert_eq!(c2.recv_decision(), ServerMsg::Follow);
    let cut = compiled.after_rmeta();
    compiled.send_lines(&mut c1, 0..cut);
    let r = c2.relay();
    assert_eq!(r.end, Some(c2.run_local(true)));
    assert!(r.stderr.is_empty(), "nothing forwarded: {r:?}");
    assert!(!rmeta(&tb).exists());
    compiled.finish(&mut c1, cut);
    assert_eq!(h.stat("racy_skips"), 1);
}

/// A follower committed to the leader's rmeta whose leader then racy-skips gets
/// the leader's own outputs (consistent with that rmeta), not a rerun.
#[test]
fn committed_follower_gets_leader_outputs_when_leader_racy_skips() {
    let h = Harness::default();
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let mut c2 = h.connect(unit(&h, &tb));
    assert_eq!(c2.recv_decision(), ServerMsg::Follow);
    let compiled = compile(&ra);
    let cut = compiled.after_rmeta();
    compiled.send_lines(&mut c1, 0..cut);
    loop {
        match c2.recv() {
            ServerMsg::Heartbeat => continue,
            ServerMsg::Stderr(_) => break, // committed: got its rmeta
            m => panic!("expected the rmeta artifact line, got {m:?}"),
        }
    }
    let rmeta_ino = mmrc::sys::fs::file_id(&rmeta(&tb)).unwrap();
    for t in [&ta, &tb] {
        std::fs::write(out_dir(t).join("gen.rs"), "pub const GEN: u32 = 2;\n").unwrap();
    }
    compiled.finish(&mut c1, cut);
    let r = c2.relay();
    assert_eq!(r.end, Some(ServerMsg::Done { code: 0 }));
    assert_eq!(h.stat("racy_skips"), 1);
    assert_eq!(h.stat("follower_reruns"), 0);
    assert_eq!(
        std::fs::read(rlib(&tb)).unwrap(),
        std::fs::read(rlib(&ta)).unwrap()
    );
    assert_eq!(mmrc::sys::fs::file_id(&rmeta(&tb)).unwrap(), rmeta_ino);
    let d = std::fs::read_to_string(dep_info(&tb)).unwrap();
    assert!(d.contains(&format!("{}/gen.rs", s(&out_dir(&tb)))), "{d}");
    assert!(!d.contains(&s(&ta)), "{d}");
}

/// A leader killed by a signal (wrapper reports 128+n) is not a shared failure.
#[test]
fn signal_killed_leader_is_abandoned_not_shared() {
    let h = Harness::default();
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let mut c2 = h.connect(unit(&h, &tb));
    assert_eq!(c2.recv_decision(), ServerMsg::Follow);
    let compiled = compile(&ra);
    let cut = compiled.after_rmeta();
    compiled.send_lines(&mut c1, 0..cut);
    c1.send(&ClientMsg::Exit {
        code: 128 + 9,
        max_rss: 0,
    });
    assert_eq!(c1.recv_decision(), ServerMsg::IngestAck);
    // Abandoned, so its follower is re-elected leader (not a rerun). It was given the
    // rmeta already: that artifact line was relayed once.
    let r = c2.relay();
    assert_eq!(r.end, Some(c2.run_local(true)));
    assert_eq!(count(&r.stderr, "\"emit\":\"metadata\""), 1, "{r:?}");
    assert_eq!(h.stat("follower_reruns"), 0);
    assert_eq!(h.stat("reelections"), 1);
}

/// A unit whose rustc crashes every time (an ICE: exit 101) is not compiled
/// one follower at a time, the last of N waiting about N compiles: one follower is re-elected
/// (the crash may have been that process alone); when its rustc crashes the same way, the
/// others rerun at once instead of leading one after another.
#[test]
fn crashing_compile_is_not_led_one_follower_at_a_time() {
    let h = Harness::default();
    let (ta, tb, tc) = (h.target("tA"), h.target("tB"), h.target("tC"));
    let mut c1 = h.connect(unit(&h, &ta));
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let mut followers = Vec::new();
    for t in [&tb, &tc] {
        let mut c = h.connect(unit(&h, t));
        assert_eq!(c.recv_decision(), ServerMsg::Follow);
        followers.push(c);
    }
    let crash = |c: &mut Client| {
        c.send(&ClientMsg::Exit {
            code: 101,
            max_rss: 0,
        });
        assert_eq!(c.recv_decision(), ServerMsg::IngestAck);
    };
    crash(&mut c1);
    let (tx, rx) = std::sync::mpsc::channel();
    for mut c in followers {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let r = c.relay();
            tx.send((c, r)).unwrap();
        });
    }
    let (mut leader, r) = rx.recv_timeout(PATIENCE).unwrap();
    assert_eq!(r.end, Some(leader.run_local(true)), "re-elected leader");
    // The other follows the re-elected leader's flight before that one crashes too.
    let deadline = Instant::now() + PATIENCE;
    while !h.state.flights.list().iter().any(|(_, n)| *n > 0) {
        assert!(Instant::now() < deadline, "the other never followed");
        std::thread::sleep(Duration::from_millis(5));
    }
    crash(&mut leader);
    let (other, r) = rx.recv_timeout(PATIENCE).unwrap();
    assert_eq!(r.end, Some(other.run_local(false)), "reruns, not led again");
    assert_eq!(h.stat("reelections"), 1);
    assert_eq!(h.stat("follower_reruns"), 1);
}

/// A parse error leaves the previous build's `.d` in place; a follower must not
/// verify against it.
#[test]
fn stale_depinfo_on_failure_makes_follower_run_itself() {
    let h = Harness::default();
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let ra = unit(&h, &ta);
    assert_eq!(compile(&ra).code, 0); // a previous build, outside the daemon
    assert!(dep_info(&ta).is_file());
    std::fs::write(h.ws.join("src/lib.rs"), "pub fn answer( -> u32 { 1 }\n").unwrap();
    std::thread::sleep(Duration::from_millis(50));
    let mut c1 = h.connect(ra.clone());
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let mut c2 = h.connect(unit(&h, &tb));
    assert_eq!(c2.recv_decision(), ServerMsg::Follow);
    let compiled = lead_after_decision(&mut c1, &ra);
    assert_eq!(compiled.code, 1);
    let r = c2.relay();
    assert_eq!(r.end, Some(c2.run_local(false)));
    assert!(r.stderr.is_empty());
}

/// A lib whose rmeta embeds the leader's target dir (`const P = env!("OUT_DIR")`) must not
/// commit a follower in another target dir: its own compile would produce a different rmeta
/// from the one its dependents would already be using.
#[test]
fn follower_not_committed_when_leader_rmeta_names_its_target_dir() {
    let h = Harness::default();
    std::fs::write(
        h.ws.join("src/lib.rs"),
        "pub const P: &str = env!(\"OUT_DIR\");\npub fn p() -> &'static str { P }\n",
    )
    .unwrap();
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let mut c2 = h.connect(unit(&h, &tb));
    assert_eq!(c2.recv_decision(), ServerMsg::Follow);
    let compiled = compile(&ra);
    assert_eq!(compiled.code, 0);
    let leader_rmeta = std::fs::read(rmeta(&ta)).unwrap();
    assert!(
        count(&leader_rmeta, &s(&out_dir(&ta))) > 0,
        "the rmeta names tA"
    );
    let cut = compiled.after_rmeta();
    compiled.send_lines(&mut c1, 0..cut);
    let r = c2.relay();
    assert_eq!(r.end, Some(c2.run_local(false)));
    assert!(r.stderr.is_empty(), "nothing forwarded: {r:?}");
    assert!(!rmeta(&tb).exists());
    compiled.finish(&mut c1, cut);
}

/// A leader whose handler hangs after rustc exited (e.g. ingest on a hung volume) must not
/// keep its followers waiting: a committed follower takes the leader's outputs.
#[test]
fn follower_of_stuck_leader_after_exit_moves_on() {
    let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let r2 = release.clone();
    let h = Harness::start(cfg(4), |o| {
        o.stall = Duration::from_millis(300);
        o.hooks.on(
            HookPoint::BeforeIngest,
            Arc::new(move || {
                // Bounded, so a regression fails the elapsed check below instead of hanging.
                let until = Instant::now() + Duration::from_secs(90);
                while !r2.load(Ordering::SeqCst) && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }),
        );
    });
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let mut c2 = h.connect(unit(&h, &tb));
    assert_eq!(c2.recv_decision(), ServerMsg::Follow);
    let compiled = compile(&ra);
    let cut = compiled.after_rmeta();
    compiled.send_lines(&mut c1, 0..cut);
    loop {
        match c2.recv() {
            ServerMsg::Heartbeat => continue,
            ServerMsg::Stderr(_) => break, // committed
            m => panic!("expected the rmeta artifact line, got {m:?}"),
        }
    }
    compiled.send_lines(&mut c1, cut..compiled.stderr_lines.len());
    c1.send(&ClientMsg::Exit {
        code: 0,
        max_rss: 0,
    });
    // The leader's handler now hangs in its ingest; the follower must not.
    let started = Instant::now();
    let r = c2.relay();
    assert_eq!(r.end, Some(ServerMsg::Done { code: 0 }));
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(
        std::fs::read(rlib(&tb)).unwrap(),
        std::fs::read(rlib(&ta)).unwrap()
    );
    assert_eq!(
        count(&r.stderr, "unused_helper"),
        count(&compiled.stderr(), "unused_helper")
    );
    assert_eq!(h.stat("follower_reruns"), 0);
    release.store(true, Ordering::SeqCst);
    assert_eq!(c1.recv_decision(), ServerMsg::IngestAck);
}

/// The stuck-leader copy happens long after the leader's wrapper gave up waiting
/// for its ack, so the leader's cargo may have rebuilt the crate in tA meanwhile. A follower
/// must not copy outputs that changed since the leader's rustc exited.
#[test]
fn stuck_copy_refused_when_leader_outputs_change() {
    let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (r2, e2) = (release.clone(), entered.clone());
    let h = Harness::start(cfg(4), |o| {
        o.stall = Duration::from_millis(300);
        o.hooks.on(
            HookPoint::BeforeIngest,
            Arc::new(move || {
                e2.store(true, Ordering::SeqCst);
                let until = Instant::now() + Duration::from_secs(90);
                while !r2.load(Ordering::SeqCst) && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }),
        );
    });
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let mut c2 = h.connect(unit(&h, &tb));
    assert_eq!(c2.recv_decision(), ServerMsg::Follow);
    let compiled = compile(&ra);
    let cut = compiled.after_rmeta();
    compiled.send_lines(&mut c1, 0..cut);
    loop {
        match c2.recv() {
            ServerMsg::Heartbeat => continue,
            ServerMsg::Stderr(_) => break, // committed
            m => panic!("expected the rmeta artifact line, got {m:?}"),
        }
    }
    compiled.send_lines(&mut c1, cut..compiled.stderr_lines.len());
    c1.send(&ClientMsg::Exit {
        code: 0,
        max_rss: 0,
    });
    // The leader's handler has stamped its outputs and is now stuck in ingest. Meanwhile "a new
    // build in tA" rewrites the rlib.
    let deadline = Instant::now() + PATIENCE;
    while !entered.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "leader never reached ingest");
        std::thread::sleep(Duration::from_millis(5));
    }
    let rewritten = b"an rlib from some other compile".to_vec();
    std::fs::write(rlib(&ta), &rewritten).unwrap();
    let r = c2.relay();
    assert_eq!(r.end, Some(c2.run_local(false)));
    if let Ok(b) = std::fs::read(rlib(&tb)) {
        assert_ne!(b, rewritten);
    }
    assert!(
        !dep_info(&tb).exists(),
        "nothing of the refused copy landed"
    );
    assert_eq!(h.stat("follower_reruns"), 1);
    release.store(true, Ordering::SeqCst);
    assert_eq!(c1.recv_decision(), ServerMsg::IngestAck);
}

/// A harness whose daemon has a machine-wide jobserver of `tokens` tokens: its `cores`, one
/// pool for implicit and codegen tokens. The jobserver tests below are Unix only: they read
/// the jobserver's tokens from its FIFO; on Windows it is a semaphore.
#[cfg(unix)]
fn with_jobserver(tokens: usize, tweak: impl FnOnce(&mut mmrc::config::Config)) -> Harness {
    let mut c = cfg(tokens);
    tweak(&mut c);
    Harness::start(c, |_| {})
}

#[cfg(unix)]
impl Harness {
    /// The current epoch's FIFO.
    fn fifo(&self) -> PathBuf {
        self.state.jobserver().expect("jobserver").path()
    }

    fn jobserver_auth(&self) -> Option<String> {
        Some(format!("fifo:{}", self.fifo().display()))
    }

    /// Wait until `n` runs hold the jobserver (sessions end on the handler's thread).
    fn await_sessions(&self, n: usize) {
        let js = self.state.jobserver().expect("jobserver");
        let deadline = Instant::now() + PATIENCE;
        while js.sessions() != n {
            assert!(
                Instant::now() < deadline,
                "sessions stuck at {}",
                js.sessions()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Open the FIFO as a rustc would (non-blocking here).
#[cfg(unix)]
fn open_fifo(p: &Path) -> std::fs::File {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(p)
        .unwrap()
}

/// Tokens in the FIFO (taken without blocking, then put back).
#[cfg(unix)]
fn tokens_in(p: &Path) -> usize {
    use std::io::{Read, Write};
    let mut f = open_fifo(p);
    let (mut n, mut b) = (0, [0u8; 256]);
    loop {
        match f.read(&mut b) {
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(e) => panic!("read: {e}"),
        }
    }
    f.write_all(&vec![b'+'; n]).unwrap();
    n
}

/// Both kinds of run the wrapper does itself are pointed at the daemon's FIFO, each holding
/// one of its tokens as its implicit token, and tokens a killed rustc took are back once no
/// run is left (in a new epoch's FIFO).
#[cfg(unix)]
#[test]
fn local_runs_get_jobserver_and_leaked_tokens_return() {
    let h = with_jobserver(4, |c| c.local_only = vec!["bar".into()]);
    let auth = h.jobserver_auth();
    assert_eq!(tokens_in(&h.fifo()), 4);
    let ta = h.target("tA");
    let mut uncached = h.connect(request(&h.ws, lib_args(&ta, "bar"), env_for(&ta)));
    assert_eq!(
        uncached.recv_decision(),
        ServerMsg::RunLocal {
            cache: false,
            jobserver: auth.clone()
        }
    );
    let ra = unit(&h, &ta);
    let mut leader = h.connect(ra.clone());
    assert_eq!(
        leader.recv_decision(),
        ServerMsg::RunLocal {
            cache: true,
            jobserver: auth
        }
    );
    h.await_sessions(2);
    assert_eq!(tokens_in(&h.fifo()), 2, "two implicit tokens out");
    // The uncached rustc takes two tokens and is killed holding them.
    {
        use std::io::Read;
        open_fifo(&h.fifo()).read_exact(&mut [0u8; 2]).unwrap();
    }
    drop(uncached);
    h.await_sessions(1);
    assert_eq!(
        tokens_in(&h.fifo()),
        1,
        "not refilled while a run may hold tokens"
    );
    compile(&ra).finish(&mut leader, 0);
    h.await_sessions(0);
    assert_eq!(tokens_in(&h.fifo()), 4);
}

/// A request for a unit the daemon before this one still compiles says so while it waits, and a
/// drain hands it back at once.
#[test]
fn a_wait_for_the_previous_daemon_is_told_and_handed_back() {
    use mmrc::daemon::handoff::{Handoff, file_of};
    use mmrc::daemon::state::End;
    use mmrc::notice::WaitState;
    use mmrc::protocol::GiveUpReason;
    let h = Harness::start(cfg(4), |o| {
        o.notice_first = Duration::from_millis(100);
        o.heartbeat = Duration::from_millis(100);
    });
    let ta = h.target("tA");
    // The unit's flight key, from a leader that goes away.
    let mut c1 = h.connect(unit(&h, &ta));
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let (key, _) = h.state.flights.list()[0];
    drop(c1);
    // This process stands in for the draining daemon that leads it.
    let me = mmrc::sys::pid();
    let held = file_of(&h.state.paths.dir, me);
    std::fs::write(&held, format!("slots 0\n{}\n", mmrc::hashcache::hex(&key))).unwrap();
    Handoff::watch_predecessor(&h.state, me);
    let mut c2 = h.connect(unit(&h, &ta));
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        assert!(Instant::now() < deadline, "never told what it waits for");
        match read_frame(&mut c2.s).expect("daemon frame") {
            ServerMsg::Notice(n) if n.state == WaitState::Predecessor => break,
            ServerMsg::Notice(_) | ServerMsg::Heartbeat => {}
            m => panic!("unexpected frame: {m:?}"),
        }
    }
    assert_eq!(h.stat("predecessor_waits"), 1);
    assert!(h.state.end(End::Drain));
    assert_eq!(
        c2.recv_decision(),
        ServerMsg::GiveUp(GiveUpReason::Restarting)
    );
}

/// A request that looked in the store just before a leader stored its result, and joins just
/// after the leader's flight ended, takes that result: the unit is not compiled again.
#[test]
fn a_result_stored_between_the_lookup_and_the_join_is_a_hit() {
    let h = Harness::default();
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let (looked, at_join) = std::sync::mpsc::channel::<()>();
    let (go, rx) = std::sync::mpsc::channel::<()>();
    let rx = std::sync::Mutex::new(rx);
    h.state.opts.hooks.on(
        HookPoint::BeforeJoin,
        Arc::new(move || {
            let _ = looked.send(());
            let _ = rx.lock().unwrap().recv_timeout(PATIENCE);
        }),
    );
    let mut c2 = h.connect(unit(&h, &tb));
    at_join.recv_timeout(PATIENCE).unwrap();
    lead_after_decision(&mut c1, &ra);
    go.send(()).unwrap();
    assert_eq!(c2.recv_decision(), ServerMsg::Hit);
    assert_eq!(c2.relay().end, Some(ServerMsg::Done { code: 0 }));
    assert_eq!(h.stat("local_cached"), 1);
    assert_eq!(h.stat("hits"), 1);
}

/// The real wrapper under cargo-style (here: dead) jobserver fds: rustc uses the daemon's FIFO
/// instead, without complaint, and every token is back afterwards.
#[cfg(unix)]
#[test]
fn real_wrapper_compiles_with_fifo_jobserver() {
    let h = with_jobserver(2, |_| {});
    let ta = h.target("tA");
    let out = wrapper(&h, &ta)
        .env(
            "CARGO_MAKEFLAGS",
            "-j8 --jobserver-fds=3,4 --jobserver-auth=3,4",
        )
        .arg("-Ccodegen-units=16")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(!stderr.contains("jobserver"), "{stderr}");
    assert!(rlib(&ta).exists());
    h.await_sessions(0);
    assert_eq!(tokens_in(&h.fifo()), 2);
    assert_eq!(h.stat("local_cached"), 1);
}

/// The leader's wrapper gave up waiting for its ack and its cargo rebuilt the unit before
/// ingest read the outputs. The outputs are no longer the ones rustc wrote at Exit: nothing may
/// be stored under the old compile's key.
#[test]
fn output_rewritten_between_exit_and_ingest_not_stored() {
    let victim: Arc<std::sync::Mutex<Option<PathBuf>>> = Arc::default();
    let v2 = victim.clone();
    let h = Harness::start(cfg(4), |o| {
        o.hooks.on(
            HookPoint::BeforeIngest,
            Arc::new(move || {
                if let Some(p) = v2.lock().unwrap().as_ref() {
                    std::fs::write(p, b"an rlib from the next build").unwrap();
                }
            }),
        );
    });
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    *victim.lock().unwrap() = Some(rlib(&ta));
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(lead(&mut c1, &ra).code, 0);
    assert_eq!(h.stat("racy_skips"), 1);
    let mut c2 = h.connect(unit(&h, &tb));
    assert_eq!(c2.recv_decision(), c2.run_local(true), "nothing stored");
}

/// A library that bakes a target-dir string into its code at run time (not `include!`d).
const LTO_ENV_RS: &str = r#"pub fn table_path() -> String {
    let mut s = String::from(env!("OUT_DIR"));
    s.push_str("/table.bin");
    s
}
"#;
const LTO_PLAIN_RS: &str = "pub fn table_path() -> String { String::from(\"table.bin\") }\n";

/// A library that bakes its checkout's path into its code.
const LTO_MANIFEST_DIR_RS: &str =
    "pub fn root() -> &'static str { env!(\"CARGO_MANIFEST_DIR\") }\n";

/// A bitcode-only (LTO) workspace member is shared with another checkout, unless it bakes its
/// checkout's path into its code: then it is bound to it.
#[test]
fn bitcode_only_member_shared_unless_it_names_its_checkout() {
    let h = Harness::default();
    let wa = h.ws.clone();
    let wb = h.ws.with_file_name("ws-b");
    std::fs::create_dir_all(wb.join("src")).unwrap();
    for w in [&wa, &wb] {
        std::fs::write(w.join("src/lto_plain.rs"), LTO_PLAIN_RS).unwrap();
        std::fs::write(w.join("src/lto_mdir.rs"), LTO_MANIFEST_DIR_RS).unwrap();
    }
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let req = |w: &Path, t: &Path, name: &str, input: &str| {
        let mut env = env_for(t);
        env.retain(|(k, _)| k != "CARGO_MANIFEST_DIR");
        env.push(("CARGO_MANIFEST_DIR".into(), s(w)));
        request(w, lto_args(t, name, input), env)
    };

    let ra = req(&wa, &ta, "ltoplain", "src/lto_plain.rs");
    let mut c = h.connect(ra.clone());
    assert_eq!(lead(&mut c, &ra).code, 0);
    let mut c = h.connect(req(&wb, &tb, "ltoplain", "src/lto_plain.rs"));
    assert_eq!(c.recv_decision(), ServerMsg::Hit, "names no checkout");
    assert_eq!(c.relay().end, Some(ServerMsg::Done { code: 0 }));
    let mut c = h.connect(req(&wa, &ta, "ltoplain", "src/lto_plain.rs"));
    assert_eq!(c.recv_decision(), ServerMsg::Hit, "still shared within A");
    assert_eq!(c.relay().end, Some(ServerMsg::Done { code: 0 }));

    let ra = req(&wa, &ta, "ltomdir", "src/lto_mdir.rs");
    let mut c = h.connect(ra.clone());
    assert_eq!(lead(&mut c, &ra).code, 0);
    let mut c = h.connect(req(&wb, &tb, "ltomdir", "src/lto_mdir.rs"));
    assert_eq!(
        c.recv_decision(),
        c.run_local(true),
        "bound to its checkout"
    );
}

/// A derive whose expansion reads nothing: what it might read through `std::env` is invisible
/// to the `.d` all the same.
const DERIVE_RS: &str = "use proc_macro::TokenStream;\n\
     #[proc_macro_derive(Nothing)]\n\
     pub fn nothing(_: TokenStream) -> TokenStream { TokenStream::new() }\n";
const LTO_DERIVE_RS: &str = "#[derive(derive_nothing::Nothing)]\npub struct S;\n";

/// The `derive_nothing` proc macro, built outside both checkouts and target dirs (so both use
/// the same extern).
fn build_derive(h: &Harness) -> PathBuf {
    let pm_dir = h.ws.with_file_name("pm");
    std::fs::create_dir_all(&pm_dir).unwrap();
    std::fs::write(pm_dir.join("derive.rs"), DERIVE_RS).unwrap();
    let o = Command::new("rustc")
        .env("MMRC_DISABLE", "1")
        .args([
            "--crate-name",
            "derive_nothing",
            "--edition=2021",
            "--crate-type",
            "proc-macro",
            "--extern",
            "proc_macro",
            "derive.rs",
            "--out-dir",
            ".",
        ])
        .current_dir(&pm_dir)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    std::fs::read_dir(&pm_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| {
            p.extension()
                .is_some_and(|x| x == "dylib" || x == "so" || x == "dll")
        })
        .expect("proc-macro dylib")
}

/// A request for the `ltoderive` member of checkout `w` (`CARGO_MANIFEST_DIR=w`), loading `pm`.
fn derive_request(w: &Path, t: &Path, pm: &Path) -> Request {
    let mut env = env_for(t);
    env.retain(|(k, _)| k != "CARGO_MANIFEST_DIR");
    env.push(("CARGO_MANIFEST_DIR".into(), s(w)));
    let mut args = lto_args(t, "ltoderive", "src/lto_derive.rs");
    args.splice(
        0..0,
        ["--extern".into(), format!("derive_nothing={}", s(pm))],
    );
    request(w, args, env)
}

/// A proc macro loaded by `#[macro_use] extern crate` from a plain
/// `-L` dir (no `--extern`) in a bitcode-only crate outside the checkout (nothing in the
/// `.d` naming the target dir): its outputs name no dir, so another target dir gets them.
#[test]
fn bitcode_only_crate_loading_a_proc_macro_through_dash_l_is_shared() {
    let h = Harness::default();
    let pm = build_derive(&h);
    let pm_dir = pm.parent().unwrap().to_path_buf();
    let reg = h.ws.with_file_name("registry/bar-1.0");
    std::fs::create_dir_all(reg.join("src")).unwrap();
    let input = reg.join("src/lib.rs");
    std::fs::write(
        &input,
        "#[macro_use]\nextern crate derive_nothing;\n#[derive(Nothing)]\npub struct S;\n",
    )
    .unwrap();
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let req = |t: &Path| {
        let mut env = env_for(t);
        env.retain(|(k, _)| k != "CARGO_MANIFEST_DIR" && k != "OUT_DIR");
        env.push(("CARGO_MANIFEST_DIR".into(), s(&reg)));
        let mut args = lto_args(t, "ltomacrouse", &s(&input));
        // First: the helper takes its own target remap off the end.
        args.splice(0..0, ["-L".into(), s(&pm_dir)]);
        let r = request(&h.ws, args, env);
        assert!(!r.args.iter().any(|a| a.contains("derive_nothing=")));
        r
    };
    let ra = req(&ta);
    let mut c = h.connect(ra.clone());
    assert_eq!(lead(&mut c, &ra).code, 0);
    let mut c = h.connect(req(&tb));
    assert_eq!(c.recv_decision(), ServerMsg::Hit, "names no target dir");
    assert_eq!(c.relay().end, Some(ServerMsg::Done { code: 0 }));
    let mut c = h.connect(req(&ta));
    assert_eq!(c.recv_decision(), ServerMsg::Hit, "still shared within tA");
    assert_eq!(c.relay().end, Some(ServerMsg::Done { code: 0 }));
}

/// A lib unit built as cargo builds dependencies of an LTO release: bitcode-only rlib.
fn lto_args(t: &Path, crate_name: &str, input: &str) -> Vec<String> {
    let mut v = lib_args(t, crate_name);
    let i = v.iter().position(|a| a == "embed-bitcode=no").unwrap();
    v[i] = "linker-plugin-lto".into();
    let i = v.iter().position(|a| a == "src/lib.rs").unwrap();
    v[i] = input.into();
    v
}

/// Target-dir strings in LLVM bitcode are bit-packed, and the scan finds them so: a compile
/// with one is dir-bound, and one without is shared.
#[test]
fn bitcode_only_compile_with_target_env_is_dir_bound() {
    let h = Harness::default();
    std::fs::write(h.ws.join("src/lto_env.rs"), LTO_ENV_RS).unwrap();
    std::fs::write(h.ws.join("src/lto_plain.rs"), LTO_PLAIN_RS).unwrap();
    let (ta, tb) = (h.target("tA"), h.target("tB"));

    let bound = |t: &Path| request(&h.ws, lto_args(t, "ltoenv", "src/lto_env.rs"), env_for(t));
    let ra = bound(&ta);
    let mut c = h.connect(ra.clone());
    assert_eq!(lead(&mut c, &ra).code, 0);
    let rlib_a = ta.join("debug/deps/libltoenv-abc.rlib");
    // The path's bytes are bit-packed in the bitcode here; a Windows path can show whole.
    if !cfg!(windows) {
        assert!(
            !std::fs::read(&rlib_a)
                .unwrap()
                .windows(s(&ta).len())
                .any(|w| w == s(&ta).as_bytes()),
            "the path is not there whole (bitcode)"
        );
    }
    let mut c = h.connect(bound(&tb));
    assert_eq!(
        c.recv_decision(),
        c.run_local(true),
        "not shared with another target dir"
    );
    drop(c);
    let mut c = h.connect(bound(&ta));
    assert_eq!(c.recv_decision(), ServerMsg::Hit, "still shared within tA");
    assert_eq!(c.relay().end, Some(ServerMsg::Done { code: 0 }));

    let no_out_dir = |t: &Path| {
        let env = env_for(t)
            .into_iter()
            .filter(|(k, _)| k != "OUT_DIR")
            .collect();
        request(&h.ws, lto_args(t, "ltoplain", "src/lto_plain.rs"), env)
    };
    let ra = no_out_dir(&ta);
    let mut c = h.connect(ra.clone());
    assert_eq!(lead(&mut c, &ra).code, 0);
    let mut c = h.connect(no_out_dir(&tb));
    assert_eq!(c.recv_decision(), ServerMsg::Hit, "names no target dir");
    assert_eq!(c.relay().end, Some(ServerMsg::Done { code: 0 }));
}

/// A committed follower of a bitcode-only leader whose environment names
/// its target dir must not copy the leader's outputs, which name it, when the leader can't store.
#[test]
fn committed_follower_does_not_copy_bitcode_bound_outputs() {
    let h = Harness::default();
    std::fs::write(h.ws.join("src/lto_env.rs"), LTO_ENV_RS).unwrap();
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let req = |t: &Path| request(&h.ws, lto_args(t, "ltoenv", "src/lto_env.rs"), env_for(t));
    let ra = req(&ta);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let mut c2 = h.connect(req(&tb));
    assert_eq!(c2.recv_decision(), ServerMsg::Follow);
    let compiled = compile(&ra);
    assert_eq!(compiled.code, 0);
    let cut = compiled.after_rmeta();
    compiled.send_lines(&mut c1, 0..cut);
    loop {
        match c2.recv() {
            ServerMsg::Heartbeat => continue,
            ServerMsg::Stderr(_) => break, // committed: got its rmeta
            m => panic!("expected the rmeta artifact line, got {m:?}"),
        }
    }
    // A racy edit: the leader can't store, so the follower would copy its outputs.
    std::fs::write(
        h.ws.join("src/lto_env.rs"),
        LTO_ENV_RS.replace("table", "tbl"),
    )
    .unwrap();
    compiled.finish(&mut c1, cut);
    assert_eq!(h.stat("racy_skips"), 1);
    assert_eq!(c2.relay().end, Some(c2.run_local(false)));
    assert!(!tb.join("debug/deps/libltoenv-abc.rlib").exists());
}

/// A bitcode-only registry crate (absolute crate root, no checkout,
/// no environment naming the target dir) that loads a proc macro which bakes in nothing is
/// shared with other target dirs.
#[test]
fn bitcode_only_registry_crate_with_a_derive_is_shared() {
    let h = Harness::default();
    let pm = build_derive(&h);
    let reg = h.ws.with_file_name("registry/foo-1.0");
    std::fs::create_dir_all(reg.join("src")).unwrap();
    let input = reg.join("src/lib.rs");
    std::fs::write(&input, LTO_DERIVE_RS).unwrap();
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let req = |t: &Path| {
        let mut env = env_for(t);
        env.retain(|(k, _)| k != "CARGO_MANIFEST_DIR" && k != "OUT_DIR");
        env.push(("CARGO_MANIFEST_DIR".into(), s(&reg)));
        let mut args = lto_args(t, "ltoderive", &s(&input));
        args.splice(
            0..0,
            ["--extern".into(), format!("derive_nothing={}", s(&pm))],
        );
        let mut r = request(&h.ws, args, env);
        // No checkout remap: the crate root is absolute.
        r.args.retain(|a| !a.ends_with("=/mmrc-src"));
        r
    };
    let ra = req(&ta);
    let mut c = h.connect(ra.clone());
    assert_eq!(lead(&mut c, &ra).code, 0);
    let mut c = h.connect(req(&tb));
    assert_eq!(c.recv_decision(), ServerMsg::Hit, "names no target dir");
    assert_eq!(c.relay().end, Some(ServerMsg::Done { code: 0 }));
    let mut c = h.connect(req(&ta));
    assert_eq!(c.recv_decision(), ServerMsg::Hit, "still shared within tA");
    assert_eq!(c.relay().end, Some(ServerMsg::Done { code: 0 }));
}

/// On the follow path: a committed follower in another checkout of a bitcode-only leader
/// (here one that loads a proc macro) copies the leader's outputs, which name no checkout, when
/// the leader can't store.
#[test]
fn committed_follower_in_another_checkout_copies_bitcode_that_names_none() {
    let h = Harness::default();
    let pm = build_derive(&h);
    let wa = h.ws.clone();
    let wb = h.ws.with_file_name("ws-b");
    std::fs::create_dir_all(wb.join("src")).unwrap();
    for w in [&wa, &wb] {
        std::fs::write(w.join("src/lto_derive.rs"), LTO_DERIVE_RS).unwrap();
    }
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let ra = derive_request(&wa, &ta, &pm);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let mut c2 = h.connect(derive_request(&wb, &tb, &pm));
    assert_eq!(c2.recv_decision(), ServerMsg::Follow);
    let compiled = compile(&ra);
    assert_eq!(compiled.code, 0);
    let cut = compiled.after_rmeta();
    compiled.send_lines(&mut c1, 0..cut);
    loop {
        match c2.recv() {
            ServerMsg::Heartbeat => continue,
            ServerMsg::Stderr(_) => break, // committed: got its rmeta
            m => panic!("expected the rmeta artifact line, got {m:?}"),
        }
    }
    // A racy edit: the leader can't store, so the follower would copy its outputs.
    std::fs::write(
        wa.join("src/lto_derive.rs"),
        LTO_DERIVE_RS.replace('S', "T"),
    )
    .unwrap();
    compiled.finish(&mut c1, cut);
    assert_eq!(h.stat("racy_skips"), 1);
    assert_eq!(c2.relay().end, Some(ServerMsg::Done { code: 0 }));
    assert!(tb.join("debug/deps/libltoderive-abc.rlib").exists());
}

/// Fill the store at `root` with `n` stored compiles of about 4 KB each (with manifests).
fn prefill_store(root: &Path, n: u8) {
    use mmrc::store::{Entry, Store};
    let s = Store::open(root, u64::MAX).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    for i in 0..n {
        let src = tmp.path().join(format!("b{i}"));
        std::fs::write(&src, vec![i; 4000]).unwrap();
        let d = s.put_blob(&src).unwrap();
        let manifest = DepInfo {
            files: vec![format!("/w/src/f{i}.rs").into()],
            env: vec![],
        };
        let e = Entry {
            outputs: vec![OutputRef {
                path: "/w/t/out".into(),
                digest: d,
                exec: false,
                size: 4000,
            }],
            stdout: vec![],
            stderr: vec![],
            manifest: manifest.clone(),
            dir_bound: false,
            compile_ms: 1,
            prekey: Some([i; 32]),
            unit: None,
            remote: false,
        };
        s.put(&[i; 32], &e).unwrap();
        s.add_manifest(&[i; 32], &manifest).unwrap();
    }
}

/// Bytes in the store at `root`, once it settles at or below `limit` (eviction runs in the
/// background); panics if it never does.
fn await_store_at_most(root: &Path, limit: u64) -> u64 {
    let s = mmrc::store::Store::open(root, u64::MAX).unwrap();
    let deadline = Instant::now() + PATIENCE;
    loop {
        let n = s.size_bytes();
        if n <= limit {
            return n;
        }
        assert!(Instant::now() < deadline, "store stuck at {n} bytes");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A store that grew past its cap while no daemon ran is evicted when the daemon starts,
/// without waiting for a request or the periodic pass.
#[test]
fn store_over_cap_evicted_at_startup() {
    let mut root = PathBuf::new();
    let h = Harness::start(cfg(4), |o| {
        prefill_store(&o.store_root, 10);
        o.hooks.set_cap_bytes(15_000);
        root = o.store_root.clone();
    });
    let left = await_store_at_most(&root, 15_000);
    assert!(left > 0, "evicted down to the cap, not emptied");
    // The pass also made the running total exact (status reports it).
    let s = h.state.stores.store_at(&root).unwrap();
    assert_eq!(s.bytes(), left);
    assert_eq!(h.status().store_bytes, left);
}

/// Writes that take the store past its cap start an eviction pass at once. A pass keeps an
/// entry whose blobs share their blocks with a live target dir (deleting them frees nothing),
/// so the first unit's target dir is removed before the second unit's write.
#[test]
fn store_writes_past_cap_trigger_eviction() {
    let mut root = PathBuf::new();
    let h = Harness::start(cfg(4), |o| {
        o.hooks.set_cap_bytes(1);
        root = o.store_root.clone();
    });
    let keys = || {
        let mut v = Vec::new();
        h.state
            .stores
            .store_at(&root)
            .unwrap()
            .for_each_entry(&mut |k, _| v.push(*k));
        v
    };
    let ta = h.target("tA");
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(lead(&mut c1, &ra).code, 0);
    assert_eq!(h.stat("store_errors"), 0);
    let stored = keys();
    std::fs::remove_dir_all(&ta).unwrap();
    let tb = h.target("tB");
    let rb = request(&h.ws, lib_args(&tb, "bar"), env_for(&tb));
    let mut c2 = h.connect(rb.clone());
    assert_eq!(lead(&mut c2, &rb).code, 0);
    // The first unit's entry, no longer sharing blocks, is evicted: its next request misses.
    let deadline = Instant::now() + PATIENCE;
    while keys().iter().any(|k| stored.contains(k)) {
        assert!(Instant::now() < deadline, "the unshared entry was kept");
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut c3 = h.connect(unit(&h, &ta));
    assert_eq!(c3.recv_decision(), c3.run_local(true));
}

/// Below the free-space floor the store is evicted down and nothing new is stored.
#[test]
fn store_below_free_space_floor_evicts_and_stores_nothing() {
    let mut root = PathBuf::new();
    let mut c = cfg(4);
    c.min_free_bytes = Some(u64::MAX);
    let h = Harness::start(c, |o| {
        prefill_store(&o.store_root, 3);
        root = o.store_root.clone();
    });
    assert_eq!(await_store_at_most(&root, 0), 0);
    let ta = h.target("tA");
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(lead(&mut c1, &ra).code, 0);
    assert_eq!(h.stat("store_no_room"), 1);
    let mut c2 = h.connect(unit(&h, &ta));
    assert_eq!(c2.recv_decision(), c2.run_local(true));
}

/// Pre-deploy fix 2: below the free-space floor, with a shortfall that deleting store files
/// does not shrink (blobs sharing blocks with APFS clones in target dirs), the store gives up
/// about the shortfall once, however many passes are triggered, and is not drained. Once the
/// volume is back above the floor, a new shortfall is cut again.
#[test]
fn floor_shortfall_evicts_only_the_shortfall_across_many_triggers() {
    use std::sync::atomic::AtomicU64;
    const FLOOR: u64 = 1 << 40;
    const SHORT: u64 = 10_000;
    // About one prefilled item: a 4000-byte blob, its entry and its manifest.
    const ITEM: u64 = 5_000;
    let free = Arc::new(AtomicU64::new(FLOOR - SHORT));
    let mut c = cfg(4);
    c.min_free_bytes = Some(FLOOR);
    let (mut root, mut before) = (PathBuf::new(), 0);
    let probe = free.clone();
    let h = Harness::start(c, |o| {
        prefill_store(&o.store_root, 20);
        root = o.store_root.clone();
        before = mmrc::store::Store::open(&root, u64::MAX)
            .unwrap()
            .size_bytes();
        o.hooks
            .set_free_bytes(Arc::new(move |_| Some(probe.load(Ordering::SeqCst))));
        // Each check reads free space (it is reread after a refusal only every 10 s).
        o.floor_recheck = Duration::ZERO;
    });
    let store = h.state.stores.store_at(&root).unwrap();
    // Every ingest below the floor triggers a pass; some land while one runs, most after.
    for _ in 0..50 {
        assert!(!h.state.stores.store_has_room(&store));
        h.state.stores.evict_now(&store);
    }
    let after = store.size_bytes();
    let cut = before - after;
    assert!(cut >= SHORT, "made no room: {before} -> {after}");
    assert!(
        cut < SHORT + ITEM,
        "cut {cut} bytes for a {SHORT}-byte shortfall ({before} -> {after})"
    );
    assert_eq!(store.bytes(), after, "running total");

    // Back above the floor, then short again: a new episode, cut once more.
    free.store(FLOOR, Ordering::SeqCst);
    assert!(h.state.stores.store_has_room(&store));
    free.store(FLOOR - SHORT, Ordering::SeqCst);
    for _ in 0..20 {
        assert!(!h.state.stores.store_has_room(&store));
        h.state.stores.evict_now(&store);
    }
    let again = after - store.size_bytes();
    assert!(
        (SHORT..SHORT + ITEM).contains(&again),
        "second episode cut {again} bytes"
    );
}

/// `-C split-debuginfo=packed` outputs (a `.dSYM` or `.dwp`) are not stored, so such compiles
/// run uncached, counted by reason.
#[test]
fn packed_split_debuginfo_runs_uncached() {
    let h = Harness::default();
    let ta = h.target("tA");
    let mut args = lib_args(&ta, "foo");
    args.extend(["-C".into(), "split-debuginfo=packed".into()]);
    let mut c = h.connect(request(&h.ws, args, env_for(&ta)));
    assert_eq!(c.recv_decision(), c.run_local(false));
    assert_eq!(h.stat("passthrough_packed_debuginfo"), 1);
    assert_eq!(h.stat("passthrough"), 1);
}

/// On an Apple target rustc's own split-debuginfo default is `packed`, so a linking compile
/// with debuginfo on (`-g` from `RUSTFLAGS`: cargo adds `-C split-debuginfo=unpacked` only when
/// the profile turns debuginfo on) writes a `.dSYM` with no `-C split-debuginfo` given. It runs
/// uncached, as an explicit `packed` does. The target is named, so this holds on any host
/// (`--print cfg` needs no std for the target).
#[test]
fn apple_default_packed_debuginfo_runs_uncached() {
    let h = Harness::default();
    let ta = h.target("tA");
    let mut args = lib_args(&ta, "foo");
    let ty = args.iter().position(|a| a == "lib").unwrap();
    args[ty] = "bin".into();
    args.extend([
        "-g".into(),
        "--target".into(),
        "aarch64-apple-darwin".into(),
    ]);
    let mut c = h.connect(request(&h.ws, args, env_for(&ta)));
    assert_eq!(c.recv_decision(), c.run_local(false));
    assert_eq!(h.stat("passthrough_packed_debuginfo"), 1);
    assert_eq!(h.stat("passthrough"), 1);
}

/// `RUSTC_WORKSPACE_WRAPPER` other than clippy-driver (`mmrc <wrapper> rustc args...`) is
/// passed through uncached on purpose, without running `<wrapper> -vV`.
#[test]
fn foreign_workspace_wrapper_runs_uncached_without_probing_it() {
    let h = Harness::default();
    let ta = h.target("tA");
    let marker = h.tmp.path().join("wrapper-ran");
    let tool = h.tmp.path().join("my-wrapper");
    std::fs::write(
        &tool,
        format!("#!/bin/sh\ntouch {}\nexec \"$@\"\n", s(&marker)),
    )
    .unwrap();
    mmrc::sys::fs::set_mode(&tool, 0o755).unwrap();
    let mut args = vec!["rustc".to_string()];
    args.extend(lib_args(&ta, "foo"));
    let mut req = request(&h.ws, args, env_for(&ta));
    req.tools = vec![s(&tool)];
    let mut c = h.connect(req);
    assert_eq!(c.recv_decision(), c.run_local(false));
    assert!(!marker.exists(), "the daemon ran the wrapper");
    assert_eq!(h.stat("local_uncached"), 0);
    assert_eq!(h.stat("passthrough_workspace_wrapper"), 1);
}

/// A follower given the outputs of a leader whose result was not stored (the store below its
/// free-space floor) saves its leader's compile, less its own wait.
#[test]
fn follower_of_an_unstored_result_saves_its_leaders_compile() {
    let mut c = cfg(4);
    c.min_free_bytes = Some(u64::MAX);
    let h = Harness::start(c, |_| {});
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let compiled = compile(&ra);
    // The leader's compile, long next to its follower's wait.
    std::thread::sleep(Duration::from_millis(1500));
    let mut c2 = h.connect(unit(&h, &tb));
    assert_eq!(c2.recv_decision(), ServerMsg::Follow);
    compiled.finish(&mut c1, 0);
    assert_eq!(c2.relay().end, Some(ServerMsg::Done { code: 0 }));
    assert_eq!(h.stat("store_no_room"), 1, "not stored");
    assert_eq!(h.stat("store_errors"), 0);
    assert_eq!(
        std::fs::read(rlib(&tb)).unwrap(),
        std::fs::read(rlib(&ta)).unwrap()
    );
    let saved = h.stat("cpu_ms_saved");
    assert!(saved >= 1000, "saved {saved} ms");
    assert_eq!(h.state.saved.figures().total_ms, saved);
}

/// A follower handed back by a drain after it restored its leader's entry saves nothing
/// here: the daemon it resubmits to counts its hit.
#[test]
fn follower_handed_back_by_a_drain_saves_nothing() {
    use mmrc::daemon::state::End;
    use mmrc::protocol::GiveUpReason;
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let rx = std::sync::Mutex::new(rx);
    let h = Harness::default();
    let state = Arc::downgrade(&h.state);
    h.state.opts.hooks.on(
        HookPoint::FollowerRestored,
        Arc::new(move || {
            if let Some(s) = state.upgrade() {
                assert!(s.end(End::Drain));
            }
            let _ = rx.lock().unwrap().recv_timeout(Duration::from_secs(30));
        }),
    );
    // No rmeta: the follower relays nothing before the end, so a drain hands it back.
    let link_only = |t: &Path| {
        let args = lib_args(t, "foo")
            .into_iter()
            .map(|a| {
                if a == "--emit=dep-info,metadata,link" {
                    "--emit=dep-info,link".to_string()
                } else {
                    a
                }
            })
            .collect();
        request(&h.ws, args, env_for(t))
    };
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let ra = link_only(&ta);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let compiled = compile(&ra);
    // The leader's compile, long next to its follower's wait: a saving if counted.
    std::thread::sleep(Duration::from_millis(1500));
    let mut c2 = h.connect(link_only(&tb));
    assert_eq!(c2.recv_decision(), ServerMsg::Follow);
    compiled.finish(&mut c1, 0);
    assert_eq!(
        c2.recv_decision(),
        ServerMsg::GiveUp(GiveUpReason::Restarting)
    );
    tx.send(()).unwrap();
    // Both requests ended: the follower's handler is done.
    let deadline = Instant::now() + Duration::from_secs(10);
    while h
        .state
        .farm
        .details(&h.state)
        .jobs
        .iter()
        .filter(|j| j.ended.is_some())
        .count()
        < 2
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(h.stat("cpu_ms_saved"), 0);
    assert_eq!(h.state.saved.figures().total_ms, 0);
}
