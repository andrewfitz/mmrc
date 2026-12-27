//! The queue of uploads over one uplink of this machine: the way out that one or more peers
//! are reached by (the same outgoing address and kind of route). Jobs ask for a turn before
//! each frame of their inputs, so over a slow link units go one after another: the first
//! arrives, and starts compiling, soonest, and the next one is prepared meanwhile.
//!
//! How many send at once is measured, never set: one, and one more while a sender hardly
//! waits for the link (its end or the round trips are what limit it), or while one more was
//! seen to raise the bytes per second of all of them together.
//!
//! The order is what an upload gains: units on their build's critical path first, then the
//! most compile time taken off this machine per byte still to send. A better one passes at a
//! frame boundary; one that sent nothing for [`STARVED`] gets a frame whatever its place, so
//! the peer, which waits for each frame, never gives it up; and one that has wanted to send for
//! [`OVERDUE`] is passed no more, so a large one is done too, and those that wait for a blob it
//! sends. A unit with next to
//! nothing to send never waits, nor do a unit's small blobs ([`SMALL_BLOB`]), nor do replies, outputs, control frames and heartbeats: they
//! don't come here.
//!
//! Placement asks here too ([`Uplink::place`]): a unit with inputs to send stays in this
//! machine's queue, free to start here, until the link can take it next.

use crate::Digest;
use crate::remote::proto::NodeId;
use crate::remote::transport::Route;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Plaintext bytes that never wait: a source file or two.
pub const SMALL: u64 = 256 << 10;

/// A blob of at most this goes before an upload's larger ones, and without a turn (up to
/// [`SMALL`] bytes of them): another unit may wait for it. The peer asks one unit alone for a
/// blob several need, and one whose own blobs have gone can't start before that one has sent it.
pub const SMALL_BLOB: u64 = 64 << 10;

/// An upload that sent nothing for this long gets a frame out of turn (the peer waits at most
/// `remote_silence`, 30 s, for each).
pub const STARVED: Duration = Duration::from_secs(10);

/// An upload that began to want its turns this long ago goes before every younger one: while
/// better ones keep coming, a frame every [`STARVED`] would take it many minutes.
const OVERDUE: Duration = Duration::from_secs(30);

/// Most uploads at once.
const MOST: usize = 8;

/// Bytes ahead that take less than this don't hold a unit back: the link outruns the units.
const SOON: Duration = Duration::from_secs(1);

/// How long the senders are watched before one that hardly waits for the link lets another in.
const WATCH: Duration = Duration::from_millis(300);
/// The next upload starts this long before the one before it is expected to have arrived, so
/// that the link never idles between them.
const LEAD: Duration = Duration::from_millis(300);
/// How long an upload is taken to be on its way while the link's speed isn't known, unless the
/// peer answers first.
const UNKNOWN: Duration = Duration::from_secs(10);

/// Bytes a sender hands over without waiting even on a slow link: the sockets' buffers.
const BUFFERED: u64 = 4 << 20;
/// The start of a measurement, which the sockets' buffers take in, and its length after that.
const WARM: Duration = Duration::from_secs(1);
const MEASURE: Duration = Duration::from_secs(2);
/// How long a measured rate for a number of senders holds.
const RATE_FOR: Duration = Duration::from_secs(60);
/// One more sender stays when all of them together move this much more.
const GAIN: f64 = 1.15;

/// Most uploads placed and then passed by better ones.
const PASSING: usize = 1;

/// A unit placement held back that didn't look again for this long no longer counts.
const WANTED_FOR: Duration = Duration::from_millis(1500);

/// What an upload is worth.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Worth {
    /// The unit is on its build's critical path.
    pub critical: bool,
    /// Seconds of compiling it takes off this machine.
    pub saves: f64,
}

impl Worth {
    /// Its place with `left` bytes to go, higher first.
    fn rank(&self, left: u64) -> (bool, f64) {
        (self.critical, self.saves / left.max(64 << 10) as f64)
    }
}

fn before(a: (bool, f64), b: (bool, f64)) -> std::cmp::Ordering {
    b.0.cmp(&a.0).then(b.1.total_cmp(&a.1))
}

/// One job's inputs on their way.
#[derive(Debug)]
struct Upload {
    worth: Worth,
    /// Plaintext bytes still to send, expected until the peer named what it lacks.
    left: u64,
    /// Bytes of small blobs at the front of what it sends that go without a turn.
    small: u64,
    /// Seconds a plaintext byte takes to its peer, as learned from earlier jobs; 0 while not
    /// known.
    per_byte: f64,
    /// Its bytes are ready to go and it wants a turn.
    wants: bool,
    turn: bool,
    /// When it first wanted a turn.
    since: Option<Instant>,
    /// When it last sent a frame, else when it wanted a turn.
    last: Option<Instant>,
    /// Its frames were handed over, but are taken to be on their way until then: it keeps its
    /// turn.
    lingers: Option<Instant>,
    /// When its first frame went, and the wire bytes since.
    began: Option<(Instant, u64)>,
    to: NodeId,
    /// What it sends, each with its bytes and where it ends in the order they go, and the bytes
    /// of all of them.
    blobs: HashMap<Digest, (u64, u64)>,
    total: u64,
    /// The peer said what it lacks: `blobs` are those.
    named: bool,
    /// Blobs of its unit it doesn't send itself, with their bytes: the peer has them, or another
    /// upload brings them, and until then the unit can't start.
    awaits: HashMap<Digest, u64>,
}

impl Upload {
    /// Its place at `now`: by what it is worth, and once [`OVERDUE`] before all that are not,
    /// the oldest first.
    fn rank(&self, now: Instant) -> (bool, f64) {
        let age = (self.since).map_or(Duration::ZERO, |t| now.saturating_duration_since(t));
        if age >= OVERDUE {
            // Past any unit's seconds per byte.
            return (true, 1e9 + age.as_secs_f64());
        }
        self.worth.rank(self.left)
    }

    /// It sends `blobs` from now on, in that order.
    fn sends(&mut self, blobs: &[(Digest, u64)]) {
        self.blobs.clear();
        self.total = 0;
        for (d, size) in blobs {
            if !self.blobs.contains_key(d) {
                self.total += size;
                self.blobs.insert(*d, (*size, self.total));
            }
        }
        self.left = self.total;
    }

    /// Bytes it still sends until blob `d` is there; `None` if it doesn't send it (any more).
    fn until(&self, d: &Digest) -> Option<u64> {
        let (_, end) = self.blobs.get(d)?;
        let left = end.saturating_sub(self.total.saturating_sub(self.left));
        (left > 0).then_some(left)
    }
}

