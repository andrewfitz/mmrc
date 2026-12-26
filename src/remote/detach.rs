//! Jobs that outlive their session: a job with an id ([`JobSpec::job`]) whose session ends
//! after `Ready` runs on, its replies kept, and a new job session of the same client takes it
//! up with [`PeerMsg::Reattach`] ([`reattach`]): the replies it missed, then the ones to come,
//! then its pulls. Without a reattach for [`DETACH_GRACE`], a job still running is ended. One
//! whose replies come to more than [`REPLIES_MOST`] goes on for the session it has and can't
//! be taken up again.
//!
//! [`JobSpec::job`]: crate::remote::proto::JobSpec::job

use crate::Digest;
use crate::daemon::state::State;
use crate::remote::proto::{NodeId, PeerMsg, PeerReply, Refusal};
use crate::remote::server::PeerConn;
use crate::store::Store;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How long a job runs on, and its replies are kept, with no session attached.
pub const DETACH_GRACE: Duration = Duration::from_secs(60);
/// Most bytes of a job's replies kept: a streamed rmeta alone may be up to
/// [`RMETA_MAX`](crate::remote::proto::RMETA_MAX), for each of many jobs at once.
const REPLIES_MOST: usize = 64 << 20;
/// How often a waiting attachment looks again.
const LOOK: Duration = Duration::from_millis(200);

/// What a job keeps for its client.
pub struct Kept {
    job: [u8; 16],
    client: NodeId,
    inner: Mutex<Inner>,
    more: Condvar,
}

struct Inner {
    /// How long it stays with no session attached.
    grace: Duration,
    /// The job's replies after `Ready`, heartbeats aside, but the first `dropped` ones.
    replies: VecDeque<PeerReply>,
    /// Their bytes ([`size`]).
    bytes: usize,
    /// The replies no longer kept ([`REPLIES_MOST`]): with any, no session can take the job up.
    dropped: usize,
    /// The replies the attachment that serves the client has taken to send.
    taken: usize,
    /// The attachment that serves the client: 0 the job's own session, then each reattach.
    attachment: u64,
    /// When the last attachment was lost; `None` while one is up.
    lost_at: Option<Instant>,
    /// The client has everything (its pulls are done), or the job failed and said so.
    over: bool,
    /// The job's own thread is done with it.
    ended_at: Option<Instant>,
    cancelled: bool,
    /// Ends the job's rustc.
    kill: Option<Box<dyn Fn() + Send>>,
    /// Bumped each time the job gets somewhere (its rustc used CPU).
    progress: u64,
    /// What the client's pulls get.
    pulls: Pulls,
}

/// What a client's pulls of a job's outputs get: blobs of `outputs` and no others, against the
/// blobs `held` and, of each pair of `earlier` (an output and an earlier version of it), the
/// second, all of which the client holds.
#[derive(Clone, Default)]
pub struct Pulls {
    pub outputs: HashSet<Digest>,
    pub held: Vec<Digest>,
    pub earlier: Vec<(Digest, Digest)>,
}

static KEPT: LazyLock<Mutex<HashMap<[u8; 16], Arc<Kept>>>> = LazyLock::new(Mutex::default);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Whether `r` ends what a client is told of a job: its pulls come next, or nothing does.
fn last(r: &PeerReply) -> bool {
    matches!(
        r,
        PeerReply::Outputs(_)
            | PeerReply::Discarded(_)
            | PeerReply::Refuse(_)
            | PeerReply::Exit { code: 1.. }
    ) || matches!(r, PeerReply::Exit { code } if *code < 0)
}

/// About the memory `r` takes, kept.
fn size(r: &PeerReply) -> usize {
    let held = match r {
        PeerReply::Stdout(b) | PeerReply::Stderr(b) => b.len(),
        PeerReply::Rmeta { dep_info, data, .. } => dep_info.len() + data.len(),
        PeerReply::RmetaMore { data, .. } => data.len(),
        _ => 0,
    };
    std::mem::size_of::<PeerReply>() + held
}

impl Inner {
    /// Whether the job's own session still serves the client.
    fn own_session(&self) -> bool {
        self.attachment == 0 && self.lost_at.is_none()
    }

    /// Whether nobody serves the client any more, nor will: none came back within the grace,
    /// or none that comes can be given all the replies.
    fn left(&self) -> bool {
        (self.lost_at).is_some_and(|t| t.elapsed() >= self.grace || self.dropped > 0)
    }

