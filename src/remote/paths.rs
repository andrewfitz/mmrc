//! The ways to a member, measured. A path is an address of the member dialled from this
//! machine; each has a [`PathKind`] and [`PathStats`]: round trips (echoed on the control
//! session's `Load`s and read from the kernel's TCP state), loss, bandwidth samples and
//! stalls. A path's [`PathStats::score`] is the time a typical job's transfer would take on
//! it; the link prefers the lowest, switching when another beats the current one clearly and
//! for a while, and at once when the current one degrades.
//!
//! A busy machine at either end only ever makes a path look worse: a round trip waits for a
//! thread to run, and so does a transfer. Scores therefore go by the best of the last few round
//! trips and of the last seconds of transfers, which a path that is slow itself cannot show.

use crate::net::vpn::tailscale::Via;
use crate::remote::transport::Route;
use crate::remote::xfer::{self, Policy, Profile};
use crate::sys::net::TcpInfo;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// What a path runs over, best first (the order used before anything is measured, and to
/// break ties).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum PathKind {
    Cable,
    LocalWired,
    LocalWiFi,
    /// Over a VPN, straight to the member.
    VpnDirect,
    /// Over Tailscale, through a peer relay.
    VpnPeerRelay,
    /// Over Tailscale, through a DERP server.
    VpnDerp,
    Routed,
}

impl PathKind {
    /// The kind of a path on `route`; `wifi`: whether this machine's interface toward it is
    /// Wi-Fi, if known; `via`: how Tailscale reaches the member, if it does.
    pub fn of(route: Route, wifi: Option<bool>, via: Option<Via>) -> PathKind {
        match route {
            Route::Direct => PathKind::Cable,
            Route::Local if wifi == Some(true) => PathKind::LocalWiFi,
            Route::Local => PathKind::LocalWired,
            Route::Vpn => match via {
                Some(Via::PeerRelay) => PathKind::VpnPeerRelay,
                Some(Via::Derp) => PathKind::VpnDerp,
                _ => PathKind::VpnDirect,
            },
            Route::Routed => PathKind::Routed,
        }
    }

    /// The round trip assumed before one is measured.
    pub fn prior_rtt(self) -> Duration {
        Duration::from_micros(match self {
            PathKind::Cable => 300,
            PathKind::LocalWired => 1_000,
            PathKind::LocalWiFi => 5_000,
            PathKind::VpnDirect => 20_000,
            PathKind::VpnPeerRelay => 60_000,
            PathKind::VpnDerp => 150_000,
            PathKind::Routed => 50_000,
        })
    }

    /// The wire bandwidth assumed before one is measured, bytes per second.
    pub fn prior_bandwidth(self) -> f64 {
        match self {
            PathKind::Cable => 1.5e9,
            PathKind::LocalWired => 110e6,
            PathKind::LocalWiFi => 30e6,
            PathKind::VpnDirect => 30e6,
            PathKind::VpnPeerRelay => 10e6,
            PathKind::VpnDerp => 2e6,
            PathKind::Routed => 5e6,
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            PathKind::Cable => "cable",
            PathKind::LocalWired => "wired",
            PathKind::LocalWiFi => "Wi-Fi",
            PathKind::VpnDirect => "vpn",
            PathKind::VpnPeerRelay => "vpn (Tailscale peer relay)",
            PathKind::VpnDerp => "vpn (Tailscale DERP)",
            PathKind::Routed => "routed",
        }
    }
}

/// Plaintext bytes a job moves before any job has.
pub const TYPICAL_JOB_BYTES: f64 = 8e6;
/// The weight of the newest bandwidth sample.
const BANDWIDTH_WEIGHT: f64 = 0.5;

/// What paths to one member are scored by ([`PathStats::score`]).
#[derive(Clone, Copy, Debug)]
pub struct Scoring {
    /// Plaintext bytes of a typical job.
    pub bytes: f64,
    /// A path that is not metered is up.
    pub unmetered_up: bool,
    /// The most any path to the member was measured to carry: a path not measured yet is
    /// taken to carry no more (both ends limit every path alike).
    pub ceiling: f64,
}

impl Scoring {
    /// A typical job, with nothing measured on any path.
    pub fn typical() -> Scoring {
        Scoring {
            bytes: TYPICAL_JOB_BYTES,
            unmetered_up: false,
            ceiling: f64::INFINITY,
        }
    }