/// What the link to one peer moves, on the wire.
#[derive(Debug, Default)]
struct Speed {
    /// Bytes per second as uploads that arrived showed it, each at least what it was, and as a
    /// [`Window`] measured it, each with when.
    seen: Vec<(f64, Instant)>,
    /// The upload answered soonest lately: seconds from its first frame to the peer's answer,
    /// its wire bytes, and when. Mostly the round trip.
    soonest: Option<(f64, u64, Instant)>,
    /// Plaintext and wire bytes of the frames sent (halved now and then).
    plain: u64,
    wire: u64,
}

impl Speed {
    fn saw(&mut self, rate: f64, now: Instant) {
        self.seen
            .retain(|(_, at)| now.saturating_duration_since(*at) < RATE_FOR);
        self.seen.push((rate, now));
    }

    /// An upload of `wire` bytes was answered `over` seconds after its first frame: the link
    /// moved at least that much. Against the one answered soonest the round trip drops out,
    /// which for a small upload is most of the time.
    fn arrived(&mut self, wire: u64, over: f64, now: Instant) {
        let lately =
            (self.soonest).filter(|(_, _, at)| now.saturating_duration_since(*at) < RATE_FOR);
        if lately.is_none_or(|(o, _, _)| over <= o) {
            self.soonest = Some((over, wire, now));
        }
        if wire < SMALL || over <= 0.0 {
            return;
        }
        let rate = match lately {
            Some((o, w, _)) if over >= 1.5 * o && wire > w => (wire - w) as f64 / (over - o),
            _ => 0.0,
        };
        self.saw(rate.max(wire as f64 / over), now);
    }

    /// Seconds a plaintext byte takes.
    fn per_byte(&self, now: Instant) -> Option<f64> {
        let best = (self.seen.iter())
            .filter(|(_, at)| now.saturating_duration_since(*at) < RATE_FOR)
            .map(|(r, _)| *r)
            .fold(0.0, f64::max);
        (best > 0.0 && self.plain > 0).then_some(self.wire as f64 / self.plain as f64 / best)
    }
}

/// A measurement of what `n` senders move together.
#[derive(Debug)]
struct Window {
    n: usize,
    since: Instant,
    /// Bytes at the end of [`WARM`], once past it.
    warm: Option<(u64, Instant)>,
    /// The one peer its bytes went to; `None` when they went to several.
    to: Option<NodeId>,
    /// [`Queue::moved`] at `since`.
    from: u64,
    /// Time the senders waited for the link.
    blocked: Duration,
}

/// The state of an [`Uplink`], at times its caller gives.
#[derive(Debug, Default)]
pub struct Queue {
    uploads: HashMap<u64, Upload>,
    /// Units placement held back: what they are worth, their bytes, when they last looked.
    wanted: HashMap<u64, (Worth, u64, Instant)>,
    next: u64,
    /// Senders at once now; 0 before the first look.
    limit: usize,
    /// Wire bytes sent, all uploads together.
    moved: u64,
    window: Option<Window>,
    speeds: HashMap<NodeId, Speed>,
    /// When all that was handed over is expected to have arrived.
    drained: Option<Instant>,
    /// Per number of senders, what they moved together and when that was measured.
    rates: HashMap<usize, (f64, Instant)>,
}

impl Queue {
    pub fn limit(&self) -> usize {
        self.limit.max(1)
    }

    /// A unit worth `worth` was placed on peer `to`, with about `left` bytes to send, each
    /// taking `per_byte` seconds.
    pub fn enter(&mut self, worth: Worth, left: u64, per_byte: f64, to: NodeId) -> u64 {
        self.next += 1;
        self.uploads.insert(
            self.next,
            Upload {
                worth,
                left,
                small: 0,
                per_byte,
                wants: false,
                turn: false,
                since: None,
                last: None,
                lingers: None,
                began: None,
                to,
                blobs: HashMap::new(),
                total: 0,
                named: false,
                awaits: HashMap::new(),
            },
        );
        self.next
    }

    pub fn leave(&mut self, id: u64, now: Instant) {
        self.uploads.remove(&id);
        self.grant(now);
    }

    /// Upload `id` is expected to consist of `blobs`, of which its peer lacks about `share`: a
    /// blob another upload to the same peer has under way is not counted again but waited for
    /// ([`Queue::left`]), and that one is worth at least as much as this one now. Returns the
    /// bytes left to this one.
    pub fn lists(&mut self, id: u64, blobs: &[(Digest, u64)], share: f64) -> u64 {
        let Some(me) = self.uploads.get(&id) else {
            return 0;
        };
        let (to, worth, left) = (me.to, me.worth, me.left);
        let (mut own, mut awaits) = (Vec::new(), HashMap::new());
        for (d, size) in blobs {
            let size = (*size as f64 * share) as u64;
            let other = (self.uploads.iter_mut())
                .find(|(i, u)| **i != id && u.to == to && u.blobs.contains_key(d));
            if let Some((_, o)) = other {
                if before(worth.rank(left), o.worth.rank(o.left)).is_lt() {
                    o.worth.critical |= worth.critical;
                    o.worth.saves = o.worth.saves.max(worth.saves);
                }
                awaits.insert(*d, size);
            } else {
                own.push((*d, size));
            }
        }
        let Some(u) = self.uploads.get_mut(&id) else {
            return 0;
        };
        u.sends(&own);
        u.awaits = awaits;
        let small = blobs.iter().map(|(_, size)| *size);
        u.small = SMALL.min(small.filter(|s| *s <= SMALL_BLOB).sum());
        u.left
    }

