//! What a job on a peer is expected to cost, learned from the jobs it ran: a fixed cost per
//! job (the job's view, the round trips), the bandwidth its bytes move at on
//! the wire, and its speed against this machine (its compile time over this machine's for the
//! same class of unit). A job is then expected to finish there in
//! `fixed + bytes / rate + compile here × speed`, where the rate is what the wire's bandwidth
//! gives plaintext bytes: as measured on the inputs sent, else at the level a transfer would
//! pick ([`crate::remote::xfer`]). The bandwidth is the link's, all uploads together
//! ([`crate::remote::uplink`]), so the uploads ahead of a job are counted once, as time, and
//! not again as a slower link. The fixed cost and the bandwidth are
//! learned per link ([`Route`]), and those of the link new jobs dial first are used; the speed
//! is the machine's. A link new jobs start to use with no cost of its own measured starts from
//! the costs of the link used before it (else of another), until its own first job replaces
//! them.

use crate::remote::paths::Way;
use crate::remote::transport::Route;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// What a job costs beyond its compile when nothing was measured for long: a measurement
/// decays toward this (the measured view cost was 0.3-0.6 s).
pub const OVERHEAD_PRIOR: Duration = Duration::from_millis(400);

/// Without a new sample, a measured fixed cost's distance to [`OVERHEAD_PRIOR`] halves this
/// often.
pub const OVERHEAD_HALF_LIFE: Duration = Duration::from_secs(600);

/// A job that moved at least this many bytes measures the bandwidth; a smaller one measures
/// the fixed cost.
pub const BANDWIDTH_MIN_BYTES: u64 = 1 << 20;

/// The speed is kept within this factor either way.
const SPEED_CLAMP: f64 = 8.0;

/// One job counts for at most this many times the speed known, either way: a class's time here
/// may be from a much smaller version of its crate, or from a much busier moment.
const SPEED_JUMP: f64 = 4.0;

/// Without a new sample, how much slower than this machine a peer was measured halves this often
/// (as a power). No job goes to one that looks slow, so nothing else would show it is no longer
/// busy.
const SPEED_HALF_LIFE: Duration = Duration::from_secs(600);

/// The weight the sums of earlier jobs keep at each new one: the speed follows the last few
/// dozen jobs, the longest weighing most.
const SUM_DECAY: f64 = 0.95;

/// [`SUM_DECAY`] of a link's bandwidth, which moves faster: the last few transfers.
const LINK_DECAY: f64 = 0.8;

/// How long a link's bandwidth as its uploads measured it goes before what other transfers
/// over the way showed.
const MOVED_FRESH: Duration = Duration::from_secs(300);

/// One job counts for at most this many times the fixed cost known: time in the peer's queue
/// is in it too.
const FIXED_JUMP: f64 = 4.0;

/// A job that moved this much has its bytes' time taken off its fixed cost.
const TIMED_MIN_BYTES: u64 = 64 << 10;

/// Fixed cost `v`, measured `age` ago, decayed toward [`OVERHEAD_PRIOR`] with half-life
/// [`OVERHEAD_HALF_LIFE`].
pub fn decayed(v: Duration, age: Duration) -> Duration {
    let f = 0.5f64.powf(age.as_secs_f64() / OVERHEAD_HALF_LIFE.as_secs_f64());
    let p = OVERHEAD_PRIOR.as_secs_f64();
    Duration::from_secs_f64((p + (v.as_secs_f64() - p) * f).max(0.0))
}

/// A moving average with a quarter weight for the newest sample.
fn fold(old: Option<f64>, new: f64) -> f64 {
    old.map_or(new, |o| (o * 3.0 + new) / 4.0)
}

/// What jobs over one link to a peer cost beyond their compile.
#[derive(Debug, Default, Clone)]
struct LinkCosts {
    /// The fixed cost per job and when it was last fed.
    fixed: Option<(Duration, Instant)>,
    /// Bytes moved and the seconds that took, over the large jobs (decayed sums).
    moved: Option<(f64, f64)>,
    /// When a transfer here last measured `moved`.
    moved_at: Option<Instant>,
    /// Plaintext bytes of the inputs sent, and what they took on the wire (decayed sums).
    packed: Option<(f64, f64)>,
    /// Plaintext bytes per second outputs came back at, since some came far too slowly, and
    /// when: a link may carry far less one way than the other.
    back: Option<(f64, Instant)>,
    /// `fixed` came from another link: the first one measured here replaces it.
    fixed_seeded: bool,
    /// `moved` came from another link: the first one measured here replaces it.
    moved_seeded: bool,
}

/// One peer's learned costs.
#[derive(Debug, Clone)]
pub struct PeerModel {
    /// Per link the jobs took.
    links: BTreeMap<Route, LinkCosts>,
    /// The link new jobs dial first.
    route: Route,
    /// Compile seconds there and the same classes' seconds here (decayed sums): its speed is
    /// their ratio, so a long compile weighs more than a short one. With when it was last fed.
    compiled: Option<((f64, f64), Instant)>,
    /// Compile seconds there and the seconds beyond them, its bytes' time left out (decayed
    /// sums).
    spent: Option<(f64, f64)>,
}

impl Default for PeerModel {
    fn default() -> PeerModel {
        PeerModel {
            links: BTreeMap::new(),
            route: Route::Local,
            compiled: None,
            spent: None,
        }
    }
}

/// `old` decayed by `keep`, plus `(a, b)`.
fn add(old: Option<(f64, f64)>, keep: f64, a: f64, b: f64) -> (f64, f64) {
    let (x, y) = old.unwrap_or((0.0, 0.0));
    (x * keep + a, y * keep + b)
}