    /// A typical job over `paths`, the paths to one member, at `now`.
    pub fn of<'a>(now: Instant, paths: impl Iterator<Item = &'a PathStats> + Clone) -> Scoring {
        Scoring {
            bytes: TYPICAL_JOB_BYTES,
            unmetered_up: paths.clone().any(|p| !p.metered),
            ceiling: (paths.filter_map(|p| p.top_sample(now)))
                .reduce(f64::max)
                .unwrap_or(f64::INFINITY),
        }
    }
}
/// A switch needs the best path's score at most this share of the current one's...
pub const SWITCH_SHARE: f64 = 0.7;
/// ... at this many checks in a row.
pub const SWITCH_CHECKS: u32 = 3;
/// ... and saves a typical job at least this many seconds.
pub const SWITCH_GAIN: f64 = 0.05;
/// After a session moved to another path, the next move waits this long, twice as long for each
/// more move within [`MOVES_WITHIN`], up to [`HOLD_MOST`]: whatever the paths measure, a member
/// is not lost and found again without end. A session that is lost is no move.
pub const HOLD: Duration = Duration::from_secs(15);
pub const HOLD_MOST: Duration = Duration::from_secs(600);
pub const MOVES_WITHIN: Duration = Duration::from_secs(1800);
/// A degraded path is passed over for this long, then until its samples are good again.
pub const DEGRADED_FOR: Duration = Duration::from_secs(30);
/// A path is degraded when nothing came over it for this long while something was due.
pub const SILENT_FOR: Duration = Duration::from_secs(2);
/// ... or its round trip (the least of its newest, as it is scored) is over this many times its
/// 5-minute least, and [`HIGH_RISE`] more than it, for [`HIGH_FOR`]. A lesser rise is the
/// scores' to weigh.
pub const HIGH_RTT: u32 = 4;
pub const HIGH_RISE: Duration = Duration::from_millis(50);
pub const HIGH_FOR: Duration = Duration::from_secs(5);
/// ... or it had this many retransmission timeouts within [`TIMEOUTS_WITHIN`] (macOS tells
/// none: there a path that loses that much is left for its silences).
pub const TIMEOUTS: usize = 3;
pub const TIMEOUTS_WITHIN: Duration = Duration::from_secs(10);
/// Why a path is degraded that carries nothing.
const SILENT: &str = "nothing came over it for 2 s";
const TIMED_OUT: &str = "it timed out retransmitting 3 times in 10 s";
/// Round trips kept: the last 5 minutes', at most this many.
const RTTS: usize = 600;
const RTT_WINDOW: Duration = Duration::from_secs(300);
/// The round trips [`PathStats::rtt_now`] tells of: the last seconds', and how many at least.
const NOW_FOR: Duration = Duration::from_secs(10);
const NOW_LEAST: usize = 5;
/// Bandwidth samples kept.
const BANDWIDTHS: usize = 20;
/// Scores go by the least of this many of the newest round trips...
const SCORED_RTTS: usize = 8;
/// ... and by the most the path carried in the newest transfers that took this long in all...
const SCORED_TRANSFERS: Duration = Duration::from_secs(2);
/// ... none of which ended longer ago than this: what a path carried then says little now.
pub const SCORED_FOR: Duration = Duration::from_secs(600);
/// Job outcomes kept.
const JOBS: usize = 20;
/// Stalls, and jobs that broke, count for this long.
const STALL_WINDOW: Duration = Duration::from_secs(600);
/// The segment size the loss bound assumes.
const MSS: f64 = 1400.0;

/// One transfer over a path.
#[derive(Clone, Copy, Debug)]
struct Transfer {
    /// When it ended.
    at: Instant,
    took: Duration,
    /// Its bytes per second...
    rate: f64,
    /// ... and with those of the transfers it shared the path with, for as long as it did.
    whole: f64,
}

/// What is known of one path.
#[derive(Clone, Debug)]
pub struct PathStats {
    pub kind: PathKind,
    pub metered: bool,
    rtts: VecDeque<(Instant, Duration)>,
    loss_ewma: f64,
    tcp: Option<TcpInfo>,
    timeouts: VecDeque<Instant>,
    /// The last transfers.
    bandwidths: VecDeque<Transfer>,
    stalls: VecDeque<(Instant, Duration)>,
    /// Since when its round trip has been high.
    high_since: Option<Instant>,
    /// When it degraded, and why.
    degraded: Option<(Instant, &'static str)>,
    /// Checks in a row another path beat it.
    pub beaten: u32,
    /// How long its last probe took to connect, hello included.
    pub handshake: Option<Duration>,
    /// When each of the last jobs on it ended, and whether it broke (a session lost mid-job).
    jobs: VecDeque<(Instant, bool)>,
}

/// What placement needs of the path a job would take ([`PathStats::way`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Way {
    /// Its connect, hello included ([`PathStats::connect_cost`]).
    pub connect: Duration,
    /// Its wire bandwidth (bytes per second), once transfers measured it.
    pub bandwidth: Option<f64>,
    /// The share of the last jobs on it that broke ([`PathStats::p_fail`]).
    pub p_fail: f64,
    pub metered: bool,
    pub degraded: bool,
}

impl Way {
    /// Whether a unit may go over it now and then whatever the estimates say, to measure it
    /// again: not when it is metered or degraded, nor when most jobs on it break.
    pub fn probe_allowed(&self) -> bool {
        !self.metered && !self.degraded && self.p_fail <= 0.5
    }
}