    /// The peer asks upload `id` for `blobs`: it sends all of them, and what else its unit reads
    /// is there or comes with another upload. One expected to send any of them that hasn't begun
    /// waits for this one instead. Returns the bytes left to this one, and those with what it
    /// waits for.
    pub fn needs(&mut self, id: u64, blobs: &[(Digest, u64)]) -> (u64, u64) {
        let Some(u) = self.uploads.get_mut(&id) else {
            return (0, 0);
        };
        let expected = std::mem::take(&mut u.blobs);
        u.awaits
            .extend(expected.into_iter().map(|(d, (size, _))| (d, size)));
        u.sends(blobs);
        u.named = true;
        let small = blobs.iter().map(|(_, size)| *size);
        u.small = SMALL.min(small.filter(|s| *s <= SMALL_BLOB).sum());
        for (d, _) in blobs {
            u.awaits.remove(d);
        }
        let (to, mut worth) = (u.to, u.worth);
        for (i, o) in &mut self.uploads {
            if *i == id || o.to != to || o.named || o.began.is_some() {
                continue;
            }
            for (d, size) in blobs {
                if o.blobs.remove(d).is_some() {
                    o.left = o.left.saturating_sub(*size);
                    o.awaits.insert(*d, *size);
                    worth.critical |= o.worth.critical;
                    worth.saves = worth.saves.max(o.worth.saves);
                }
            }
        }
        let Some(u) = self.uploads.get_mut(&id) else {
            return (0, 0);
        };
        u.worth = worth;
        let u = &self.uploads[&id];
        let coming = (u.awaits.iter())
            .filter(|(d, _)| self.carriers(id, u).any(|(_, o)| o.until(d).is_some()))
            .fold(0u64, |n, (_, size)| n.saturating_add(*size));
        (u.left, u.left.saturating_add(coming))
    }