    /// Past [`REPLIES_MOST`], let the replies go that the client was sent, all of them with
    /// nobody attached to send them to; from then on none is kept once sent.
    fn trim(&mut self) {
        if self.bytes <= REPLIES_MOST && self.dropped == 0 {
            return;
        }
        if self.lost_at.is_some() {
            self.taken = self.dropped + self.replies.len();
        }
        while self.taken > self.dropped
            && let Some(r) = self.replies.pop_front()
        {
            self.bytes -= size(&r);
            self.dropped += 1;
        }
    }
}

impl Kept {
    /// Keep job `job` of `client`, attached to its own session, for `grace` once no session is
    /// ([`DETACH_GRACE`] unless a test sets it).
    pub fn register(job: [u8; 16], client: NodeId, grace: Duration) -> Arc<Kept> {
        let k = Arc::new(Kept {
            job,
            client,
            inner: Mutex::new(Inner {
                grace,
                replies: VecDeque::new(),
                bytes: 0,
                dropped: 0,
                taken: 0,
                attachment: 0,
                lost_at: None,
                over: false,
                ended_at: None,
                cancelled: false,
                kill: None,
                progress: 0,
                pulls: Pulls::default(),
            }),
            more: Condvar::new(),
        });
        sweep();
        let earlier = lock(&KEPT).insert(job, k.clone());
        // The client sent the job again as this one started: it gave this one's session up.
        if let Some(e) = earlier.filter(|e| e.client == client) {
            e.cancel();
        }
        k
    }

    /// Take it out of the kept jobs, unless a later job of its id is there.
    fn forget(&self) {
        let mut kept = lock(&KEPT);
        if (kept.get(&self.job)).is_some_and(|k| std::ptr::eq(Arc::as_ptr(k), self)) {
            kept.remove(&self.job);
        }
    }

    /// The job `job` of `client`, if it is kept.
    pub fn find(job: &[u8; 16], client: &NodeId) -> Option<Arc<Kept>> {
        lock(&KEPT)
            .get(job)
            .filter(|k| k.client == *client)
            .cloned()
    }

    /// How to end the job's rustc (on `Cancel`, or after the grace with nobody attached): at
    /// once if the job was cancelled already.
    pub fn on_kill(&self, kill: Box<dyn Fn() + Send>) {
        let mut i = lock(&self.inner);
        if i.cancelled {
            kill();
        }
        i.kill = Some(kill);
    }

    /// What the pulls of the job's outputs get, on any attachment.
    pub fn set_pulls(&self, pulls: Pulls) {
        lock(&self.inner).pulls = pulls;
    }

    /// Keep `r`; true if the job's own session still serves the client (send it there). With
    /// [`REPLIES_MOST`] kept that a later session has yet to send, waits for it to send some,
    /// as sending on the job's own session waits for the client.
    pub fn keep(&self, r: &PeerReply) -> bool {
        let mut i = lock(&self.inner);
        if *r != PeerReply::Heartbeat {
            i.bytes += size(r);
            i.replies.push_back(r.clone());
            if i.own_session() {
                i.taken = i.dropped + i.replies.len();
            }
            i.trim();
        }
        self.more.notify_all();
        while i.bytes > REPLIES_MOST && !i.over && !i.cancelled {
            i = self
                .more
                .wait_timeout(i, LOOK)
                .map_or_else(|p| p.into_inner().0, |r| r.0);
            i.trim();
        }
        i.own_session()
    }

    /// Attachment `n` is lost (its session ended).
    pub fn lost(&self, n: u64) {
        let mut i = lock(&self.inner);
        if i.attachment == n && i.lost_at.is_none() {
            i.lost_at = Some(Instant::now());
        }
        self.more.notify_all();
    }

    /// The client is served to the end: the job goes, once its own thread is done with it.
    pub fn finish(&self) {
        let mut i = lock(&self.inner);
        i.over = true;
        let ended = i.ended_at.is_some();
        drop(i);
        self.more.notify_all();
        if ended {
            self.forget();
        }
    }

    /// The job got somewhere: an attachment's heartbeats vouch for it.
    pub fn progress(&self) {
        lock(&self.inner).progress += 1;
    }

    /// The client cancelled the job: its rustc ends.
    pub fn cancel(&self) {
        let mut i = lock(&self.inner);
        i.cancelled = true;
        if let Some(k) = &i.kill {
            k();
        }
        drop(i);
        self.finish();
    }

