//! macOS assesses every newly linked executable the first time it runs (a Gatekeeper scan),
//! which costs each build script and test binary tens of milliseconds after every rebuild.
//! Programs started by an app listed and switched on under System Settings → Privacy &
//! Security → Developer Tools are not assessed. [`probe`] measures it here, read-only: it links
//! a tiny program no one ran before and runs it twice. Nothing is ever changed: the setting is
//! the user's.

use crate::spawn::{Spec, session_output_within};
use std::io;
use std::path::Path;
use std::time::Duration;

/// A first run slower than the second by more than this is assessed.
pub const SLOW: Duration = Duration::from_millis(30);

/// How long `cc` and each run of its program may take. Both take well under a second; one that
/// waits for a drive or a system service that does not answer is ended.
const LIMIT: Duration = Duration::from_secs(60);

/// What [`probe`] measured: the first and the second run of one fresh program, the
/// smallest of each over its tries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirstRun {
    pub first: Duration,
    pub second: Duration,
}

impl FirstRun {
    /// The extra time a program's first run takes.
    pub fn extra(&self) -> Duration {
        self.first.saturating_sub(self.second)
    }

    /// Whether first runs are assessed here ([`SLOW`]).
    pub fn slow(&self) -> bool {
        self.extra() > SLOW
    }

    /// What to do about it, in two sentences, when first runs are slow.
    pub fn advice(&self) -> Option<String> {
        if !self.slow() {
            return None;
        }
        let ms = self.extra().as_millis();
        // mmrc's own test suite: 34 test binaries.
        let suite = self.extra().as_secs_f64() * 34.0;
        Some(format!(
            "macOS checks each new program the first time it runs: {ms} ms here, about \
             {suite:.0} s for a `cargo test` with 34 test binaries. To skip the check, open \
             System Settings > Privacy & Security > Developer Tools and switch on your \
             terminal app (and the app your agents run in). mmrc never changes this itself."
        ))
    }
}

/// Link `tries` programs no one ran before in `dir` (with `cc`) and run each twice: the
/// smallest first and second run. `Ok(None)` where the OS assesses nothing (not macOS). An
/// error for a `dir` that is refused ([`crate::config::create_state_dir`]): whoever can write
/// there could swap the program before it runs.
pub fn probe(dir: &Path, tries: u32) -> io::Result<Option<FirstRun>> {
    if !cfg!(target_os = "macos") {
        return Ok(None);
    }
    crate::config::create_state_dir(dir)?;
    let mut best: Option<FirstRun> = None;
    for i in 0..tries.max(1) {
        let r = probe_once(dir, i, Path::new("cc"), LIMIT)?;
        best = Some(match best {
            None => r,
            Some(b) => FirstRun {
                first: b.first.min(r.first),
                second: b.second.min(r.second),
            },
        });
    }
    Ok(best)
}

/// One program, unique to this probe (its text names the time and pid), linked by `cc` and run
/// twice, each within `limit`; its files are removed after.
fn probe_once(dir: &Path, i: u32, cc: &Path, limit: Duration) -> io::Result<FirstRun> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let name = format!(".firstrun-{}-{nanos}-{i}", std::process::id());
    let src = dir.join(format!("{name}.c"));
    let exe = dir.join(&name);
    let text = format!(
        "static const char id[] = \"mmrc first-run probe {name}\";\nint main(void) {{ return \
         id[0] == 0; }}\n"
    );
    std::fs::write(&src, text)?;
    let res = (|| {
        // Its scratch files in `dir` too: the temp dir may be on a drive that hangs.
        let env = std::env::vars_os()
            .filter(|(k, _)| k != "TMPDIR")
            .chain([("TMPDIR".into(), dir.into())])
            .collect();
        let link = Spec {
            program: cc.to_path_buf(),
            args: vec![
                "-O0".into(),
                "-o".into(),
                exe.clone().into(),
                src.clone().into(),
            ],
            env,
            cwd: None,
        };
        let out = session_output_within(&link, limit)?;
        if !out.status.success() {
            return Err(io::Error::other(format!(
                "cc failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let program = Spec {
            program: exe.clone(),
            args: Vec::new(),
            env: link.env,
            cwd: None,
        };
        let run = || -> io::Result<Duration> {
            let t = std::time::Instant::now();
            let st = session_output_within(&program, limit)?.status;
            if !st.success() {
                return Err(io::Error::other(format!("the probe exited with {st}")));
            }
            Ok(t.elapsed())
        };
        let first = run()?;
        let second = run()?;
        Ok(FirstRun { first, second })
    })();
    let _ = std::fs::remove_file(&src);
    let _ = std::fs::remove_file(&exe);
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_first_runs_get_advice() {
        let ms = Duration::from_millis;
        let fast = FirstRun {
            first: ms(20),
            second: ms(3),
        };
        assert!(!fast.slow());
        assert_eq!(fast.advice(), None);
        let slow = FirstRun {
            first: ms(83),
            second: ms(3),
        };
        assert!(slow.slow());
        let a = slow.advice().unwrap();
        assert!(a.starts_with("macOS checks each new program the first time it runs: 80 ms"));
        assert!(
            a.contains("about 3 s for a `cargo test` with 34 test binaries"),
            "{a}"
        );
        assert!(a.contains("Privacy & Security > Developer Tools"), "{a}");
    }

    /// The probe runs, and leaves nothing behind.
    #[cfg(target_os = "macos")]
    #[test]
    fn probe_measures_and_cleans_up() {
        let d = tempfile::tempdir().unwrap();
        let r = probe(d.path(), 1).unwrap().unwrap();
        assert!(r.first > Duration::ZERO && r.second > Duration::ZERO);
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
    }

    /// In a dir other users can write to, no program is made or run.
    #[cfg(target_os = "macos")]
    #[test]
    fn nothing_is_run_in_a_dir_others_can_write() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        let e = probe(d.path(), 1).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
    }

    /// A `cc` that never ends is ended, and the probe with it.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_hanging_cc_is_ended() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let cc = d.path().join("cc");
        std::fs::write(&cc, "#!/bin/sh\nexec sleep 600\n").unwrap();
        std::fs::set_permissions(&cc, std::fs::Permissions::from_mode(0o755)).unwrap();
        let t = std::time::Instant::now();
        let e = probe_once(d.path(), 0, &cc, Duration::from_millis(300)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        assert!(t.elapsed() < Duration::from_secs(300), "{:?}", t.elapsed());
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn probe_is_macos_only() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(probe(d.path(), 1).unwrap(), None);
    }
}