    /// The uploads, `id` (`me`) apart, that still send something to its peer.
    fn carriers<'a>(
        &'a self,
        id: u64,
        me: &'a Upload,
    ) -> impl Iterator<Item = (u64, &'a Upload)> + 'a {
        (self.uploads.iter())
            .filter(move |(i, o)| **i != id && o.to == me.to && o.left > 0)
            .map(|(i, o)| (*i, o))
    }

    /// Whether another upload to the same peer has blob `d` under way.
    pub fn elsewhere(&self, id: u64, d: &Digest) -> bool {
        self.uploads.get(&id).is_some_and(|me| {
            (self.uploads.iter()).any(|(i, u)| *i != id && u.to == me.to && u.blobs.contains_key(d))
        })
    }

    /// Whether `id`'s next frame, of `plain` bytes, is of small blobs alone, which wait for no
    /// turn.
    pub fn small(&self, id: u64, plain: u64) -> bool {
        self.uploads.get(&id).is_some_and(|u| plain <= u.small)
    }

    /// Whether `id`, with a frame ready, may send it now.
    pub fn turn(&mut self, id: u64, now: Instant) -> bool {
        let Some(u) = self.uploads.get_mut(&id) else {
            return true;
        };
        u.wants = true;
        u.since.get_or_insert(now);
        let last = *u.last.get_or_insert(now);
        if u.left <= SMALL && !u.turn {
            return true;
        }
        self.grant(now);
        self.uploads[&id].turn || now.saturating_duration_since(last) >= STARVED
    }

    /// Give the turns to the best uploads that want one, after those still on their way.
    fn grant(&mut self, now: Instant) {
        let mut all: Vec<(u64, (bool, f64))> = Vec::new();
        let mut on_way = 0;
        for (i, u) in &mut self.uploads {
            if u.lingers.is_some_and(|t| t <= now) {
                u.lingers = None;
            }
            if u.lingers.is_some() {
                on_way += 1;
            } else if u.wants && (u.turn || u.left > SMALL) {
                all.push((*i, u.rank(now)));
            }
        }
        all.sort_by(|(i, a), (j, b)| before(*a, *b).then(i.cmp(j)));
        let limit = self.limit();
        let free = limit.saturating_sub(on_way);
        for (n, (i, _)) in all.iter().enumerate() {
            if let Some(u) = self.uploads.get_mut(i) {
                u.turn = n < free;
            }
        }
        // Fewer senders than there may be: nothing to learn from what they move.
        if all.len() + on_way < limit {
            self.window = None;
        } else if self.window.as_ref().is_none_or(|w| w.n != limit) {
            self.window = Some(Window {
                n: limit,
                since: now,
                to: None,
                from: self.moved,
                warm: None,
                blocked: Duration::ZERO,
            });
        }
    }

    /// Upload `id` handed over a frame of `plain` bytes, `wire` on the wire, which took until
    /// `now` and `took`.
    pub fn sent(&mut self, id: u64, plain: u64, wire: u64, took: Duration, now: Instant) {
        let start = now.checked_sub(took).unwrap_or(now);
        self.moved += wire;
        let Some(u) = self.uploads.get_mut(&id) else {
            return;
        };
        u.left = u.left.saturating_sub(plain);
        let small = plain <= u.small;
        u.small = u.small.saturating_sub(plain);
        u.last = Some(now);
        // Small blobs sent ahead of a turn yet to come say nothing of how long the rest takes.
        if u.began.is_some() || !small || u.left == 0 {
            u.began.get_or_insert((start, 0)).1 += wire;
        }
        let (to, turn) = (u.to, u.turn);
        let s = self.speeds.entry(to).or_default();
        (s.plain, s.wire) = (s.plain + plain, s.wire + wire);
        if s.wire > 64 << 20 {
            (s.plain, s.wire) = (s.plain / 2, s.wire / 2);
        }
        let packed = s.wire as f64 / s.plain.max(1) as f64;
        let per_byte = self.per_byte(&self.uploads[&id], now);
        let secs = |s: f64| Duration::try_from_secs_f64(s).unwrap_or_default();
        let takes = secs(per_byte * plain as f64);
        // No more is on its way than the buffers hold: the rest went before the sender got to go
        // on, however slow the link was taken to be.
        let most = secs(per_byte * (BUFFERED * self.limit() as u64) as f64 / packed.max(1e-3));
        let drained = self.drained.unwrap_or(start).max(start) + takes;
        self.drained = Some(drained.min(now + most.max(takes)));
        if turn {
            self.watch(to, took, now);
        }
    }

    /// Look at what the senders wait for and move, and set how many there may be.
    fn watch(&mut self, to: NodeId, blocked: Duration, now: Instant) {
        let waiting = (self.uploads.values()).any(|u| u.wants && !u.turn && u.left > SMALL);
        let one = self.uploads.values().all(|u| u.to == to);
        let (limit, moved) = (self.limit(), self.moved);
        let Some(w) = self.window.as_mut() else {
            return;
        };
        w.blocked += blocked;
        w.to = one.then_some(to);
        let over = now.saturating_duration_since(w.since);
        if over >= WATCH && moved - w.from >= BUFFERED && w.blocked < over.mul_f64(0.5 * w.n as f64)
        {
            if waiting {
                self.set(limit + 1);
            }
            return;
        }
        if over < WARM {
            return;
        }
        let (from, at) = *w.warm.get_or_insert((moved, now));
        let over = now.saturating_duration_since(at);
        if over < MEASURE {
            return;
        }
        let rate = (moved - from) as f64 / over.as_secs_f64();
        let full = w.blocked
            >= now
                .saturating_duration_since(w.since)
                .mul_f64(0.5 * w.n as f64);
        if let Some(to) = w.to {
            // The senders waited for the link: it moves so much now, whatever was seen before.
            // Else it had time to spare, and moves at least so much.
            let s = self.speeds.entry(to).or_default();
            if full {
                s.seen.retain(|(_, t)| *t >= at);
            }
            s.saw(rate, now);
        }
        self.rates.insert(limit, (rate, now));
        self.rates
            .retain(|_, (_, at)| now.saturating_duration_since(*at) < RATE_FOR);
        let best = self.rates.values().map(|r| r.0).fold(0.0, f64::max);
        let fewest = (self.rates.iter())
            .filter(|(_, (r, _))| r * GAIN >= best)
            .map(|(n, _)| *n)
            .min()
            .unwrap_or(1);
        let unknown = |n: &usize| !self.rates.contains_key(n);
        // One fewer, or one more, that wasn't tried lately is tried next.
        let next = (Some(fewest - 1).filter(|n| *n > 0 && unknown(n)))
            .or(Some(fewest + 1).filter(|n| waiting && unknown(n)))
            .unwrap_or(fewest);
        self.set(next);
    }

    fn set(&mut self, limit: usize) {
        self.limit = limit.clamp(1, MOST);
        self.window = None;
    }

    /// Upload `id` has nothing to send for now; `arrived`: the peer has all of it. If not, its
    /// frames may still wait in the sockets' buffers: it keeps its turn while they are taken to.
    pub fn rests(&mut self, id: u64, arrived: bool, now: Instant) {
        let drained = self.drained;
        let Some(u) = self.uploads.get_mut(&id) else {
            return;
        };
        let turn = u.turn;
        u.wants = false;
        u.turn = false;
        u.last = None;
        if !arrived {
            let known =
                u.per_byte > 0.0 || self.speeds.get(&u.to).is_some_and(|s| !s.seen.is_empty());
            u.lingers = if !turn || u.began.is_none() {
                None
            } else if known {
                drained.and_then(|t| t.checked_sub(LEAD))
            } else {
                Some(now + UNKNOWN)
            };
        } else {
            u.lingers = None;
            u.left = 0;
            u.total = 0;
            let came = std::mem::take(&mut u.blobs);
            // Before the peer named what it lacks, others may have been asked for some.
            if !u.named {
                u.awaits
                    .extend(came.iter().map(|(d, (size, _))| (*d, *size)));
            }
            let (to, began, named) = (u.to, u.began.take(), u.named);
            if named {
                for o in self.uploads.values_mut().filter(|o| o.to == to) {
                    o.awaits.retain(|d, _| !came.contains_key(d));
                }
            }
            if let Some((at, wire)) = began {
                // Others may have shared the link meanwhile: at least this much.
                let over = now.saturating_duration_since(at).as_secs_f64();
                self.speeds.entry(to).or_default().arrived(wire, over, now);
            }
            if !self.uploads.values().any(|u| u.began.is_some()) {
                self.drained = None;
            }
        }
        self.grant(now);
    }

    /// Wire bytes per second the link to `to` moved lately, if that was seen.
    pub fn speed(&self, to: NodeId, now: Instant) -> Option<f64> {
        let s = self.speeds.get(&to)?;
        let per_byte = s.per_byte(now)?;
        Some(s.wire as f64 / s.plain as f64 / per_byte)
    }

    /// Seconds a plaintext byte of `u` takes: as seen lately, else as learned.
    fn per_byte(&self, u: &Upload, now: Instant) -> f64 {
        let seen = self.speeds.get(&u.to).and_then(|s| s.per_byte(now));
        seen.unwrap_or(u.per_byte)
    }

    /// Bytes upload `id` still has to send, and how long until all its unit reads is there: that,
    /// behind the uploads before it, and what others bring of it. Nothing once next to nothing is
    /// on its way.
    pub fn left(&self, id: u64, now: Instant) -> (u64, Duration) {
        let Some(u) = self.uploads.get(&id) else {
            return (0, Duration::ZERO);
        };
        let takes = |i: u64, o: &Upload, bytes: u64| {
            if bytes <= SMALL {
                return Duration::ZERO;
            }
            let own = bytes as f64 * self.per_byte(o, now);
            let own = Duration::try_from_secs_f64(own).unwrap_or(Duration::MAX);
            own.saturating_add(self.before(Some(i), o.rank(now), now))
        };
        let others = (self.carriers(id, u))
            .filter_map(|(i, o)| {
                let last = u.awaits.keys().filter_map(|d| o.until(d)).max()?;
                Some(takes(i, o, last))
            })
            .max()
            .unwrap_or_default();
        (u.left, takes(id, u, u.left).max(others))
    }

    /// How long the uploads that go before one worth `worth` with `left` bytes, not entered
    /// yet, take.
    pub fn ahead(&self, worth: Worth, left: u64, now: Instant) -> Duration {
        self.before(None, worth.rank(left), now)
    }

    /// How long the uploads that go before one at place `mine` (`id`, if it entered) take.
    fn before(&self, id: Option<u64>, mine: (bool, f64), now: Instant) -> Duration {
        let secs: f64 = (self.uploads.iter())
            .filter(|(i, u)| Some(**i) != id && u.left > 0)
            .filter(|(_, u)| before(u.rank(now), mine).is_le())
            .map(|(_, u)| u.left as f64 * self.per_byte(u, now))
            .sum();
        Duration::try_from_secs_f64(secs).unwrap_or(Duration::MAX)
    }

    /// Whether a unit with `bytes` to send may be placed over this uplink now: as many are
    /// under way as send at once and one more, being prepared.
    pub fn quiet(&self, bytes: u64, now: Instant) -> bool {
        bytes <= SMALL || self.room(None, now) > 0
    }

    /// How many more may be placed: one worth `rank` passes the uploads worth less, though no
    /// more than [`PASSING`] of them wait on for others.
    fn room(&self, rank: Option<(bool, f64)>, now: Instant) -> usize {
        let busy: Vec<(f64, bool)> = (self.uploads.values())
            .filter(|u| u.left > SMALL)
            .map(|u| {
                let first = rank.is_none_or(|r| before(u.rank(now), r).is_le());
                (u.left as f64 * self.per_byte(u, now), first)
            })
            .collect();
        let known = busy.iter().all(|(s, _)| *s > 0.0);
        if known && busy.iter().map(|(s, _)| s).sum::<f64>() < SOON.as_secs_f64() {
            return MOST;
        }
        let first = busy.iter().filter(|(_, first)| *first).count();
        let most = self.limit() + 1;
        (most.saturating_sub(first)).min((most + PASSING).saturating_sub(busy.len()))
    }

    /// [`Queue::quiet`] for unit `id` ([`Uplink::wants`]) worth `worth`, and no unit held back
    /// here is worth more. If not, it counts among those from now on.
    pub fn place(&mut self, id: u64, worth: Worth, bytes: u64, now: Instant) -> bool {
        if bytes <= SMALL {
            return true;
        }
        self.wanted
            .retain(|_, (_, _, at)| now.saturating_duration_since(*at) < WANTED_FOR);
        let mine = worth.rank(bytes);
        let better = (self.wanted.iter())
            .filter(|(i, (w, b, _))| **i != id && before(w.rank(*b), mine).is_lt())
            .count();
        if better < self.room(Some(mine), now) {
            self.wanted.remove(&id);
            return true;
        }
        self.wanted.insert(id, (worth, bytes, now));
        false
    }
}