impl PathStats {
    pub fn new(kind: PathKind, metered: bool) -> PathStats {
        PathStats {
            kind,
            metered,
            rtts: VecDeque::new(),
            loss_ewma: 0.0,
            tcp: None,
            timeouts: VecDeque::new(),
            bandwidths: VecDeque::new(),
            stalls: VecDeque::new(),
            high_since: None,
            degraded: None,
            beaten: 0,
            handshake: None,
            jobs: VecDeque::new(),
        }
    }

    /// A job on the path ended at `now`; `broke`: a session of it was lost on the way.
    pub fn job(&mut self, now: Instant, broke: bool) {
        if self.jobs.len() >= JOBS {
            self.jobs.pop_front();
        }
        self.jobs.push_back((now, broke));
    }

    /// The share of the last jobs on the path that broke (0 before any). One that broke longer
    /// than [`STALL_WINDOW`] ago is left out: a path no job is sent over for its breaks would
    /// keep them for good. One that went well counts whenever it was.
    pub fn p_fail(&self, now: Instant) -> f64 {
        let (mut broke, mut all) = (0u32, 0u32);
        for (at, b) in &self.jobs {
            if !b || now.saturating_duration_since(*at) < STALL_WINDOW {
                broke += u32::from(*b);
                all += 1;
            }
        }
        f64::from(broke) / f64::from(all.max(1))
    }

    /// [`PathStats::bandwidth_now`], once transfers on the path measured it.
    pub fn measured_bandwidth(&self, now: Instant) -> Option<f64> {
        (!self.bandwidths.is_empty()).then(|| self.bandwidth_now(now))
    }

    /// What placement needs of the path at `now`.
    pub fn way(&mut self, now: Instant) -> Way {
        Way {
            connect: self.connect_cost(),
            bandwidth: self.measured_bandwidth(now),
            p_fail: self.p_fail(now),
            metered: self.metered,
            degraded: self.degraded(now).is_some(),
        }
    }

    /// The fixed cost of a job session on the path: its last probe's connect, else 4 round
    /// trips (its p90, else its kind's).
    pub fn connect_cost(&self) -> Duration {
        self.handshake
            .unwrap_or_else(|| self.rtt_p90().unwrap_or(self.kind.prior_rtt()) * 4)
    }

    /// A round trip measured at `now`.
    pub fn rtt(&mut self, now: Instant, rtt: Duration) {
        while self.rtts.len() >= RTTS
            || self
                .rtts
                .front()
                .is_some_and(|(t, _)| now - *t > RTT_WINDOW)
        {
            self.rtts.pop_front();
        }
        self.rtts.push_back((now, rtt));
        let least = self.min_rtt().unwrap_or(rtt);
        let rtt = self.scored_rtt();
        if rtt > least * HIGH_RTT && rtt > least + HIGH_RISE {
            let since = *self.high_since.get_or_insert(now);
            if now - since >= HIGH_FOR && self.degraded.is_none() {
                self.degrade(now, "its round trip is over 4 times its least");
            }
        } else {
            self.high_since = None;
        }
    }

    /// The kernel's TCP state of a session on the path, read at `now`.
    pub fn tcp(&mut self, now: Instant, info: TcpInfo) {
        if let Some(prev) = self.tcp {
            let sent = info.sent.saturating_sub(prev.sent);
            if sent >= 64 << 10 {
                let lost = info.retrans.saturating_sub(prev.retrans) as f64 / sent as f64;
                self.loss_ewma = 0.8 * self.loss_ewma + 0.2 * lost.min(1.0);
            }
            for _ in 0..info.timeouts.saturating_sub(prev.timeouts) {
                self.timeouts.push_back(now);
            }
        }
        while self
            .timeouts
            .front()
            .is_some_and(|t| now - *t > TIMEOUTS_WITHIN)
        {
            self.timeouts.pop_front();
        }
        if self.timeouts.len() >= TIMEOUTS {
            self.degrade(now, TIMED_OUT);
        }
        if info.rtt_us > 0 {
            self.rtt(now, Duration::from_micros(u64::from(info.rtt_us)));
        }
        self.tcp = Some(info);
    }

    /// `bytes` of wire moved in `took`, until `now`.
    pub fn bandwidth(&mut self, now: Instant, bytes: u64, took: Duration) {
        if bytes < 1 << 20 || took.is_zero() {
            return;
        }
        if self.bandwidths.len() >= BANDWIDTHS {
            self.bandwidths.pop_front();
        }
        let rate = bytes as f64 / took.as_secs_f64();
        let mut whole = rate;
        for t in &mut self.bandwidths {
            // Both ran until the earlier's end, from the later's start.
            let after = now.saturating_duration_since(t.at);
            let both = took.saturating_sub(after).min(t.took).as_secs_f64();
            whole += t.rate * both / took.as_secs_f64();
            t.whole += rate * both / t.took.as_secs_f64();
        }
        self.bandwidths.push_back(Transfer {
            at: now,
            took,
            rate,
            whole,
        });
    }