/// Plaintext bytes a job moves.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Moves {
    /// Inputs sent.
    pub up: u64,
    /// Outputs brought back.
    pub down: u64,
}

/// What a job on a peer is expected to take.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Finish {
    /// From placing it to its outputs here.
    pub time: Duration,
    /// Of `time`, what comes before its compile starts there because of the bytes: the
    /// uploads ahead of it and its own.
    pub sending: Duration,
    /// What else counts against sending it: the risk of a break, the price of metered bytes.
    /// No time that passes: never compared with what a job took.
    pub penalty: Duration,
}

impl Finish {
    /// What placement goes by.
    pub fn total(&self) -> Duration {
        self.time + self.penalty
    }
}

/// How long a unit would wait for a slot on a peer whose `slots` slots all compile, with `before`
/// units to get one first: one comes free about every `each` (what a compile there takes) over
/// `slots`.
pub fn slot_wait(slots: u32, before: u32, each: Duration) -> Duration {
    each.mul_f64((f64::from(before) + 1.0) / f64::from(slots.max(1)))
}

/// How many jobs a peer with `busy` slots running jobs should have on their way or waiting there
/// for the next slots, so that none runs dry: `share` of a job is its compile, and in the rest
/// of it (the job's way there and back) that many slots come free. At least a third of
/// them, as compiles end unevenly and its word on it comes twice a second; at most one for each.
pub fn buffer(busy: u32, share: f64) -> u32 {
    let on_way = f64::from(busy) * (1.0 / share.clamp(0.01, 1.0) - 1.0);
    (on_way.ceil() as u32).clamp(busy.div_ceil(3), busy)
}

/// Whether a unit is better off waiting for a full peer, on which it is expected to be done in
/// `full` (its wait for a slot there included), than going now to one with room, where it is
/// done in `room`: only when clearly sooner, as the wait is a guess and the room is not.
pub fn worth_waiting_for(full: Duration, room: Duration) -> bool {
    full.mul_f64(1.25) < room
}

/// One finished job on the peer, as [`PeerModel::record`] learns from it.
#[derive(Debug, Clone, Copy, Default)]
pub struct JobSample {
    /// The job's wall time beyond its compile there and its wait for the uploads before it.
    pub overhead: Duration,
    /// Bytes it moved both ways.
    pub bytes: u64,
    /// Its compile there.
    pub compile: Duration,
    /// Its class's compile time here, if one was measured.
    pub here: Option<Duration>,
    /// Bytes of its inputs, and how long the link takes for them as its uploads showed it
    /// ([`crate::remote::uplink`]), if they did.
    pub moving: Option<(u64, Duration)>,
    /// Plaintext bytes of its inputs sent, and what they took on the wire.
    pub packed: Option<(u64, u64)>,
    /// A session of it broke: its overhead and its compile hold the wait for a new one, and
    /// say nothing.
    pub broke: bool,
}

impl LinkCosts {
    /// A job's fixed cost, of which [`FIXED_JUMP`] times what is known counts.
    fn record_job(&mut self, d: Duration, now: Instant) {
        let known = self
            .fixed(now)
            .unwrap_or(OVERHEAD_PRIOR)
            .max(OVERHEAD_PRIOR);
        self.record_fixed(d.min(known.mul_f64(FIXED_JUMP)), now);
    }

    fn record_fixed(&mut self, d: Duration, now: Instant) {
        let old = (self.fixed)
            .filter(|_| !self.fixed_seeded)
            .map(|(v, at)| decayed(v, now.saturating_duration_since(at)).as_secs_f64());
        self.fixed = Some((Duration::from_secs_f64(fold(old, d.as_secs_f64())), now));
        self.fixed_seeded = false;
    }

    fn record_moved(&mut self, bytes: f64, secs: f64, now: Instant) {
        let old = self.moved.filter(|_| !self.moved_seeded);
        self.moved = Some(add(old, LINK_DECAY, bytes, secs));
        self.moved_at = Some(now);
        self.moved_seeded = false;
    }

    /// Wire bytes per second, once measured.
    fn rate(&self) -> Option<f64> {
        (self.moved.filter(|&(_, secs)| secs > 0.0)).map(|(bytes, secs)| bytes / secs)
    }

    /// Whether its own uploads measured [`LinkCosts::rate`] lately.
    fn rate_fresh(&self, now: Instant) -> bool {
        !self.moved_seeded
            && (self.moved_at).is_some_and(|at| now.saturating_duration_since(at) < MOVED_FRESH)
    }

    /// [`LinkCosts::back`] while it is fresh.
    fn back_rate(&self, now: Instant) -> Option<f64> {
        (self.back)
            .filter(|(_, at)| now.saturating_duration_since(*at) < MOVED_FRESH)
            .map(|(rate, _)| rate)
    }

    fn fixed(&self, now: Instant) -> Option<Duration> {
        self.fixed
            .map(|(v, at)| decayed(v, now.saturating_duration_since(at)))
    }
}

impl PeerModel {
    /// New jobs dial `route` first: its costs are the ones used from now on. A cost it has
    /// none of is taken from the link used until now, else from the first other link that has
    /// one, until a job over `route` measures its own.
    pub fn use_route(&mut self, route: Route) {
        let from = std::mem::replace(&mut self.route, route);
        let others: Vec<&LinkCosts> = std::iter::once(from)
            .chain(self.links.keys().copied())
            .filter(|r| *r != route)
            .filter_map(|r| self.links.get(&r))
            .collect();
        let fixed = others.iter().find_map(|c| c.fixed);
        let moved = others.iter().find_map(|c| c.moved);
        if fixed.is_none() && moved.is_none() {
            return;
        }
        let link = self.links.entry(route).or_default();
        if link.fixed.is_none() && fixed.is_some() {
            link.fixed = fixed;
            link.fixed_seeded = true;
        }
        if link.moved.is_none() && moved.is_some() {
            link.moved = moved;
            link.moved_seeded = true;
        }
    }