/// One uplink's [`Queue`], shared by the jobs that send over it.
#[derive(Debug, Default)]
pub struct Uplink {
    q: Mutex<Queue>,
    moved: Condvar,
}

impl Uplink {
    fn lock(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.q.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// [`Queue::ahead`] for a unit not placed yet.
    pub fn ahead(&self, worth: Worth, left: u64) -> Duration {
        self.lock().ahead(worth, left, Instant::now())
    }

    /// [`Queue::quiet`].
    pub fn quiet(&self, bytes: u64) -> bool {
        self.lock().quiet(bytes, Instant::now())
    }

    /// Uploads at once now, and those with inputs still to send.
    pub fn busy(&self) -> (usize, usize) {
        let g = self.lock();
        let n = g.uploads.values().filter(|u| u.left > SMALL).count();
        (g.limit(), n)
    }
}

/// How long the way out to an address is taken to stay the same.
const WAY_FOR: Duration = Duration::from_secs(10);

/// What two peers share when they are reached over the same uplink.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Out {
    /// The address this machine sends from, and the kind of route.
    From(IpAddr, &'static str),
    /// This machine itself, or no address known: each peer its own.
    Own(NodeId),
}

/// This machine's uplinks, by what peers share.
#[derive(Debug, Default)]
pub struct Uplinks(Mutex<Known>);

#[derive(Debug, Default)]
struct Known {
    links: HashMap<Out, Arc<Uplink>>,
    ways: HashMap<SocketAddr, (Out, Instant)>,
}

impl Uplinks {
    /// The uplink to peer `node`, reached at `at`.
    pub fn to(&self, node: NodeId, at: Option<(SocketAddr, Route)>) -> Arc<Uplink> {
        let mut g = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let out = match at {
            Some((a, r)) if !a.ip().is_loopback() => {
                let known = (g.ways.get(&a)).filter(|(_, t)| t.elapsed() < WAY_FOR);
                match known {
                    Some((o, _)) => *o,
                    None => {
                        let o = sends_from(a).map_or(Out::Own(node), |ip| Out::From(ip, r.key()));
                        g.ways.insert(a, (o, Instant::now()));
                        o
                    }
                }
            }
            _ => Out::Own(node),
        };
        g.links.entry(out).or_default().clone()
    }
}

/// The address this machine would send to `to` from (a datagram socket's, which sends nothing
/// to find out).
fn sends_from(to: SocketAddr) -> Option<IpAddr> {
    let any: SocketAddr = if to.is_ipv4() {
        ([0, 0, 0, 0], 0).into()
    } else {
        ([0u16; 8], 0).into()
    };
    let s = UdpSocket::bind(any).ok()?;
    s.connect(to).ok()?;
    Some(s.local_addr().ok()?.ip()).filter(|ip| !ip.is_unspecified())
}

/// A unit that placement may hold back for the link; dropped, it no longer is.
#[derive(Debug)]
pub struct Wanting {
    id: u64,
    at: Mutex<Option<Arc<Uplink>>>,
}

impl Default for Wanting {
    fn default() -> Wanting {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Wanting {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            at: Mutex::new(None),
        }
    }
}

impl Wanting {
    /// [`Queue::place`] over `up`.
    pub fn place(&self, up: &Arc<Uplink>, worth: Worth, bytes: u64) -> bool {
        let ok = up.lock().place(self.id, worth, bytes, Instant::now());
        let mut at = self.at.lock().unwrap_or_else(|p| p.into_inner());
        let old = std::mem::replace(&mut *at, (!ok).then(|| up.clone()));
        if let Some(o) = old.filter(|o| ok || !Arc::ptr_eq(o, up)) {
            o.lock().wanted.remove(&self.id);
        }
        ok
    }
}

impl Drop for Wanting {
    fn drop(&mut self) {
        let at = self.at.get_mut().unwrap_or_else(|p| p.into_inner());
        if let Some(up) = at.take() {
            up.lock().wanted.remove(&self.id);
        }
    }
}

/// A job's place in the queue of an [`Uplink`]; dropped, it leaves.
#[derive(Debug)]
pub struct Sending {
    up: Arc<Uplink>,
    id: u64,
}

impl Sending {
    /// [`Queue::enter`].
    pub fn enter(up: &Arc<Uplink>, worth: Worth, left: u64, per_byte: f64, to: NodeId) -> Sending {
        let id = up.lock().enter(worth, left, per_byte, to);
        Sending { up: up.clone(), id }
    }

    /// [`Queue::lists`].
    pub fn lists(&self, blobs: &[(Digest, u64)], share: f64) -> u64 {
        self.up.lock().lists(self.id, blobs, share)
    }

    /// [`Queue::needs`].
    pub fn needs(&self, blobs: &[(Digest, u64)]) -> (u64, u64) {
        self.up.lock().needs(self.id, blobs)
    }

    /// [`Queue::elsewhere`].
    pub fn elsewhere(&self, d: &Digest) -> bool {
        self.up.lock().elsewhere(self.id, d)
    }