    /// Whether the job should end now: cancelled, or nobody attached for its grace (at once
    /// if nobody can take it up again).
    pub fn abandoned(&self) -> bool {
        let i = lock(&self.inner);
        i.cancelled || i.left()
    }

    /// Whether the job's own session still serves the client.
    pub fn own_session(&self) -> bool {
        lock(&self.inner).own_session()
    }

    /// Wait until the client is served to the end, or is gone for the job's grace (or for good).
    pub fn wait_over(&self) {
        let mut i = lock(&self.inner);
        while !i.over && !i.left() {
            i = self
                .more
                .wait_timeout(i, LOOK)
                .map_or_else(|p| p.into_inner().0, |r| r.0);
        }
    }

    /// The job's own thread is done with it: it goes now if its client is served, else at a
    /// [`sweep`] after its grace (its last reply may be lost on the way, and asked for again).
    pub fn ended(&self) {
        let mut i = lock(&self.inner);
        i.ended_at = Some(Instant::now());
        i.kill = None;
        let over = i.over;
        drop(i);
        if over {
            self.forget();
        }
    }

    /// Become the attachment that serves the client; its number. `None` if replies it needs
    /// are gone: its client has left the session it had, so nobody is served any more.
    fn attach(&self) -> Option<u64> {
        let mut i = lock(&self.inner);
        self.more.notify_all();
        if i.dropped > 0 {
            i.lost_at.get_or_insert_with(Instant::now);
            return None;
        }
        i.attachment += 1;
        i.lost_at = None;
        i.taken = 0;
        Some(i.attachment)
    }

    /// The reply `at` (counted from the first), taken by the attachment that serves the
    /// client, if it came.
    fn take(&self, i: &mut Inner, at: usize) -> Option<PeerReply> {
        let r = i.replies.get(at.checked_sub(i.dropped)?)?.clone();
        i.taken = at + 1;
        i.trim();
        self.more.notify_all();
        Some(r)
    }
}

/// Let the jobs go that ended longer than their grace ago.
pub fn sweep() {
    lock(&KEPT).retain(|_, k| {
        let i = lock(&k.inner);
        i.ended_at.is_none_or(|t| t.elapsed() < i.grace)
    });
}

/// The most frames an [`inbox`] holds: past them the client is read no further until the job
/// takes some.
const INBOX_FRAMES: usize = 4;

/// The frames of `conn`'s client, read on a thread of their own: a `Cancel` cancels `kept`,
/// the end of the session loses attachment `n`; the rest come out of the channel.
pub fn inbox(conn: &PeerConn, kept: &Arc<Kept>, n: u64) -> io::Result<mpsc::Receiver<PeerMsg>> {
    use crate::remote::proto::{PEER_MAX_DECODED, PEER_MAX_FRAME};
    let mut reader = conn.stream()?;
    crate::remote::transport::timeout_set(reader.set_read_timeout(None))?;
    let (tx, rx) = mpsc::sync_channel(INBOX_FRAMES);
    let kept = kept.clone();
    std::thread::Builder::new()
        .name("mmrc-job-inbox".into())
        .spawn(move || {
            loop {
                match crate::protocol::read_frame_bounded::<_, PeerMsg>(
                    &mut reader,
                    PEER_MAX_FRAME,
                    PEER_MAX_DECODED,
                ) {
                    Ok(PeerMsg::Cancel) => {
                        kept.cancel();
                        return;
                    }
                    Ok(m) => {
                        if tx.send(m).is_err() {
                            return;
                        }
                    }
                    Err(_) => {
                        kept.lost(n);
                        return;
                    }
                }
            }
        })?;
    Ok(rx)
}

/// Serve `Pull`s from `inbox` over `conn` until `Done`, as `pulls` says: true when it came,
/// false when the session ended first.
pub fn serve_pulls(
    state: &State,
    conn: &PeerConn,
    store: &Store,
    inbox: &mpsc::Receiver<PeerMsg>,
    sent: &mut u64,
    pulls: &Pulls,
) -> anyhow::Result<bool> {
    let most = crate::remote::server::client_busy_max(state);
    loop {
        match inbox.recv_timeout(most) {
            Ok(PeerMsg::Pull { list, wire }) => {
                conn.progress();
                *sent += crate::remote::server::send_blobs_against(
                    state, conn, store, &list, wire, pulls,
                )?;
            }
            Ok(PeerMsg::Done) => return Ok(true),
            Ok(other) => anyhow::bail!("unexpected {other:?} after Outputs"),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(false),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                anyhow::bail!("no frame for {} s", most.as_secs())
            }
        }
    }
}