    /// The link new jobs dial first.
    pub fn route(&self) -> Route {
        self.route
    }

    fn costs(&self) -> Option<&LinkCosts> {
        self.links.get(&self.route)
    }

    /// A fixed cost measured now on the link new jobs dial first (a test's seed; a small
    /// job).
    pub fn record_fixed(&mut self, d: Duration, now: Instant) {
        self.links
            .entry(self.route)
            .or_default()
            .record_fixed(d, now);
    }

    /// [`PeerModel::record_on`] the link new jobs dial first.
    pub fn record(&mut self, j: JobSample, now: Instant) {
        self.record_on(j, self.route, now);
    }

    /// Learn from job `j`, finished `now` over link `route`. The bytes timed as they moved
    /// ([`JobSample::moving`]) give the link's bandwidth; while none ever were, a large job's
    /// overhead beyond the fixed cost does (and caps a fixed cost taken from another link). A
    /// small job feeds the fixed cost: its overhead less its bytes' time, at most
    /// [`FIXED_JUMP`] times what is known; a large one only while none is known. Each with a
    /// time here, and no session broken, feeds the speed (the sums of compile time there and
    /// here).
    pub fn record_on(&mut self, j: JobSample, route: Route, now: Instant) {
        let link = self.links.entry(route).or_default();
        let timed = j.moving.filter(|&(b, _)| b >= BANDWIDTH_MIN_BYTES);
        if let Some((plain, wire)) = j.packed.filter(|&(p, w)| p > 0 && w > 0) {
            link.packed = Some(add(link.packed, LINK_DECAY, plain as f64, wire as f64));
        }
        if let Some((bytes, moving)) = timed {
            if link.moved_at.is_none() {
                // What is known is a guess, or another link's.
                link.moved = None;
            }
            link.record_moved(bytes as f64, moving.as_secs_f64(), now);
        }
        if j.broke {
            // Its overhead holds the wait for a new session.
        } else if j.bytes < BANDWIDTH_MIN_BYTES {
            let own = link.rate().filter(|_| j.bytes >= TIMED_MIN_BYTES);
            let moving = own.map_or(0.0, |r| j.bytes as f64 / r);
            let moving = Duration::try_from_secs_f64(moving).unwrap_or_default();
            let fixed = j.overhead.saturating_sub(moving);
            link.record_job(fixed, now);
            self.spent = Some(add(
                self.spent,
                SUM_DECAY,
                j.compile.as_secs_f64(),
                fixed.as_secs_f64(),
            ));
        } else if let Some((_, moving)) = timed {
            if link.fixed.is_none() {
                link.record_job(j.overhead.saturating_sub(moving), now);
            }
        } else if link.moved.is_none() || link.moved_seeded || link.moved_at.is_none() {
            let fixed = link.fixed(now).unwrap_or(OVERHEAD_PRIOR);
            let moving = j
                .overhead
                .saturating_sub(fixed)
                .max(Duration::from_millis(1));
            link.record_moved(j.bytes as f64, moving.as_secs_f64(), now);
            // A guess: the first transfer timed replaces it.
            link.moved_at = None;
            if link.fixed.is_none() {
                link.record_fixed(j.overhead.min(fixed), now);
            } else if link.fixed_seeded {
                link.fixed = Some((j.overhead.min(fixed), now));
            }
        }
        if let Some(h) = j.here.filter(|h| !h.is_zero() && !j.broke) {
            let known = self.speed(now);
            let (there, here) = (j.compile.as_secs_f64(), h.as_secs_f64());
            let sums = add(
                self.compiled.map(|((_, here), _)| (here * known, here)),
                SUM_DECAY,
                there.min(here * known * SPEED_JUMP),
                here.min(there / known * SPEED_JUMP),
            );
            self.compiled = Some((sums, now));
        }
    }

    /// The fixed cost per job now over the link new jobs dial first, once one was measured.
    pub fn fixed(&self, now: Instant) -> Option<Duration> {
        self.costs()?.fixed(now)
    }

    /// Wire bytes per second over the link new jobs dial first, once a large job was
    /// measured.
    pub fn bandwidth(&self) -> Option<f64> {
        self.bandwidth_on(self.route)
    }

    /// Wire bytes per second over `route`, once a large job over it was measured.
    pub fn bandwidth_on(&self, route: Route) -> Option<f64> {
        self.links.get(&route)?.rate()
    }

    /// Plaintext bytes per second inputs move at over `way`: at the bandwidth the uploads over
    /// this link measured lately, else the way's, else what is known of the link; packed as
    /// the inputs sent before were, else as the level it would pick packs them.
    fn up_rate(&self, way: Option<&Way>, now: Instant) -> Option<f64> {
        let link = self.costs();
        let metered = way.is_some_and(|w| w.metered);
        let bw = link
            .filter(|l| l.rate_fresh(now))
            .and_then(LinkCosts::rate)
            .or(way.and_then(|w| w.bandwidth))
            .or_else(|| self.bandwidth())
            .or_else(|| self.assumed())?;
        let packed = link
            .and_then(|l| l.packed)
            .filter(|&(p, w)| w > 0.0 && p >= BANDWIDTH_MIN_BYTES as f64)
            .map(|(p, w)| (p / w).max(1.0));
        let rate = packed.map_or_else(|| plain_rate_of(bw, metered), |r| bw * r);
        Some(rate).filter(|r| *r > 0.0)
    }