    /// [`Queue::turn`] for a frame of `plain` bytes, waiting up to `most` for it.
    pub fn turn(&self, plain: u64, most: Duration) -> bool {
        let until = Instant::now() + most;
        let mut g = self.up.lock();
        if g.small(self.id, plain) {
            return true;
        }
        loop {
            let now = Instant::now();
            if g.turn(self.id, now) {
                return true;
            }
            if now >= until {
                return false;
            }
            g = (self.up.moved.wait_timeout(g, until - now))
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }

    /// [`Queue::sent`].
    pub fn sent(&self, plain: u64, wire: u64, took: Duration) {
        (self.up.lock()).sent(self.id, plain, wire, took, Instant::now());
        self.up.moved.notify_all();
    }

    /// [`Queue::rests`].
    pub fn rests(&self, arrived: bool) {
        self.up.lock().rests(self.id, arrived, Instant::now());
        self.up.moved.notify_all();
    }

    /// [`Queue::speed`] of the link to its peer.
    pub fn speed(&self) -> Option<f64> {
        let g = self.up.lock();
        g.speed(g.uploads.get(&self.id)?.to, Instant::now())
    }

    /// [`Queue::left`].
    pub fn left(&self) -> (u64, Duration) {
        self.up.lock().left(self.id, Instant::now())
    }

    /// Units are held back for this uplink.
    pub fn wanted(&self) -> bool {
        !self.up.lock().wanted.is_empty()
    }
}

impl Drop for Sending {
    fn drop(&mut self) {
        self.up.lock().leave(self.id, Instant::now());
        self.up.moved.notify_all();
    }
}

#[cfg(test)]
mod sim;

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1_000_000;

    fn worth(saves: f64) -> Worth {
        Worth {
            critical: false,
            saves,
        }
    }

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    /// One upload at a time: the one that saves most per byte still to send first, a critical
    /// one before any, and a better one passes at the next frame. What is nearly nothing never
    /// waits.
    #[test]
    fn the_best_upload_goes_and_a_better_one_passes() {
        let t0 = Instant::now();
        let mut q = Queue::default();
        let big = q.enter(worth(50.0), 200 * MB, 1e-6, [1; 16]);
        assert!(q.turn(big, t0));
        let small = q.enter(worth(5.0), MB, 1e-6, [1; 16]);
        assert!(q.turn(small, t0), "more saved per byte");
        assert!(!q.turn(big, t0), "the large one lets it pass");
        let critical = q.enter(
            Worth {
                critical: true,
                saves: 0.5,
            },
            100 * MB,
            1e-6,
            [1; 16],
        );
        assert!(q.turn(critical, t0));
        assert!(!q.turn(small, t0));
        let tiny = q.enter(worth(0.0), SMALL, 1e-6, [1; 16]);
        assert!(q.turn(tiny, t0), "next to nothing never waits");
        assert!(q.turn(critical, t0), "and takes no turn");
        q.leave(critical, t0);
        assert!(q.turn(small, t0));
        q.sent(small, MB, MB, Duration::ZERO, t0);
        q.rests(small, false, t0);
        assert!(!q.turn(big, t0), "not there yet, as far as is known");
        q.rests(small, true, at(t0, 500));
        assert!(q.turn(big, at(t0, 500)), "the peer answered");
    }

    /// What the sockets' buffers took in is still on its way: at the speed seen, the next upload
    /// starts shortly before it has arrived.
    #[test]
    fn the_next_upload_waits_for_the_link_not_the_buffers() {
        let t0 = Instant::now();
        let mut q = Queue::default();
        let first = q.enter(worth(1.0), 3 * MB, 1e-6, [1; 16]);
        let second = q.enter(worth(1.0), 3 * MB, 1e-6, [1; 16]);
        assert!(q.turn(first, t0) && !q.turn(second, t0));
        q.sent(first, 3 * MB, 3 * MB, Duration::from_millis(5), at(t0, 5));
        q.rests(first, false, at(t0, 5));
        assert!(!q.turn(second, at(t0, 2600)));
        assert!(q.turn(second, at(t0, 2750)));
        // 3 MB in 3.1 s: that much is known now.
        q.rests(first, true, at(t0, 3100));
        let speed = q.speed([1; 16], at(t0, 3100)).unwrap();
        assert!((0.95e6..1.0e6).contains(&speed), "{speed}");
    }

    /// An upload that keeps being passed gets a frame every [`STARVED`].
    #[test]
    fn no_upload_starves() {
        let t0 = Instant::now();
        let mut q = Queue::default();
        let big = q.enter(worth(1.0), 200 * MB, 1e-6, [1; 16]);
        let other = q.enter(worth(1000.0), 100 * MB, 1e-6, [1; 16]);
        assert!(q.turn(other, t0));
        assert!(!q.turn(big, t0));
        assert!(!q.turn(big, at(t0, 9_900)));
        assert!(q.turn(big, at(t0, 10_000)));
        q.sent(big, MB, MB, Duration::from_millis(400), at(t0, 10_400));
        assert!(!q.turn(big, at(t0, 10_400)), "one frame");
        assert!(q.turn(big, at(t0, 20_400)));
    }

    /// One passed for [`OVERDUE`] goes until it is done, whatever better ones come; of two such,
    /// the older.
    #[test]
    fn an_overdue_upload_is_passed_no_more() {
        let t0 = Instant::now();
        let mut q = Queue::default();
        let old = q.enter(worth(1.0), 60 * MB, 1e-6, [1; 16]);
        assert!(q.turn(old, t0));
        let late = q.enter(worth(1.0), 60 * MB, 1e-6, [1; 16]);
        let mut now = t0;
        for s in 1..45 {
            now = at(t0, s * 1000);
            let better = q.enter(worth(100.0), 5 * MB, 1e-6, [1; 16]);
            if s == 5 {
                assert!(!q.turn(late, now));
            }
            assert_eq!(q.turn(better, now), s < 30, "{s} s");
            assert!(s < 30 || q.turn(old, now), "{s} s");
            q.leave(better, now);
        }
        q.sent(old, 60 * MB, 60 * MB, Duration::ZERO, now);
        q.rests(old, true, now);
        let better = q.enter(worth(100.0), 5 * MB, 1e-6, [1; 16]);
        assert!(q.turn(late, now));
        assert!(before(q.uploads[&late].rank(now), q.uploads[&better].rank(now)).is_lt());
    }

    /// The link is taken to be busy for as long as the buffers take to drain, not for all that
    /// was ever sent while some upload was open: that sum drifts off, and the link stood idle.
    #[test]
    fn a_link_thought_slow_is_not_left_idle() {
        let t0 = Instant::now();
        let mut q = Queue::default();
        let _open = q.enter(worth(1.0), 200 * MB, 1e-6, [1; 16]);
        let first = q.enter(worth(90.0), 60 * MB, 1e-6, [1; 16]);
        let next = q.enter(worth(50.0), 60 * MB, 1e-6, [1; 16]);
        for i in 1..=60 {
            let now = at(t0, i * 100);
            assert!(q.turn(first, now));
            q.sent(first, MB, MB, Duration::from_millis(1), now);
        }
        q.rests(first, false, at(t0, 6000));
        assert!(!q.turn(next, at(t0, 6100)), "in the buffers");
        assert!(q.turn(next, at(t0, 6000 + 4200)));
    }

