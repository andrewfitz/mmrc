//! The client side of stored build-script runs ([`crate::daemon::scripts`]): before a registry or
//! git package's build script runs, the trampoline asks the daemon for a stored run
//! ([`lookup`]); after one that exited 0 it sends the run to be stored ([`store`]). Every
//! problem with the daemon reads as "nothing stored": the script runs.

use super::connect;
use crate::config::Paths;
use crate::protocol::{
    Channel, ClientMsg, HelloReply, ScriptRun, ServerMsg, client_hello, read_frame, write_frame,
};
use crate::sys::net::UnixStream;
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

/// How long connecting to the daemon may take.
const CONNECT: Duration = Duration::from_secs(2);

/// How long the daemon may take to answer the hello: the service manager may have accepted for
/// one that is not there.
const HELLO: Duration = Duration::from_secs(5);

/// How long the daemon may stay silent after that (it sends heartbeats while it works).
const SILENCE: Duration = Duration::from_secs(60);

/// What [`lookup`] found.
#[derive(Debug, PartialEq, Eq)]
pub enum Looked {
    /// The run is restored; its stdout is printed.
    Hit,
    /// Nothing stored: run the script. `store`: send the run when it exits 0.
    Miss { store: bool },
    /// Others run the same script now: ask again in a while.
    Wait,
}

/// The run of the build script `real` as it would start now, if its package is one whose runs
/// are stored ([`crate::scripts::place`]) and its environment and cwd are UTF-8.
pub fn run_for(real: &Path) -> Option<ScriptRun> {
    let env = std::env::vars_os()
        .map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect::<Option<Vec<_>>>()?;
    crate::scripts::place(&env)?;
    Some(ScriptRun {
        script: real.to_str()?.to_string(),
        cwd: std::env::current_dir()
            .ok()?
            .into_os_string()
            .into_string()
            .ok()?,
        env,
    })
}

/// A connection to the daemon of `paths` that said our hello, if one answers at once.
fn dial(paths: &Paths) -> io::Result<UnixStream> {
    if connect::known_unreachable(paths) {
        return Err(io::Error::other("the daemon was just found unreachable"));
    }
    let mut s = connect::connect(paths, CONNECT)?;
    connect::timeouts(&s, HELLO, HELLO)?;
    match client_hello(&mut s, Channel::Local)? {
        HelloReply::Accept => {
            connect::timeouts(&s, SILENCE, SILENCE)?;
            Ok(s)
        }
        HelloReply::Mismatch(_) => Err(io::Error::other("another protocol")),
    }
}

/// The next frame that is not a heartbeat or notice.
fn answer(s: &mut UnixStream) -> io::Result<ServerMsg> {
    loop {
        match read_frame::<_, ServerMsg>(s)? {
            ServerMsg::Heartbeat | ServerMsg::Notice(_) | ServerMsg::Queued => continue,
            m => return Ok(m),
        }
    }
}

/// Ask the daemon of `paths` for a stored run of `run`. On a hit its `OUT_DIR` is restored and
/// its stdout is printed here, as the script would have. `again`: it was asked before.
pub fn lookup(paths: &Paths, run: &ScriptRun, again: bool) -> Looked {
    let asked = || -> io::Result<ServerMsg> {
        let mut s = dial(paths)?;
        write_frame(
            &mut s,
            &ClientMsg::ScriptLookup {
                run: run.clone(),
                again,
            },
        )?;
        answer(&mut s)
    };
    match asked() {
        Ok(ServerMsg::ScriptHit { stdout }) => {
            let mut out = io::stdout().lock();
            match out.write_all(&stdout).and_then(|()| out.flush()) {
                Ok(()) => Looked::Hit,
                Err(_) => Looked::Miss { store: false },
            }
        }
        Ok(ServerMsg::ScriptMiss { store, wait: false }) => Looked::Miss { store },
        Ok(ServerMsg::ScriptMiss { wait: true, .. }) => Looked::Wait,
        _ => Looked::Miss { store: false },
    }
}

/// Send the run `run`, which exited 0 after `ms` printing `stdout` (`fresh`: its `OUT_DIR` was
/// empty when it started), to be stored; return once the daemon is done with it.
pub fn store(paths: &Paths, run: ScriptRun, stdout: Vec<u8>, ms: u64, fresh: bool) {
    let sent = || -> io::Result<ServerMsg> {
        let mut s = dial(paths)?;
        let m = ClientMsg::ScriptStore {
            run,
            stdout,
            ms,
            fresh,
        };
        write_frame(&mut s, &m)?;
        answer(&mut s)
    };
    let _ = sent();
}

/// Whether the dir at `p` is missing or empty.
pub fn empty_dir(p: &Path) -> bool {
    match std::fs::read_dir(p) {
        Ok(mut rd) => rd.next().is_none(),
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}