    /// Wire bytes per second assumed of a link that jobs went over, but none large enough to
    /// time its bytes: its route's ([`crate::remote::xfer::prior`]). Without it a large unit
    /// would seem to move for nothing there. `None` for a link no job went over.
    fn assumed(&self) -> Option<f64> {
        self.costs().map(|_| crate::remote::xfer::prior(self.route))
    }

    /// Seconds one plaintext byte of inputs takes over `way`; 0 while no job went over the link.
    pub fn per_byte(&self, way: Option<&Way>, now: Instant) -> f64 {
        self.up_rate(way, now).map_or(0.0, |r| 1.0 / r)
    }

    /// Plaintext bytes per second a transfer moves over the link new jobs dial first, at the
    /// level it would pick for that link's measured bandwidth (one core each side, not
    /// metered); once a large job was measured.
    pub fn plain_rate(&self) -> Option<f64> {
        Some(plain_rate_of(self.bandwidth()?, false))
    }

    /// Its compile time over this machine's, once measured; one slower than this machine drifts
    /// toward it while no job there tells ([`SPEED_HALF_LIFE`]).
    fn measured_speed(&self, now: Instant) -> Option<f64> {
        let ((there, here), at) = self.compiled.filter(|&((_, here), _)| here > 0.0)?;
        let speed = (there / here).clamp(1.0 / SPEED_CLAMP, SPEED_CLAMP);
        let age = now.saturating_duration_since(at).as_secs_f64();
        Some(if speed > 1.0 {
            speed.powf(0.5f64.powf(age / SPEED_HALF_LIFE.as_secs_f64()))
        } else {
            speed
        })
    }

    /// Its compile time over this machine's (1 until measured).
    pub fn speed(&self, now: Instant) -> f64 {
        self.measured_speed(now).unwrap_or(1.0)
    }

    /// Whether its speed was measured.
    pub fn speed_known(&self) -> bool {
        self.compiled.is_some_and(|((_, here), _)| here > 0.0)
    }

    /// What a job moving `bytes` (plaintext) costs beyond its compile, once a fixed cost was
    /// measured: the fixed cost, plus the bytes at the rate the measured bandwidth gives them
    /// ([`PeerModel::plain_rate`]).
    pub fn overhead(&self, bytes: Option<u64>, now: Instant) -> Option<Duration> {
        let moving = bytes.unwrap_or(0) as f64 * self.per_byte(None, now);
        Some(self.fixed(now)? + Duration::from_secs_f64(moving))
    }

    /// How long a job whose compile here takes `here` and that moves `bytes` would take
    /// there, from now to its outputs here; `None` until a fixed cost was measured.
    pub fn finish(&self, here: Duration, bytes: Option<u64>, now: Instant) -> Option<Duration> {
        Some(self.overhead(bytes, now)? + here.mul_f64(self.speed(now)))
    }

    /// [`PeerModel::expect`]'s total for a job sending `bytes`, none ahead of it.
    pub fn finish_on(
        &self,
        way: &Way,
        here: Duration,
        bytes: Option<u64>,
        detect: Duration,
        metered_cost: Duration,
        now: Instant,
    ) -> Option<Duration> {
        let moves = Moves {
            up: bytes.unwrap_or(0),
            down: 0,
        };
        let f = self.expect(
            Some(way),
            here,
            moves,
            Duration::ZERO,
            detect,
            metered_cost,
            now,
        )?;
        Some(f.total())
    }

    /// [`PeerModel::finish`] for a job moving `moves` over `way`, behind uploads that take
    /// `ahead`: its fixed cost at least the way's connect, its bytes, its compile; and what
    /// counts against it: the risk of a break (the way's share of broken jobs times `detect`,
    /// the silence that notices one, and compiling `here` after) and, on a metered way,
    /// `metered_cost` per MB of plaintext shipped.
    #[allow(clippy::too_many_arguments)]
    pub fn expect(
        &self,
        way: Option<&Way>,
        here: Duration,
        moves: Moves,
        ahead: Duration,
        detect: Duration,
        metered_cost: Duration,
        now: Instant,
    ) -> Option<Finish> {
        let connect = way.map_or(Duration::ZERO, |w| w.connect);
        let fixed = self.fixed(now)?.max(connect);
        let up = moves.up as f64 * self.per_byte(way, now);
        // Uploads ahead hold a job back only when it has something to send itself.
        let ahead = if moves.up > crate::remote::uplink::SMALL {
            ahead
        } else {
            Duration::ZERO
        };
        let sending = ahead + Duration::try_from_secs_f64(up).unwrap_or(Duration::MAX / 4);
        let compile = here.mul_f64(self.speed(now));
        let mut penalty = Duration::ZERO;
        if let Some(w) = way {
            penalty += (detect + here).mul_f64(w.p_fail.clamp(0.0, 1.0));
            if w.metered {
                penalty += metered_cost.mul_f64((moves.up + moves.down) as f64 / 1e6);
            }
        }
        Some(Finish {
            time: fixed + sending + compile + self.moving_on(way, moves.down),
            sending,
            penalty,
        })
    }

    /// `bytes` of plaintext outputs came back over link `route` in `took`, until `now`. Several
    /// jobs share a link, so one job's part is no measure of it: it counts only once one came
    /// far too slowly (`slow`), and while that is fresh.
    pub fn came_back(
        &mut self,
        route: Route,
        bytes: u64,
        took: Duration,
        slow: bool,
        now: Instant,
    ) {
        let link = self.links.entry(route).or_default();
        let known = link.back_rate(now);
        if took.is_zero() || (!slow && (known.is_none() || bytes < BANDWIDTH_MIN_BYTES)) {
            return;
        }
        let rate = (bytes as f64 / took.as_secs_f64()).max(1.0);
        link.back = Some((if slow { rate } else { fold(known, rate) }, now));
    }