    /// Runs `q` over a link of `rate` bytes per second of which one sender gets at most `each`,
    /// with ten uploads always waiting, for `secs`; the most that sent at once at the end.
    fn settle(q: &mut Queue, rate: f64, each: f64, secs: u64) -> usize {
        let t0 = Instant::now();
        let ids: Vec<u64> = (0..10)
            .map(|_| q.enter(worth(1.0), u64::MAX / 4, 1e-6, [1; 16]))
            .collect();
        let mut seen = vec![];
        for tick in 0..secs * 10 {
            let now = at(t0, tick * 100);
            let on: Vec<u64> = ids.iter().copied().filter(|i| q.turn(*i, now)).collect();
            // Only those with a turn: the starved ones get a frame now and then.
            let n = on.len().min(q.limit()).max(1);
            let got = (rate / n as f64).min(each) / 10.0;
            // A sender waits for the link as far as it could hand over more.
            let blocked = Duration::from_millis(if each < 1e12 || rate < 1e9 { 95 } else { 5 });
            for i in on.iter().take(n) {
                q.sent(*i, got as u64, got as u64, blocked, now);
            }
            if tick >= secs * 10 - 20 {
                seen.push(q.limit());
            }
        }
        for i in ids {
            q.leave(i, at(t0, secs * 1000));
        }
        seen[0]
    }

    /// One upload fills a slow link, so one goes at a time; where one can't fill it, as many go
    /// as raise what all move together; where the link hardly holds a sender up, more go.
    #[test]
    fn as_many_send_as_fill_the_link() {
        // At 45 s a try of one more has ended.
        assert_eq!(settle(&mut Queue::default(), 2.7e6, 1e12, 45), 1);
        let n = settle(&mut Queue::default(), 40e6, 10e6, 45);
        assert!((4..=5).contains(&n), "{n}");
        assert!(settle(&mut Queue::default(), 5e9, 1e12, 5) >= 4);
    }

    /// A link that turns out slower than was learned, or that nothing was known of, is taken as
    /// it is now.
    #[test]
    fn the_link_as_it_is_now_counts() {
        let t0 = Instant::now();
        let mut q = Queue::default();
        let id = q.enter(worth(1.0), 100 * MB, 0.0, [1; 16]);
        assert_eq!(q.left(id, t0), (100 * MB, Duration::ZERO), "not known");
        assert!(q.turn(id, t0));
        for s in 0..6 {
            q.sent(
                id,
                4 * MB,
                4 * MB,
                Duration::from_secs(2),
                at(t0, 2000 * (s + 1)),
            );
        }
        let (left, takes) = q.left(id, at(t0, 12_000));
        assert_eq!((left, takes.as_secs()), (76 * MB, 38));
    }

    /// What is taken for the speed of a link of `rate` with a round trip of 100 ms after 30 s of
    /// units with `bytes` to send each, two placed at a time, every tenth with next to nothing.
    fn seen_speed(rate: f64, bytes: u64) -> f64 {
        const RTT: u64 = 100;
        let t0 = Instant::now();
        let mut q = Queue::default();
        // Each unit: its id, its bytes, when its peer's answer lets it send, when its last byte
        // is answered.
        let mut on: Vec<(u64, u64, u64, Option<u64>)> = Vec::new();
        let mut placed = 0;
        let mut free = 0.0;
        for ms in (0..30_000).step_by(10) {
            let now = at(t0, ms);
            on.retain(|(id, _, _, done)| {
                let there = done.is_some_and(|d| d <= ms);
                if there {
                    q.rests(*id, true, now);
                    q.leave(*id, now);
                }
                !there
            });
            while on.len() < 2 {
                let bytes = if placed % 10 == 0 { 20_000 } else { bytes };
                placed += 1;
                let id = q.enter(worth(1.0), bytes, 1.0 / 0.8e6, [1; 16]);
                on.push((id, bytes, ms + RTT, None));
            }
            for (id, bytes, may, done) in &mut on {
                if done.is_none() && *may <= ms && q.turn(*id, now) {
                    free = f64::max(free, ms as f64) + *bytes as f64 / rate * 1e3;
                    q.sent(*id, *bytes, *bytes, Duration::from_millis(1), now);
                    q.rests(*id, false, now);
                    *done = Some(free as u64 + RTT);
                }
            }
        }
        q.speed([1; 16], at(t0, 30_000)).unwrap()
    }

    /// Small uploads show what the link moves, not how long the peer's answers take: a large
    /// unit's time is judged by it.
    #[test]
    fn small_uploads_show_the_links_speed() {
        for bytes in [MB / 2, MB, 2 * MB, 4 * MB] {
            let speed = seen_speed(6.5e6, bytes);
            println!("{bytes}: {speed:.0}");
            assert!((5.5e6..7.5e6).contains(&speed), "{bytes}: {speed}");
        }
    }

    /// A blob two units need is counted once, and the unit sending it is worth what the one
    /// waiting for it is.
    #[test]
    fn a_shared_blob_counts_once() {
        let t0 = Instant::now();
        let mut q = Queue::default();
        let (a, b, c) = ([1u8; 32], [2u8; 32], [3u8; 32]);
        let first = q.enter(worth(1.0), 0, 1e-6, [1; 16]);
        assert_eq!(q.lists(first, &[(a, 50 * MB), (b, 10 * MB)], 1.0), 60 * MB);
        let second = q.enter(worth(90.0), 0, 1e-6, [1; 16]);
        assert_eq!(q.lists(second, &[(a, 50 * MB), (c, 5 * MB)], 1.0), 5 * MB);
        assert!(q.elsewhere(second, &a) && !q.elsewhere(second, &c));
        let other = q.enter(worth(30.0), 60 * MB, 1e-6, [1; 16]);
        assert!(q.turn(first, t0) && !q.turn(other, t0));
        let elsewhere = q.enter(worth(1.0), 0, 1e-6, [2; 16]);
        assert_eq!(
            q.lists(elsewhere, &[(a, 50 * MB)], 1.0),
            50 * MB,
            "another peer needs its own"
        );
        // The peer has it: nobody is sending it any more.
        q.rests(first, true, t0);
        assert!(!q.elsewhere(second, &a));
    }