    /// Nothing came over the path for `took` at `now` while something was due.
    pub fn stall(&mut self, now: Instant, took: Duration) {
        while self
            .stalls
            .front()
            .is_some_and(|(t, _)| now - *t > STALL_WINDOW)
        {
            self.stalls.pop_front();
        }
        self.stalls.push_back((now, took));
        if took >= SILENT_FOR {
            self.degrade(now, SILENT);
        }
    }

    /// The path went from direct to relayed (Tailscale says so).
    pub fn relayed(&mut self, now: Instant) {
        self.degrade(now, "Tailscale relays it now");
    }

    fn degrade(&mut self, now: Instant, why: &'static str) {
        self.degraded = Some((now, why));
    }

    /// Why the path is degraded at `now`, if it is: within [`DEGRADED_FOR`] of its last fault,
    /// and after it until its round trip is low again.
    pub fn degraded(&mut self, now: Instant) -> Option<&'static str> {
        let (at, why) = self.degraded?;
        if now - at >= DEGRADED_FOR && self.high_since.is_none() {
            self.degraded = None;
            return None;
        }
        Some(why)
    }

    /// Whether the path is degraded at `now` for carrying nothing, not for being slow: what is
    /// under way on it won't end.
    pub fn dead(&mut self, now: Instant) -> bool {
        (self.degraded(now)).is_some_and(|why| why == SILENT || why == TIMED_OUT)
    }

    /// Whether the member was heard over the path within [`SILENT_FOR`] of `now`, and it is
    /// not degraded.
    pub fn alive(&mut self, now: Instant) -> bool {
        self.degraded(now).is_none()
            && (self.rtts.back()).is_some_and(|(t, _)| now.duration_since(*t) < SILENT_FOR)
    }

    /// The p90 of the round trips kept.
    pub fn rtt_p90(&self) -> Option<Duration> {
        let mut v: Vec<Duration> = self.rtts.iter().map(|(_, r)| *r).collect();
        if v.is_empty() {
            return None;
        }
        v.sort_unstable();
        Some(v[(v.len() * 9 / 10).min(v.len() - 1)])
    }

    /// How long a round trip takes now, to show: the median of those of the last [`NOW_FOR`],
    /// but at least of the newest [`NOW_LEAST`] (a quiet session measures seldom). One slow
    /// answer doesn't move it, and a link that got slow shows within seconds.
    pub fn rtt_now(&self, now: Instant) -> Option<Duration> {
        let mut v: Vec<Duration> = (self.rtts.iter().rev().enumerate())
            .take_while(|(i, (t, _))| *i < NOW_LEAST || now.duration_since(*t) < NOW_FOR)
            .map(|(_, (_, r))| *r)
            .collect();
        v.sort_unstable();
        v.get(v.len() / 2).copied()
    }

    /// The least round trip kept.
    pub fn min_rtt(&self) -> Option<Duration> {
        self.rtts.iter().map(|(_, r)| *r).min()
    }

    /// Whether anything was measured on the path.
    pub fn measured(&self) -> bool {
        !self.rtts.is_empty() || !self.bandwidths.is_empty()
    }

    /// The loss estimate (retransmitted share of the bytes sent).
    pub fn loss(&self) -> f64 {
        self.loss_ewma
    }

    /// Its transfers that still tell what it carries ([`SCORED_FOR`]), the newest first.
    fn lately(&self, now: Instant) -> impl Iterator<Item = &Transfer> {
        (self.bandwidths.iter().rev())
            .take_while(move |t| now.saturating_duration_since(t.at) < SCORED_FOR)
    }

    /// The most its transfers showed it to carry lately.
    pub fn top_sample(&self, now: Instant) -> Option<f64> {
        self.lately(now).map(|t| t.whole).reduce(f64::max)
    }

    /// Whether the path is lossy, or stalled lately.
    fn rough(&self, now: Instant) -> bool {
        self.loss_ewma > 0.005 || self.stalls.iter().any(|(t, _)| now - *t < STALL_WINDOW)
    }

    /// The most the path's loss allows at round trips of `rtt`.
    fn by_loss(&self, rtt: Duration) -> f64 {
        MSS * 1.22 / (rtt.as_secs_f64().max(1e-4) * self.loss_ewma.max(1e-5).sqrt())
    }

    /// The wire bandwidth jobs get on this path: its samples' geometric mean weighted to the
    /// newest (their p25 when it is [`PathStats::rough`]), else the prior of its kind, at most
    /// what its loss allows.
    pub fn bandwidth_now(&self, now: Instant) -> f64 {
        let measured = if self.rough(now) {
            low(self.bandwidths.iter().map(|t| t.rate))
        } else {
            (self.bandwidths.iter().map(|t| t.rate.max(1.0).ln()))
                .reduce(|m, b| m * (1.0 - BANDWIDTH_WEIGHT) + b * BANDWIDTH_WEIGHT)
                .map(f64::exp)
        };
        let rtt = self.rtt_p90().unwrap_or(self.kind.prior_rtt());
        (measured.unwrap_or_else(|| self.kind.prior_bandwidth())).min(self.by_loss(rtt))
    }

    /// The round trip the path is scored by: the least of the newest [`SCORED_RTTS`], else its
    /// kind's.
    fn scored_rtt(&self) -> Duration {
        (self.rtts.iter().rev().take(SCORED_RTTS))
            .map(|(_, r)| *r)
            .min()
            .unwrap_or(self.kind.prior_rtt())
    }

    /// The most the newest transfers carried, back to those of [`SCORED_TRANSFERS`] in all
    /// (their p25 when the path is [`PathStats::rough`]), and whether they took that long.
    fn shown(&self, now: Instant) -> Option<(f64, bool)> {
        if self.rough(now) {
            return Some((low(self.lately(now).map(|t| t.whole))?, true));
        }
        let (mut most, mut took) = (None, Duration::ZERO);
        for t in self.lately(now) {
            most = Some(most.map_or(t.whole, |m: f64| m.max(t.whole)));
            // Its share of the time the path moved bytes.
            took += t.took.mul_f64(t.rate / t.whole);
            if took >= SCORED_TRANSFERS {
                break;
            }
        }
        Some((most?, took >= SCORED_TRANSFERS))
    }

    /// The wire bandwidth the path is scored by when it stands to be left: what its transfers
    /// showed; while those took less than [`SCORED_TRANSFERS`] in all, at least the prior of
    /// its kind up to `ceiling`.
    pub fn carries(&self, now: Instant, ceiling: f64) -> f64 {
        let prior = self.kind.prior_bandwidth().min(ceiling);
        let b = match self.shown(now) {
            Some((b, true)) => b,
            Some((b, false)) => b.max(prior),
            None => prior,
        };
        b.min(self.by_loss(self.scored_rtt()))
    }

    /// The wire bandwidth the path is scored by when a working session would move to it from
    /// one that carries `current`: what its transfers showed, else `current` or the prior of
    /// its kind if less.
    pub fn proved(&self, now: Instant, current: f64) -> f64 {
        (self.shown(now))
            .map_or(self.kind.prior_bandwidth().min(current), |(b, _)| b)
            .min(self.by_loss(self.scored_rtt()))
    }

    /// [`PathStats::score_at`] what the path [`PathStats::carries`].
    pub fn score(&self, now: Instant, s: &Scoring) -> f64 {
        self.score_at(now, s, self.carries(now, s.ceiling))
    }

    /// The expected seconds a job moving `s.bytes` of plaintext spends on the path carrying
    /// `bandwidth`: connecting (4 round trips), moving the bytes at the compressed rate, and
    /// the stalls it would meet; ten times that on a metered path while an unmetered one is up.
    pub fn score_at(&self, now: Instant, s: &Scoring, bandwidth: f64) -> f64 {
        let (bytes, unmetered_up) = (s.bytes, s.unmetered_up);
        let rtt = self.scored_rtt().as_secs_f64();
        let p = Policy {
            bandwidth,
            sender_cores: 1,
            receiver_cores: 1,
            metered: self.metered,
        };
        let rate =
            xfer::effective_rate(&p, Profile::Binary, xfer::choose_level(&p, Profile::Binary));
        let recent: Vec<&(Instant, Duration)> = self
            .stalls
            .iter()
            .filter(|(t, _)| now - *t < STALL_WINDOW)
            .collect();
        let stalls = if recent.is_empty() {
            0.0
        } else {
            let mean =
                recent.iter().map(|(_, d)| d.as_secs_f64()).sum::<f64>() / recent.len() as f64;
            (recent.len() as f64 / 10.0).min(1.0) * mean
        };
        let t = 4.0 * rtt + bytes / rate.max(1.0) + stalls;
        if self.metered && unmetered_up {
            10.0 * t
        } else {
            t
        }
    }
}