    /// How long `bytes` of plaintext outputs take to come back over `way`: at the rate they
    /// came lately if some were far too slow ([`PeerModel::came_back`]), else at its measured
    /// bandwidth, else the model's, else its route's; zero while no job went over it.
    pub fn moving_on(&self, way: Option<&Way>, bytes: u64) -> Duration {
        let back = self.costs().and_then(|l| l.back_rate(Instant::now()));
        let rate = back
            .or_else(|| way.and_then(|w| w.bandwidth.map(|bw| plain_rate_of(bw, w.metered))))
            .or_else(|| self.plain_rate())
            .or_else(|| Some(plain_rate_of(self.assumed()?, false)));
        match rate {
            Some(r) if r > 0.0 => Duration::from_secs_f64(bytes as f64 / r),
            _ => Duration::ZERO,
        }
    }

    /// The share of a job with little to send that is its compile, at least a quarter: a job on
    /// its way there takes a slot for no more than that. 1 until measured.
    pub fn compiling_share(&self) -> f64 {
        (self.spent.filter(|&(c, o)| c + o > 0.0)).map_or(1.0, |(c, o)| (c / (c + o)).max(0.25))
    }

    /// A compile time there converted to this machine's (by the measured speed), for a class
    /// never compiled here.
    pub fn as_here(&self, there: Duration, now: Instant) -> Option<Duration> {
        self.measured_speed(now).map(|s| there.div_f64(s))
    }
}