    /// A unit whose inputs another upload brings can't start before they are there, though it
    /// sends nothing itself; if that upload is given up, it has them to send.
    #[test]
    fn a_unit_waits_for_what_another_sends() {
        let t0 = Instant::now();
        let secs = |(_, d): (u64, Duration)| d.as_secs_f64().round() as u64;
        let mut q = Queue::default();
        let (a, b, c) = ([1u8; 32], [2u8; 32], [3u8; 32]);
        let (to, all) = ([1; 16], [(a, 50 * MB), (b, 10 * MB), (c, 40 * MB)]);
        let first = q.enter(worth(1.0), 0, 1e-6, to);
        q.lists(first, &all, 1.0);
        assert_eq!(q.needs(first, &all), (100 * MB, 100 * MB));
        let second = q.enter(worth(1.0), 0, 1e-6, to);
        assert_eq!(q.lists(second, &[(a, 50 * MB), (b, 10 * MB)], 1.0), 0);
        assert_eq!(secs(q.left(second, t0)), 60, "both blobs have to come");
        assert_eq!(q.needs(second, &[]), (0, 60 * MB), "they still have to");
        assert_eq!(secs(q.left(second, t0)), 60);
        q.sent(first, 50 * MB, 50 * MB, Duration::ZERO, t0);
        assert_eq!(secs(q.left(second, t0)), 10, "one came");
        q.sent(first, 10 * MB, 10 * MB, Duration::ZERO, t0);
        assert_eq!(q.left(second, t0), (0, Duration::ZERO), "both did");
        assert_eq!(secs(q.left(first, t0)), 40);

        let third = q.enter(worth(1.0), 0, 1e-6, to);
        assert_eq!(q.lists(third, &[(c, 40 * MB)], 1.0), 0);
        q.needs(third, &[]);
        assert_eq!(secs(q.left(third, t0)), 40);
        q.leave(first, t0);
        assert_eq!(q.left(third, t0), (0, Duration::ZERO));
        assert_eq!(q.needs(third, &[(c, 40 * MB)]), (40 * MB, 40 * MB));
        assert_eq!(secs(q.left(third, t0)), 40, "it is asked for it now");
    }

    /// The peer asks whichever job came first for a blob two units need: that one sends it,
    /// whatever was expected here, and the other waits.
    #[test]
    fn the_upload_asked_for_a_blob_sends_it() {
        let t0 = Instant::now();
        let mut q = Queue::default();
        let (a, b) = ([1u8; 32], [2u8; 32]);
        let first = q.enter(worth(9.0), 0, 1e-6, [1; 16]);
        assert_eq!(q.lists(first, &[(b, 5 * MB), (a, 50 * MB)], 1.0), 55 * MB);
        let second = q.enter(worth(1.0), 0, 1e-6, [1; 16]);
        assert_eq!(q.lists(second, &[(a, 50 * MB)], 1.0), 0);
        assert_eq!(q.needs(second, &[(a, 50 * MB)]).0, 50 * MB);
        assert_eq!(q.left(first, t0).0, 5 * MB);
        assert!(q.elsewhere(first, &a) && !q.elsewhere(second, &a));
        q.rests(first, true, t0);
        assert_eq!(q.needs(first, &[(b, 5 * MB)]), (5 * MB, 55 * MB));
        assert!(q.left(first, t0).1 >= Duration::from_secs(50));
        // It came: nothing is waited for any more.
        q.rests(second, true, t0);
        assert_eq!(q.left(first, t0).1.as_secs(), 5);
    }

    /// A small blob goes at once, whatever is before its unit: the unit before may wait for it.
    /// The rest of the unit's bytes wait their turn.
    #[test]
    fn a_small_blob_never_waits_behind_the_unit_that_needs_it() {
        let t0 = Instant::now();
        let mut q = Queue::default();
        let (a, b, shared) = ([1u8; 32], [2u8; 32], [3u8; 32]);
        let first = q.enter(worth(2.0), 0, 0.0, [1; 16]);
        let second = q.enter(worth(1.0), 0, 0.0, [1; 16]);
        // The peer asked the second for the shared one.
        q.lists(first, &[(a, 3 * MB)], 1.0);
        q.lists(second, &[(shared, 57), (b, 3 * MB)], 1.0);
        assert!(q.turn(first, t0));
        q.sent(first, 3 * MB, 3 * MB, Duration::ZERO, t0);
        q.rests(first, false, t0);
        assert!(q.small(second, 57), "the first cannot start without it");
        assert!(!q.small(second, 3 * MB), "a large one waits its turn");
        q.sent(second, 57, 98, Duration::ZERO, t0);
        assert!(!q.small(second, 57));
        assert!(!q.turn(second, t0), "the first is on its way still");
        q.rests(first, true, at(t0, 3100));
        assert!(q.turn(second, at(t0, 3100)));
    }

    /// Placement: one upload under way and one prepared; the third unit stays, unless it is worth
    /// more than they are or has nothing to send. Once there is room, the unit worth most
    /// goes, and one that left no longer counts. A backlog of under a second holds nobody.
    #[test]
    fn placement_keeps_one_ahead() {
        let t0 = Instant::now();
        let mut q = Queue::default();
        let a = q.enter(worth(1.0), 20 * MB, 4e-7, [1; 16]);
        assert!(q.place(1, worth(1.0), 20 * MB, t0));
        let _b = q.enter(worth(1.0), 20 * MB, 4e-7, [1; 16]);
        assert!(!q.place(2, worth(0.8), 20 * MB, t0));
        assert!(!q.place(3, worth(0.9), 20 * MB, t0));
        assert!(q.place(7, worth(1.0), MB, t0), "a small one passes them");
        assert!(q.place(4, worth(0.0), SMALL, t0));
        assert_eq!(q.ahead(worth(1.0), 20 * MB, t0).as_secs(), 16);
        q.leave(a, t0);
        assert!(!q.place(2, worth(0.8), 20 * MB, t0), "3 is worth more");
        assert!(q.place(3, worth(0.9), 20 * MB, t0));
        assert!(q.place(2, worth(0.8), 20 * MB, t0));
        let mut fast = Queue::default();
        for _ in 0..6 {
            fast.enter(worth(1.0), 5 * MB, 1e-8, [1; 16]);
        }
        assert!(fast.place(1, worth(1.0), 20 * MB, t0));
    }
}