/// The p25 of bandwidth samples: what a rough path is taken to carry.
fn low(samples: impl Iterator<Item = f64>) -> Option<f64> {
    let mut v: Vec<f64> = samples.collect();
    v.sort_by(f64::total_cmp);
    v.get(v.len() / 4).copied()
}

/// When the sessions of a link moved from one path to another.
#[derive(Debug, Default)]
pub struct Moves(VecDeque<Instant>);

impl Moves {
    /// Whether a session may move at `now` ([`HOLD`]).
    pub fn free(&self, now: Instant) -> bool {
        let within = |t: &&Instant| now.saturating_duration_since(**t) < MOVES_WITHIN;
        let n = self.0.iter().filter(within).count() as u32;
        let hold = HOLD.saturating_mul(1 << n.saturating_sub(1).min(16));
        (self.0.back())
            .is_none_or(|t| n == 0 || now.saturating_duration_since(*t) >= hold.min(HOLD_MOST))
    }

    /// A session moved at `now`.
    pub fn moved(&mut self, now: Instant) {
        self.0
            .retain(|t| now.saturating_duration_since(*t) < MOVES_WITHIN);
        self.0.push_back(now);
    }
}

/// Whether a switch from a path scoring `current` to one scoring `best` is due, counting
/// checks in `beaten`: true once `best` is at most [`SWITCH_SHARE`] of `current`, and
/// [`SWITCH_GAIN`] less, at [`SWITCH_CHECKS`] checks in a row.
pub fn switch_due(current: f64, best: f64, beaten: &mut u32) -> bool {
    if best <= current * SWITCH_SHARE && current - best >= SWITCH_GAIN {
        *beaten += 1;
    } else {
        *beaten = 0;
    }
    *beaten >= SWITCH_CHECKS
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A path that got slow is left by the next session, but what is under way on it goes on; one
    /// that carries nothing is dead.
    #[test]
    fn a_slow_path_is_degraded_and_not_dead() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut p = PathStats::new(PathKind::VpnDirect, false);
        p.rtt(t0, Duration::from_millis(5));
        for s in 1..30 {
            p.rtt(at(s), Duration::from_millis(300));
        }
        assert!(p.degraded(at(30)).is_some());
        assert!(!p.dead(at(30)));
        p.stall(at(31), SILENT_FOR);
        assert!(p.dead(at(31)));
    }

    /// The round trip shown: one slow answer doesn't move it, a link that got slow does within
    /// seconds, and a quiet session tells of its newest few.
    #[test]
    fn the_round_trip_shown_is_steady_and_follows() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let ms = Duration::from_millis;
        let mut p = PathStats::new(PathKind::VpnDirect, false);
        assert_eq!(p.rtt_now(t0), None);
        for i in 0..40 {
            p.rtt(at(i * 500), ms(if i == 38 { 900 } else { 4 }));
        }
        assert_eq!(p.rtt_now(at(20_000)), Some(ms(4)));
        for i in 40..52 {
            p.rtt(at(i * 500), ms(80));
        }
        assert_eq!(p.rtt_now(at(26_000)), Some(ms(80)), "slow for 6 s");
        // Quiet for a minute since.
        assert_eq!(p.rtt_now(at(86_000)), Some(ms(80)));
    }

    /// However often the paths say to, a session moves a few times in half an hour.
    #[test]
    fn each_move_makes_the_next_wait_longer() {
        let t0 = Instant::now();
        let mut m = Moves::default();
        let mut at = Vec::new();
        for s in 0..1800 {
            let now = t0 + Duration::from_secs(s);
            if m.free(now) {
                m.moved(now);
                at.push(s);
            }
        }
        assert_eq!(at, [0, 15, 45, 105, 225, 465, 945, 1545]);
        let later = t0 + Duration::from_secs(1545) + MOVES_WITHIN;
        assert!(m.free(later));
        m.moved(later);
        assert!(!m.free(later + HOLD / 2) && m.free(later + HOLD));
    }

    #[test]
    fn kinds_of_routes() {
        assert_eq!(PathKind::of(Route::Direct, None, None), PathKind::Cable);
        assert_eq!(
            PathKind::of(Route::Local, Some(true), None),
            PathKind::LocalWiFi
        );
        assert_eq!(
            PathKind::of(Route::Local, Some(false), None),
            PathKind::LocalWired
        );
        assert_eq!(
            PathKind::of(Route::Vpn, None, Some(Via::Derp)),
            PathKind::VpnDerp
        );
        assert_eq!(
            PathKind::of(Route::Vpn, None, Some(Via::PeerRelay)),
            PathKind::VpnPeerRelay
        );
        assert_eq!(PathKind::of(Route::Vpn, None, None), PathKind::VpnDirect);
        assert!(PathKind::Cable < PathKind::Routed);
    }

    /// A high round trip for 5 s degrades a path; a silence of 2 s does at once; 30 s later
    /// with low round trips it is good again.
    #[test]
    fn degrades_and_recovers() {
        let t0 = Instant::now();
        let mut p = PathStats::new(PathKind::LocalWired, false);
        for i in 0..10 {
            p.rtt(
                t0 + Duration::from_millis(i * 100),
                Duration::from_millis(2),
            );
        }
        assert_eq!(p.degraded(t0 + Duration::from_secs(1)), None);
        for i in 0..8 {
            p.rtt(
                t0 + Duration::from_millis(1100 + i * 100),
                Duration::from_millis(80),
            );
        }
        assert_eq!(p.degraded(t0 + Duration::from_secs(2)), None);
        p.rtt(t0 + Duration::from_secs(8), Duration::from_millis(80));
        assert!(p.degraded(t0 + Duration::from_secs(8)).is_some());
        p.rtt(t0 + Duration::from_secs(20), Duration::from_millis(2));
        assert!(
            p.degraded(t0 + Duration::from_secs(20)).is_some(),
            "within 30 s"
        );
        assert_eq!(p.degraded(t0 + Duration::from_secs(39)), None);
        p.stall(t0 + Duration::from_secs(40), Duration::from_secs(2));
        assert!(p.degraded(t0 + Duration::from_secs(40)).is_some());
    }

    /// Round trips a busy machine makes late, or that rise by too little to matter, degrade no
    /// path; ones that are all late by a lot do.
    #[test]
    fn a_busy_machine_degrades_no_path() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let us = Duration::from_micros;
        let mut p = PathStats::new(PathKind::Cable, false);
        p.rtt(t0, us(500));
        for i in 1..60 {
            p.rtt(at(i * 500), us(if i % 6 == 0 { 700 } else { 90_000 }));
            assert_eq!(p.degraded(at(i * 500)), None, "some are prompt");
        }
        for i in 60..120 {
            p.rtt(at(i * 500), us(20_000));
            assert_eq!(p.degraded(at(i * 500)), None, "20 ms is no fault");
        }
        for i in 120..140 {
            p.rtt(at(i * 500), us(90_000));
        }
        assert!(p.degraded(at(70_000)).is_some());
    }

    /// A path that fails again while it is degraded is passed over from then on.
    #[test]
    fn a_new_fault_renews_a_degraded_path() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut p = PathStats::new(PathKind::LocalWired, false);
        p.stall(at(0), SILENT_FOR);
        p.stall(at(29), SILENT_FOR);
        assert!(p.degraded(at(31)).is_some());
        assert!(p.degraded(at(58)).is_some());
        assert_eq!(p.degraded(at(59)), None);
    }

    /// Transfers that shared a path show together what it carries, and one measured long ago
    /// says nothing about another now.
    #[test]
    fn shared_and_old_transfers() {
        let t0 = Instant::now();
        let later = t0 + Duration::from_secs(3600);
        let mut idle = PathStats::new(PathKind::LocalWiFi, false);
        idle.bandwidth(t0, 30 << 20, Duration::from_secs(1));
        assert_eq!(idle.proved(t0, 7e6), (30 << 20) as f64);
        assert_eq!(idle.proved(later, 7e6), 7e6);
        // 16 pulls at once over 112 MB/s, 7 MB/s each.
        let mut busy = PathStats::new(PathKind::LocalWired, false);
        for _ in 0..16 {
            busy.bandwidth(later, 7 << 20, Duration::from_secs(1));
        }
        assert_eq!(busy.top_sample(later), Some((112 << 20) as f64));
        assert!(busy.bandwidth_now(later) < 8e6, "what each got");
        let s = Scoring::of(later, [&idle, &busy].into_iter());
        let theirs = idle.score_at(
            later,
            &s,
            idle.proved(later, busy.carries(later, s.ceiling)),
        );
        assert!(busy.score(later, &s) <= theirs);
        // One that shared the path for half its time counts the other for that half.
        let mut p = PathStats::new(PathKind::LocalWired, false);
        p.bandwidth(t0, 20 << 20, Duration::from_secs(1));
        let half = t0 + Duration::from_millis(500);
        p.bandwidth(half, 10 << 20, Duration::from_secs(1));
        assert_eq!(p.top_sample(half), Some((25 << 20) as f64));
    }

    /// Scores follow the kind before measuring, and the measures after: a slow, lossy path
    /// scores worse than a fast one, a metered one far worse while another is up.
    #[test]
    fn scores() {
        let now = Instant::now();
        let t = Scoring::typical();
        let cable = PathStats::new(PathKind::Cable, false);
        let derp = PathStats::new(PathKind::VpnDerp, false);
        assert!(cable.score(now, &t) < derp.score(now, &t));
        let mut fast = PathStats::new(PathKind::LocalWired, false);
        fast.bandwidth(now, 100 << 20, Duration::from_secs(1));
        let mut slow = PathStats::new(PathKind::LocalWired, false);
        slow.bandwidth(now, 2 << 20, Duration::from_secs(16));
        assert!(slow.score(now, &t) > 3.0 * fast.score(now, &t));
        // A path not measured is taken to carry no more than the most any path carried.
        let fresh = PathStats::new(PathKind::Cable, false);
        let both = Scoring::of(now, [&slow, &fresh].into_iter());
        assert_eq!(both.ceiling, (2 << 20) as f64 / 16.0);
        assert!((fresh.score(now, &both) - slow.score(now, &both)).abs() < 0.1);
        // The newest sample weighs half, on a log scale: a drop of orders of magnitude shows
        // at once.
        let then = now + Duration::from_secs(9);
        slow.bandwidth(then, 128 << 20, Duration::from_secs(2));
        let mixed = slow.bandwidth_now(now);
        let want = ((2 << 20) as f64 / 16.0 * (64 << 20) as f64).sqrt();
        assert!((mixed - want).abs() < 1.0, "{mixed} against {want}");
        // While transfers took little in all, a slow one may be a busy machine's: the path
        // scores as before. Once they took long enough, the best of them counts.
        let mut busy = fast.clone();
        busy.bandwidth(
            now + Duration::from_secs(1),
            1 << 20,
            Duration::from_millis(400),
        );
        assert_eq!(busy.score(now, &t), fast.score(now, &t));
        assert!(busy.bandwidth_now(now) < 20e6, "what jobs got");
        for i in 2..7 {
            busy.bandwidth(
                now + Duration::from_secs(i),
                1 << 20,
                Duration::from_millis(400),
            );
        }
        assert!(busy.score(now, &t) > 3.0 * fast.score(now, &t));
        // A session moves for what a path showed, not for what one of its kind may carry.
        let wired = PathStats::new(PathKind::LocalWired, false);
        assert_eq!(wired.proved(now, 3e6), 3e6);
        assert_eq!(fast.proved(now, 3e6), (100 << 20) as f64);
        // A few late round trips among prompt ones are a busy machine's; all late, the path's.
        let mut late = PathStats::new(PathKind::LocalWired, false);
        late.rtt(now, Duration::from_millis(1));
        for _ in 1..SCORED_RTTS {
            late.rtt(now, Duration::from_millis(150));
        }
        let mut prompt = PathStats::new(PathKind::LocalWired, false);
        prompt.rtt(now, Duration::from_millis(1));
        assert_eq!(late.score(now, &t), prompt.score(now, &t));
        late.rtt(now, Duration::from_millis(150));
        assert!(late.score(now, &t) > prompt.score(now, &t) + 0.5);
        let mut lossy = fast.clone();
        lossy.rtt(now, Duration::from_millis(50));
        lossy.loss_ewma = 0.05;
        assert!(lossy.bandwidth_now(now) < 1e6);
        let metered = PathStats::new(PathKind::LocalWired, true);
        let up = Scoring {
            unmetered_up: true,
            ..t
        };
        assert!(metered.score(now, &up) > 5.0 * metered.score(now, &t));
    }

    /// Breaks count over the last 20 jobs; a path most of whose jobs break, or a metered or
    /// degraded one, takes no probe units.
    #[test]
    fn breaks_and_probes() {
        let now = Instant::now();
        let mut p = PathStats::new(PathKind::LocalWired, false);
        assert!(p.way(now).probe_allowed());
        for i in 0..30 {
            p.job(now, i % 3 == 0);
        }
        let share = p.p_fail(now);
        assert!((share - 6.0 / 20.0).abs() < 1e-9, "{share}");
        for _ in 0..12 {
            p.job(now, true);
        }
        assert!(!p.way(now).probe_allowed());
        let mut m = PathStats::new(PathKind::LocalWired, true);
        assert!(!m.way(now).probe_allowed());
        let mut d = PathStats::new(PathKind::LocalWired, false);
        d.stall(now, SILENT_FOR);
        assert!(!d.way(now).probe_allowed());
        assert_eq!(d.way(now).bandwidth, None);
        d.bandwidth(now, 8 << 20, Duration::from_secs(1));
        assert!(d.way(now).bandwidth.is_some());
    }

    /// A path whose jobs broke long ago takes jobs again, though none went well since; and one
    /// that breaks now does not weigh more for the last good jobs being old.
    #[test]
    fn breaks_are_forgotten_and_good_jobs_are_not() {
        let now = Instant::now();
        let later = now + STALL_WINDOW;
        let mut p = PathStats::new(PathKind::LocalWired, false);
        for _ in 0..JOBS {
            p.job(now, true);
        }
        assert!(!p.way(now).probe_allowed());
        assert_eq!(p.p_fail(later), 0.0);
        assert!(p.way(later).probe_allowed());
        let mut p = PathStats::new(PathKind::LocalWired, false);
        for _ in 0..JOBS {
            p.job(now, false);
        }
        p.job(later, true);
        assert_eq!(p.p_fail(later), 1.0 / 20.0);
        assert!(p.way(later).probe_allowed());
    }

    #[test]
    fn switches_after_three_clear_wins() {
        let mut n = 0;
        assert!(!switch_due(1.0, 0.6, &mut n));
        assert!(!switch_due(1.0, 0.6, &mut n));
        assert!(!switch_due(1.0, 0.8, &mut n), "not clear: starts over");
        assert!(!switch_due(1.0, 0.5, &mut n));
        assert!(!switch_due(1.0, 0.5, &mut n));
        assert!(switch_due(1.0, 0.5, &mut n));
        let mut n = 0;
        for _ in 0..5 {
            assert!(!switch_due(0.06, 0.02, &mut n), "too little to gain");
        }
    }
}