/// Plaintext bytes per second a transfer moves over wire bandwidth `bw` at the level it
/// would pick (one core each side).
fn plain_rate_of(bw: f64, metered: bool) -> f64 {
    let p = crate::remote::xfer::Policy {
        bandwidth: bw,
        sender_cores: 1,
        receiver_cores: 1,
        metered,
    };
    let profile = crate::remote::xfer::Profile::Binary;
    let level = crate::remote::xfer::choose_level(&p, profile);
    crate::remote::xfer::effective_rate(&p, profile, level)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As many jobs wait as slots come free while one is on its way there and back: a third of
    /// the busy slots where that takes no time, at most one for each.
    #[test]
    fn a_buffer_covers_the_way_there() {
        for (busy, share, jobs) in [
            (0, 0.5, 0),
            (1, 1.0, 1),
            (14, 1.0, 5),
            (14, 0.65, 8),
            (14, 0.6, 10),
            (14, 0.25, 14),
        ] {
            assert_eq!(buffer(busy, share), jobs, "{busy} busy, {share}");
        }
    }

    /// Over a metered way a cold 100 MB job costs 50 s more at 0.5 s/MB, so a 10 s compile
    /// stays here; unmetered, it goes. A way whose jobs break half the time costs half of
    /// noticing plus compiling here again; a slow measured way costs its bytes at its rate.
    #[test]
    fn a_way_adds_its_rate_risk_and_metered_cost() {
        let now = Instant::now();
        let mut m = PeerModel::default();
        m.record_fixed(ms(300), now);
        let here = Duration::from_secs(10);
        let bytes = Some(100_000_000);
        let fast = Way {
            bandwidth: Some(1.2e9),
            ..Way::default()
        };
        let cost = ms(500);
        let detect = Duration::from_secs(3);
        let there = m.finish_on(&fast, here, bytes, detect, cost, now).unwrap();
        assert!(there < here + Duration::from_secs(1), "{there:?}");
        let metered = Way {
            metered: true,
            ..fast
        };
        let there = m
            .finish_on(&metered, here, bytes, detect, cost, now)
            .unwrap();
        assert!(there > here + Duration::from_secs(45), "{there:?}");
        let free = m
            .finish_on(&metered, here, bytes, detect, Duration::ZERO, now)
            .unwrap();
        assert!(free < here + Duration::from_secs(5), "{free:?}");
        let flaky = Way {
            p_fail: 0.5,
            ..fast
        };
        let base = m.finish_on(&fast, here, bytes, detect, cost, now).unwrap();
        let risky = m.finish_on(&flaky, here, bytes, detect, cost, now).unwrap();
        assert_eq!(risky - base, (detect + here) / 2);
        let slow = Way {
            bandwidth: Some(1e6),
            ..fast
        };
        let there = m.finish_on(&slow, here, bytes, detect, cost, now).unwrap();
        assert!(there > Duration::from_secs(30), "{there:?}");
        let far = Way {
            connect: Duration::from_secs(3),
            ..fast
        };
        let there = m.finish_on(&far, here, bytes, detect, cost, now).unwrap();
        assert!(there >= base + ms(2600), "{there:?} against {base:?}");
    }

    /// Bytes queued ahead on a link take their time at its rate: the way's measured
    /// bandwidth, else the model's; nothing while neither is known.
    #[test]
    fn bytes_queued_ahead_take_the_links_rate() {
        let now = Instant::now();
        let mut m = PeerModel::default();
        assert_eq!(m.moving_on(None, 50_000_000), Duration::ZERO);
        let slow = Way {
            bandwidth: Some(2e6),
            ..Way::default()
        };
        let queued = m.moving_on(Some(&slow), 20_000_000);
        assert!(queued >= Duration::from_secs(1), "{queued:?}");
        m.record(
            JobSample {
                overhead: Duration::from_secs(10),
                bytes: 20_000_000,
                compile: Duration::from_secs(1),
                here: None,
                moving: Some((20_000_000, Duration::from_secs(10))),
                ..JobSample::default()
            },
            now,
        );
        let model = m.moving_on(None, 20_000_000);
        assert!(model >= Duration::from_secs(1), "{model:?}");
    }

    /// After small jobs alone the fixed cost is known and the link's speed is not: a large
    /// unit's bytes still take time, as its route's usually do.
    #[test]
    fn a_link_not_timed_yet_is_not_free() {
        let now = Instant::now();
        let mut m = PeerModel::default();
        m.record(
            JobSample {
                overhead: ms(400),
                bytes: 1000,
                compile: ms(1000),
                here: Some(ms(1000)),
                ..JobSample::default()
            },
            now,
        );
        assert_eq!(m.bandwidth(), None);
        let least = 200e6 / plain_rate_of(crate::remote::xfer::prior(m.route()), false);
        for took in [
            m.moving_on(None, 200_000_000).as_secs_f64(),
            m.per_byte(None, now) * 200e6,
        ] {
            assert!((took - least).abs() < 0.01 * least, "{took} {least}");
        }
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Outputs that came far too slowly make the way back slow for a while; one job's share of
    /// a link says nothing before that, and later ones bring it up again.
    #[test]
    fn outputs_that_crawl_make_the_way_back_slow() {
        let mut m = PeerModel::default();
        let now = Instant::now();
        let secs = Duration::from_secs;
        m.record_fixed(Duration::from_millis(100), now);
        let usual = m.moving_on(None, 100_000_000);
        m.came_back(m.route(), 1_000_000, secs(10), false, now);
        assert_eq!(m.moving_on(None, 100_000_000), usual);
        m.came_back(m.route(), 1_000_000, secs(10), true, now);
        assert_eq!(m.moving_on(None, 1_000_000), secs(10));
        m.came_back(m.route(), 100_000_000, secs(1), false, now);
        assert!(m.moving_on(None, 1_000_000) < secs(1));
        let mut m = PeerModel::default();
        m.record_fixed(Duration::from_millis(100), now);
        if let Some(long_ago) = now.checked_sub(MOVED_FRESH * 2) {
            m.came_back(m.route(), 1_000_000, secs(10), true, long_ago);
            assert_eq!(m.moving_on(None, 100_000_000), usual);
        }
    }

    /// Small jobs measure the fixed cost, large ones the bandwidth; a job's cost is the
    /// fixed cost plus its bytes at that bandwidth.
    #[test]
    fn overhead_grows_with_the_bytes_a_job_moves() {
        let now = Instant::now();
        let mut m = PeerModel::default();
        assert_eq!(m.overhead(Some(1), now), None, "nothing measured");
        m.record(
            JobSample {
                overhead: ms(200),
                bytes: 1000,
                compile: ms(1000),
                here: None,
                moving: None,
                ..JobSample::default()
            },
            now,
        );
        assert_eq!(m.overhead(None, now), Some(ms(200)));
        // 100 MB in 1.2 s, 0.2 s of it fixed: 100 MB/s.
        m.record(
            JobSample {
                overhead: ms(1200),
                bytes: 100_000_000,
                compile: ms(1000),
                here: None,
                moving: None,
                ..JobSample::default()
            },
            now,
        );
        let bw = m.bandwidth().unwrap();
        assert!((bw - 100e6).abs() < 1.0, "{bw}");
        // 100 MB/s on the wire takes level 3: 4.6 times that in plaintext, at most 540 MB/s
        // of compression on one core.
        let rate = m.plain_rate().unwrap();
        assert!((rate - 460e6).abs() < 1.0, "{rate}");
        let o = m.overhead(Some(46_000_000), now).unwrap();
        assert!((o.as_secs_f64() - 0.3).abs() < 1e-6, "{o:?}");
        assert_eq!(m.overhead(Some(0), now), Some(ms(200)));
    }

    /// The speed is the peer's compile time over this machine's, clamped; a job's finish is
    /// its overhead plus the compile here scaled by it.
    #[test]
    fn speed_scales_the_compile() {
        let now = Instant::now();
        let mut m = PeerModel::default();
        assert_eq!(m.speed(now), 1.0);
        m.record(
            JobSample {
                overhead: ms(100),
                bytes: 10,
                compile: ms(500),
                here: Some(ms(1000)),
                moving: None,
                ..JobSample::default()
            },
            now,
        );
        assert!((m.speed(now) - 0.5).abs() < 1e-9);
        assert_eq!(m.finish(ms(4000), None, now), Some(ms(2100)));
        assert_eq!(m.as_here(ms(500), now), Some(ms(1000)));
        let mut slow = PeerModel::default();
        for _ in 0..20 {
            slow.record(
                JobSample {
                    overhead: ms(100),
                    bytes: 10,
                    compile: ms(100_000),
                    here: Some(ms(10)),
                    moving: None,
                    ..JobSample::default()
                },
                now,
            );
        }
        assert_eq!(slow.speed(now), SPEED_CLAMP);
    }

    /// One job whose class took quite another time here hardly moves the speed, whichever way
    /// it is off; jobs that agree do.
    #[test]
    fn one_odd_job_is_not_the_peers_speed() {
        let now = Instant::now();
        let mut m = PeerModel::default();
        let job = |compile: u64, here: u64| JobSample {
            compile: ms(compile),
            here: Some(ms(here)),
            ..small(100)
        };
        for _ in 0..10 {
            m.record(job(1000, 2000), now);
        }
        m.record(job(60_000, 50), now);
        assert!((0.45..0.6).contains(&m.speed(now)), "{}", m.speed(now));
        m.record(job(70, 60_000), now);
        assert!((0.4..0.6).contains(&m.speed(now)), "{}", m.speed(now));
        for _ in 0..20 {
            m.record(job(6000, 2000), now);
        }
        assert!(m.speed(now) > 2.0, "{}", m.speed(now));
    }

    /// A peer measured slow while it was busy is not slow for good: no job goes there to tell.
    /// Its next jobs count as much as they would have. One measured fast stays so.
    #[test]
    fn a_slow_peer_is_tried_again() {
        let t0 = Instant::now();
        let mut m = PeerModel::default();
        let job = |compile: u64| JobSample {
            compile: ms(compile),
            here: Some(ms(1000)),
            ..small(100)
        };
        for _ in 0..30 {
            m.record(job(9000), t0);
        }
        let slow = m.speed(t0);
        assert!(slow > 6.0, "{slow}");
        let later = t0 + 3 * SPEED_HALF_LIFE;
        assert!(m.speed(later) < 1.4, "{}", m.speed(later));
        assert!(m.speed_known());
        for _ in 0..10 {
            m.record(job(500), later);
        }
        assert!(m.speed(later) < 1.0, "{}", m.speed(later));
        let mut fast = PeerModel::default();
        fast.record(job(500), t0);
        assert!((fast.speed(later) - 0.5).abs() < 1e-9);
    }

    /// The speed is the ratio of the time sums: one 40 s compile at 1.2× outweighs ten 0.1 s
    /// compiles at 4× (process start dominates a short one).
    #[test]
    fn long_compiles_set_the_speed() {
        let now = Instant::now();
        let mut m = PeerModel::default();
        let job = |compile: u64, here: u64| JobSample {
            overhead: ms(100),
            bytes: 10,
            compile: ms(compile),
            here: Some(ms(here)),
            moving: None,
            ..JobSample::default()
        };
        m.record(job(48_000, 40_000), now);
        for _ in 0..10 {
            m.record(job(400, 100), now);
        }
        let s = m.speed(now);
        assert!((1.2..1.35).contains(&s), "{s}");
    }

    /// Without new samples the fixed cost drifts back to the prior.
    #[test]
    fn fixed_cost_decays_to_the_prior() {
        let now = Instant::now();
        let mut m = PeerModel::default();
        m.record_fixed(ms(5000), now);
        let later = now + OVERHEAD_HALF_LIFE;
        let d = m.fixed(later).unwrap();
        assert_eq!(d, (ms(5000) + OVERHEAD_PRIOR) / 2);
    }

    fn small(overhead: u64) -> JobSample {
        JobSample {
            overhead: ms(overhead),
            bytes: 1000,
            compile: ms(500),
            here: None,
            moving: None,
            ..JobSample::default()
        }
    }

    /// The fixed cost and the bandwidth are learned per link, and used for the link new
    /// jobs dial first; one with nothing measured has no estimate.
    #[test]
    fn each_link_learns_its_own_costs() {
        let now = Instant::now();
        let mut m = PeerModel::default();
        m.record_on(small(30), Route::Direct, now);
        m.record_on(small(400), Route::Local, now);
        // 200 MB in 0.13 s on the cable, 0.03 s of it fixed: 2 GB/s.
        let large = JobSample {
            overhead: ms(130),
            bytes: 200_000_000,
            compile: ms(500),
            here: None,
            moving: None,
            ..JobSample::default()
        };
        m.record_on(large, Route::Direct, now);
        m.use_route(Route::Direct);
        assert_eq!(m.route(), Route::Direct);
        assert_eq!(m.fixed(now), Some(ms(30)));
        let bw = m.bandwidth().unwrap();
        assert!((bw - 2e9).abs() < 1e3, "{bw}");
        m.use_route(Route::Local);
        assert_eq!(m.fixed(now), Some(ms(400)));
        assert_eq!(
            m.bandwidth(),
            Some(bw),
            "the cable's, until one is measured here"
        );
        let mut none = PeerModel::default();
        none.use_route(Route::Vpn);
        assert_eq!(none.fixed(now), None);
        assert_eq!(none.finish(ms(1000), None, now), None);
    }

    /// A link new jobs move to with nothing measured on it starts from the costs of the link
    /// they used before, so the peer is planned with estimates at once; the first jobs over the
    /// new link replace them, and costs it measured itself are kept.
    #[test]
    fn a_new_link_starts_from_the_link_before_it() {
        let now = Instant::now();
        let mut m = PeerModel::default();
        // 100 MB in 1.2 s on the LAN, 0.2 s of it fixed: 100 MB/s.
        m.record_on(small(200), Route::Local, now);
        let large = |overhead| JobSample {
            overhead: ms(overhead),
            bytes: 100_000_000,
            compile: ms(500),
            here: None,
            moving: None,
            ..JobSample::default()
        };
        m.record_on(large(1200), Route::Local, now);
        m.use_route(Route::Direct);
        assert_eq!(m.fixed(now), Some(ms(200)));
        let bw = m.bandwidth().unwrap();
        assert!((bw - 100e6).abs() < 1.0, "{bw}");
        assert_eq!(m.finish(ms(1000), Some(0), now), Some(ms(1200)));
        // The first small job over the cable sets its fixed cost; the first large one its
        // bandwidth: 100 MB in 0.13 s, 0.03 s of it fixed: 1 GB/s.
        m.record_on(small(30), Route::Direct, now);
        assert_eq!(m.fixed(now), Some(ms(30)));
        m.record_on(large(130), Route::Direct, now);
        let bw = m.bandwidth().unwrap();
        assert!((bw - 1e9).abs() < 1e3, "{bw}");
        // The LAN's own are as they were, and back on it they are used.
        m.use_route(Route::Local);
        assert_eq!(m.fixed(now), Some(ms(200)));
        let bw = m.bandwidth().unwrap();
        assert!((bw - 100e6).abs() < 1.0, "{bw}");
        // A large job first over a link that took its costs from another sets its bandwidth;
        // its fixed cost is still the other link's until a small job.
        m.use_route(Route::Vpn);
        assert_eq!(m.fixed(now), Some(ms(200)));
        m.record_on(large(600), Route::Vpn, now);
        assert_eq!(m.fixed(now), Some(ms(200)));
        let bw = m.bandwidth().unwrap();
        assert!((bw - 250e6).abs() < 1.0, "{bw}");
        m.record_on(small(90), Route::Vpn, now);
        assert_eq!(
            m.fixed(now),
            Some(ms(90)),
            "a small job replaces the fixed cost taken from another link"
        );
    }

    /// A large job whose bytes were timed as they moved gives the bandwidth from those bytes
    /// over that time, whatever else its overhead held (preparing, the peer's view, its queue).
    #[test]
    fn timed_bytes_give_the_bandwidth() {
        let now = Instant::now();
        let mut m = PeerModel::default();
        m.record_on(small(30), Route::Direct, now);
        // 100 MB in 0.1 s, in a job 2.1 s beyond its compile: 1 GB/s.
        let large = JobSample {
            overhead: ms(2100),
            bytes: 100_000_000,
            compile: ms(500),
            here: None,
            moving: Some((100_000_000, ms(100))),
            ..JobSample::default()
        };
        m.record_on(large, Route::Direct, now);
        m.use_route(Route::Direct);
        let bw = m.bandwidth().unwrap();
        assert!((bw - 1e9).abs() < 1e3, "{bw}");
        assert_eq!(m.fixed(now), Some(ms(30)));
    }

    /// Time a job spent in the peer's queue moves the fixed cost a little, not to that time; a
    /// job whose session broke doesn't move it.
    #[test]
    fn one_long_wait_there_is_not_the_fixed_cost() {
        let now = Instant::now();
        let mut m = PeerModel::default();
        for _ in 0..5 {
            m.record_on(small(400), Route::Vpn, now);
        }
        m.use_route(Route::Vpn);
        m.record_on(small(12_400), Route::Vpn, now);
        let fixed = m.fixed(now).unwrap();
        assert!(fixed < ms(1400), "{fixed:?}");
        let broke = JobSample {
            broke: true,
            ..small(9_000)
        };
        m.record_on(broke, Route::Vpn, now);
        assert_eq!(m.fixed(now), Some(fixed));
    }

    /// A job whose session broke while it compiled seems to have compiled there until a new
    /// session came: the peer is no slower for it.
    #[test]
    fn a_broken_session_is_not_the_peers_speed() {
        let now = Instant::now();
        let mut m = PeerModel::default();
        let job = |compile: u64, broke: bool| JobSample {
            compile: ms(compile),
            here: Some(ms(1000)),
            broke,
            ..small(400)
        };
        m.record(job(1000, false), now);
        m.record(job(60_000, true), now);
        assert!((m.speed(now) - 1.0).abs() < 1e-9, "{}", m.speed(now));
    }

    /// The bandwidth guessed from a large job's overhead goes when a transfer is timed.
    #[test]
    fn a_timed_transfer_replaces_the_guess() {
        let now = Instant::now();
        let mut m = PeerModel::default();
        m.record_on(small(400), Route::Local, now);
        // 100 MB, 30 s beyond its compile, most of it no transfer: 3 MB/s by the guess.
        let guessed = JobSample {
            bytes: 100_000_000,
            ..small(30_400)
        };
        m.record_on(guessed, Route::Local, now);
        assert!(m.bandwidth().unwrap() < 4e6);
        let timed = JobSample {
            bytes: 10_000_000,
            moving: Some((10_000_000, ms(100))),
            ..small(500)
        };
        m.record_on(timed, Route::Local, now);
        let bw = m.bandwidth().unwrap();
        assert!((bw - 100e6).abs() < 1.0, "{bw}");
    }

    /// Eight jobs of 10 MB side by side over 10 MB/s, their bytes timed together, teach the
    /// link's rate, not an eighth of it; a ninth behind them is expected when the link has moved
    /// all nine, and its outputs come back at the rate of the way back.
    #[test]
    fn jobs_that_share_a_link_are_counted_once() {
        let now = Instant::now();
        let mut m = PeerModel::default();
        m.record_on(small(100), Route::Vpn, now);
        m.use_route(Route::Vpn);
        for _ in 0..8 {
            let j = JobSample {
                overhead: ms(8100),
                bytes: 10_000_000,
                compile: ms(500),
                here: Some(ms(500)),
                moving: Some((80_000_000, ms(8000))),
                packed: Some((10_000_000, 10_000_000)),
                broke: false,
            };
            m.record_on(j, Route::Vpn, now);
        }
        let way = Way {
            bandwidth: Some(100e6),
            ..Way::default()
        };
        let moves = Moves {
            up: 10_000_000,
            down: 0,
        };
        let ahead = Duration::from_secs_f64(80e6 * m.per_byte(Some(&way), now));
        let zero = Duration::ZERO;
        let f = m
            .expect(Some(&way), ms(500), moves, ahead, zero, zero, now)
            .unwrap();
        let secs = f.time.as_secs_f64();
        assert!((9.0..10.0).contains(&secs), "{secs}");
        let back = Moves {
            up: 0,
            down: 100_000_000,
        };
        let f = m
            .expect(Some(&way), ms(500), back, ahead, zero, zero, now)
            .unwrap();
        assert!(f.time < ms(2000), "{f:?}");
    }

    /// The speed is the machine's, whichever link its jobs took.
    #[test]
    fn the_speed_ratio_is_shared_across_links() {
        let now = Instant::now();
        let mut m = PeerModel::default();
        let timed = JobSample {
            here: Some(ms(1000)),
            ..small(30)
        };
        m.record_on(timed, Route::Direct, now);
        m.use_route(Route::Local);
        assert!(m.speed_known());
        assert!((m.speed(now) - 0.5).abs() < 1e-9);
        assert_eq!(m.as_here(ms(500), now), Some(ms(1000)));
    }
}