/// Take up kept job `job` for `client` over `conn` (a job session whose first frame was
/// [`PeerMsg::Reattach`], or a `Job` naming a kept job): `Ready`, its replies but the lines
/// the client has, the ones to come, then its pulls (against what the client holds, as the job
/// left it: [`Kept::set_pulls`]). With `pushed` (a `Job` that asked for
/// pushed outputs), `Outputs` is followed by an empty [`PeerReply::Pushed`]: the client pulls
/// them. A job not kept, or whose replies are not all kept, is refused `NoJob`.
pub fn reattach(
    state: &State,
    conn: PeerConn,
    client: NodeId,
    job: [u8; 16],
    stdout_from: u64,
    stderr_from: u64,
    pushed: bool,
) -> anyhow::Result<()> {
    let Some(kept) = Kept::find(&job, &client) else {
        conn.send(&PeerReply::Refuse(Refusal::NoJob))?;
        return Ok(());
    };
    let Some(n) = kept.attach() else {
        conn.send(&PeerReply::Refuse(Refusal::NoJob))?;
        return Ok(());
    };
    let from = Lines {
        stdout: stdout_from,
        stderr: stderr_from,
    };
    let r = serve_attached(state, &conn, &kept, n, from, pushed);
    // The job waits for its client as long as an attachment is up.
    if r.is_err() {
        kept.lost(n);
    }
    r
}

/// The lines of each stream the client has already.
struct Lines {
    stdout: u64,
    stderr: u64,
}

/// [`reattach`] as attachment `n` of `kept`. The caller says that it is lost if this fails.
fn serve_attached(
    state: &State,
    conn: &PeerConn,
    kept: &Arc<Kept>,
    n: u64,
    from: Lines,
    pushed: bool,
) -> anyhow::Result<()> {
    let inbox = inbox(conn, kept, n)?;
    conn.patient()?;
    conn.waiting(false);
    conn.progress();
    conn.send(&PeerReply::Ready { queued_us: 0 })?;
    let mut progress = lock(&kept.inner).progress;
    let store = state.stores.store_at(&state.opts.store_root)?;
    let (mut at, mut outs, mut errs) = (0usize, 0u64, 0u64);
    loop {
        let next = {
            let mut i = lock(&kept.inner);
            loop {
                if i.attachment != n || i.lost_at.is_some() {
                    return Ok(());
                }
                if let Some(r) = kept.take(&mut i, at) {
                    break r;
                }
                if i.cancelled {
                    return Ok(());
                }
                // It ended without a last reply: none is to come.
                if i.ended_at.is_some() {
                    drop(i);
                    conn.send(&PeerReply::Refuse(Refusal::NoJob))?;
                    return Ok(());
                }
                if i.progress != progress {
                    progress = i.progress;
                    conn.progress();
                }
                i = (kept.more)
                    .wait_timeout(i, LOOK)
                    .map_or_else(|p| p.into_inner().0, |r| r.0);
            }
        };
        at += 1;
        let skip = match &next {
            PeerReply::Stdout(_) => {
                outs += 1;
                outs <= from.stdout
            }
            PeerReply::Stderr(_) => {
                errs += 1;
                errs <= from.stderr
            }
            _ => false,
        };
        if !skip {
            conn.send(&next)?;
        }
        if !last(&next) {
            continue;
        }
        if !matches!(next, PeerReply::Outputs(_)) {
            kept.finish();
            return Ok(());
        }
        if pushed {
            conn.send(&PeerReply::Pushed(Vec::new()))?;
        }
        let mut sent = 0;
        let pulls = lock(&kept.inner).pulls.clone();
        if serve_pulls(state, conn, &store, &inbox, &mut sent, &pulls)? {
            kept.finish();
        } else {
            kept.lost(n);
        }
        return Ok(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Replies are kept in order, sent on the job's own session only while it is up; a lost
    /// session starts the grace, and a reattach ends it.
    #[test]
    fn keeps_replies_and_tells_attachment() {
        let k = Kept::register([3; 16], [1; 16], DETACH_GRACE);
        assert!(k.keep(&PeerReply::Stdout(b"a".to_vec())));
        assert!(Kept::find(&[3; 16], &[2; 16]).is_none(), "another client's");
        assert!(Kept::find(&[3; 16], &[1; 16]).is_some());
        k.lost(0);
        assert!(!k.keep(&PeerReply::Heartbeat));
        assert!(!k.own_session());
        assert!(!k.abandoned(), "within the grace");
        assert_eq!(k.attach(), Some(1));
        assert!(
            !k.keep(&PeerReply::Stderr(b"b".to_vec())),
            "served by the reattach"
        );
        assert_eq!(lock(&k.inner).replies.len(), 2, "no heartbeat kept");
        lock(&k.inner).lost_at = Some(Instant::now() - DETACH_GRACE);
        assert!(k.abandoned());
        k.finish();
        k.ended();
        assert!(Kept::find(&[3; 16], &[1; 16]).is_none());
    }

    /// A job sent again while its first session was just starting it: the first ends, and its
    /// end leaves the second one kept.
    #[test]
    fn a_job_sent_again_replaces_the_first() {
        let first = Kept::register([11; 16], [1; 16], DETACH_GRACE);
        let second = Kept::register([11; 16], [1; 16], DETACH_GRACE);
        assert!(first.abandoned());
        assert!(!second.abandoned());
        first.ended();
        let found = Kept::find(&[11; 16], &[1; 16]).expect("the second stays");
        assert!(Arc::ptr_eq(&found, &second));
        second.finish();
        second.ended();
        assert!(Kept::find(&[11; 16], &[1; 16]).is_none());
    }

    fn part() -> PeerReply {
        PeerReply::RmetaMore {
            enc: crate::remote::proto::Enc::Raw,
            data: vec![7; 4 << 20],
        }
    }

    /// A job whose replies are too many to keep is still told all of on its own session, and
    /// ends with that session: none can take it up again.
    #[test]
    fn replies_past_the_most_end_the_reattach_not_the_job() {
        let k = Kept::register([7; 16], [1; 16], DETACH_GRACE);
        let parts = REPLIES_MOST / (4 << 20);
        for _ in 0..parts - 1 {
            assert!(k.keep(&part()));
        }
        k.lost(0);
        assert!(!k.abandoned(), "it can be taken up again");
        assert_eq!(k.attach(), Some(1));
        k.finish();
        k.ended();

        let k = Kept::register([7; 16], [1; 16], DETACH_GRACE);
        for _ in 0..parts * 3 {
            assert!(k.keep(&part()), "sent on its session");
            assert!(lock(&k.inner).bytes <= REPLIES_MOST);
        }
        assert!(k.keep(&PeerReply::Exit { code: 0 }) && !k.abandoned());
        k.lost(0);
        assert!(k.abandoned(), "at once");
        assert_eq!(k.attach(), None);
        assert!(k.abandoned());
        k.wait_over();
        k.finish();
        k.ended();
    }

    /// With nobody attached, the replies past the most go and the job with them.
    #[test]
    fn replies_past_the_most_with_nobody_attached_end_the_job() {
        let k = Kept::register([8; 16], [1; 16], DETACH_GRACE);
        k.lost(0);
        for _ in 0..REPLIES_MOST / (4 << 20) + 1 {
            assert!(!k.keep(&part()));
        }
        assert!(k.abandoned());
        assert_eq!(lock(&k.inner).bytes, 0);
        k.ended();
    }

    /// A session that took the job up gets every reply in order, however many: the job waits
    /// for it once the most are kept.
    #[test]
    fn a_session_that_took_a_job_up_gets_more_than_is_kept() {
        let k = Kept::register([9; 16], [1; 16], DETACH_GRACE);
        assert!(k.keep(&PeerReply::Stdout(b"0".to_vec())));
        k.lost(0);
        assert_eq!(k.attach(), Some(1));
        let parts = 3 * REPLIES_MOST / (4 << 20);
        std::thread::scope(|sc| {
            sc.spawn(|| {
                for i in 0..parts {
                    assert!(!k.keep(&part()));
                    k.keep(&PeerReply::Stdout(i.to_string().into_bytes()));
                }
            });
            let until = Instant::now() + Duration::from_secs(60);
            let mut lines = Vec::new();
            let mut at = 0;
            while lines.len() <= parts {
                assert!(Instant::now() < until, "stuck at {at}");
                let mut i = lock(&k.inner);
                assert!(i.bytes <= REPLIES_MOST + size(&part()), "{}", i.bytes);
                let Some(r) = k.take(&mut i, at) else {
                    drop(i);
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                };
                at += 1;
                if let PeerReply::Stdout(l) = r {
                    lines.push(String::from_utf8(l).unwrap());
                }
            }
            let want = std::iter::once("0".to_string()).chain((0..parts).map(|i| i.to_string()));
            assert!(lines.into_iter().eq(want));
        });
        k.lost(1);
        assert!(k.abandoned());
        k.finish();
        k.ended();
    }

    /// A session that broke just before its frames are read is lost, not the job: it waits for
    /// the next session. macOS refuses a timeout on such a socket.
    #[test]
    fn a_session_broken_at_the_start_leaves_the_job() {
        let (ours, theirs) = crate::sys::net::UnixStream::pair().unwrap();
        let conn = PeerConn::new(theirs, DETACH_GRACE, DETACH_GRACE).unwrap();
        let k = Kept::register([5; 16], [1; 16], DETACH_GRACE);
        drop(ours);
        let _held = inbox(&conn, &k, 0).unwrap();
        let until = Instant::now() + Duration::from_secs(60);
        while k.own_session() {
            assert!(Instant::now() < until, "never lost");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!k.abandoned(), "within the grace");
        k.finish();
        k.ended();
    }

    /// A session that took a job up and went wrong is lost, though its client is still there:
    /// the job does not wait for it.
    #[test]
    fn a_failed_reattach_loses_its_attachment() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths {
            dir: dir.path().to_path_buf(),
            socket: dir.path().join("d.sock"),
            config_file: dir.path().join("none.toml"),
        };
        let opts = crate::daemon::server::Options::for_paths(&paths);
        let state = State::new(&paths, crate::config::Config::default(), opts);
        let k = Kept::register([10; 16], [1; 16], DETACH_GRACE);
        assert!(k.keep(&PeerReply::Outputs(Vec::new())));
        k.lost(0);
        let (ours, theirs) = crate::sys::net::UnixStream::pair().unwrap();
        let conn = PeerConn::new(theirs, DETACH_GRACE, DETACH_GRACE).unwrap();
        // No frame a client sends after `Outputs`.
        crate::protocol::write_frame(
            &mut &ours,
            &PeerMsg::Release {
                id: 0,
                stored: false,
            },
        )
        .unwrap();
        assert!(reattach(&state, conn, [1; 16], [10; 16], 0, 0, false).is_err());
        assert!(lock(&k.inner).lost_at.is_some(), "waited for on and on");
        drop(ours);
        k.finish();
        k.ended();
    }

    /// What a client sends on and on while its job runs is not taken past a few frames.
    #[test]
    fn frames_sent_during_a_job_do_not_pile_up() {
        let (ours, theirs) = crate::sys::net::UnixStream::pair().unwrap();
        let conn = PeerConn::new(theirs, DETACH_GRACE, DETACH_GRACE).unwrap();
        let k = Kept::register([4; 16], [1; 16], DETACH_GRACE);
        let _held = inbox(&conn, &k, 0).unwrap();
        ours.set_write_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let frame = PeerMsg::Blob {
            digest: [0; 32],
            offset: 0,
            enc: crate::remote::proto::Enc::Raw,
            data: vec![0; 1 << 20],
            last: false,
        };
        let taken = (0..64)
            .take_while(|_| crate::protocol::write_frame(&mut &ours, &frame).is_ok())
            .count();
        assert!(taken < 16, "{taken} frames of 1 MiB taken");
        k.finish();
        k.ended();
    }

    /// An ended job whose client was not seen to take its answer stays for its grace, and goes
    /// at a sweep then with no other job starting; one served after it ended goes at once.
    #[test]
    fn ended_jobs_go_after_their_grace() {
        let k = Kept::register([12; 16], [1; 16], DETACH_GRACE);
        k.ended();
        sweep();
        assert!(
            Kept::find(&[12; 16], &[1; 16]).is_some(),
            "within the grace"
        );
        lock(&k.inner).grace = Duration::ZERO;
        sweep();
        assert!(Kept::find(&[12; 16], &[1; 16]).is_none());
        let k = Kept::register([6; 16], [1; 16], DETACH_GRACE);
        k.ended();
        k.finish();
        assert!(Kept::find(&[6; 16], &[1; 16]).is_none());
    }

    #[test]
    fn last_replies() {
        assert!(last(&PeerReply::Refuse(Refusal::Preempted)));
        assert!(last(&PeerReply::Outputs(Vec::new())));
        assert!(last(&PeerReply::Exit { code: 1 }));
        assert!(last(&PeerReply::Exit { code: -1 }));
        assert!(!last(&PeerReply::Exit { code: 0 }));
        assert!(!last(&PeerReply::Stdout(Vec::new())));
    }
}
