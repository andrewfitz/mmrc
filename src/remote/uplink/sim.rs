//! A build over peers at ends of links, on a clock of its own: when its last unit is done, and
//! when the first one starts compiling on a peer. The queue under test is the daemon's
//! ([`Queue`]); [`How::SideBySide`] is what it replaces: every placed unit sends at once and
//! holds one of the peer's slots meanwhile. Each unit's time there is predicted as it is
//! placed: by [`PeerModel`], or by the [`Shares`] it replaces.

use super::*;
use crate::remote::estimate::{JobSample, Moves, PeerModel, buffer, slot_wait, worth_waiting_for};

const TICK: Duration = Duration::from_millis(50);
const RTT: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum How {
    SideBySide,
    Queued,
}

/// What a unit makes of a peer whose slots are all taken.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Full {
    /// Nothing: it goes to the best peer with room.
    PassedOver,
    /// It waits for that peer if it would be done clearly sooner there, its wait included.
    Weighed,
    /// Weighed too, but as many as it needs for its next slots go there and wait
    /// ([`buffer`]).
    Buffered,
}

#[derive(Clone, Copy)]
struct Machine {
    slots: usize,
    /// Its compile time over this machine's.
    speed: f64,
    /// Bytes per second to it and back.
    up: f64,
    down: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum At {
    Waiting,
    /// Compiling here until.
    Here(Duration),
    /// To a machine: bytes left, from when on they may go.
    Sending(usize, f64, Duration),
    /// There, waiting for a slot.
    Arrived(usize),
    Compiling(usize, Duration),
    /// Its outputs on their way until.
    Back(Duration),
    Done,
}

struct Job {
    compile: Duration,
    bytes: f64,
    out: f64,
    at: At,
    ticket: u64,
    /// Where it was sent and when, what was expected (uncorrected too), when its first frame
    /// went and when it had arrived.
    placed: Option<(usize, Duration)>,
    expected: (f64, f64),
    first: Option<Duration>,
    arrived: Duration,
    /// How long it waited there for a slot.
    queued: Duration,
}

/// Peer time as it was learned before: each job's own share of the link for its rate, every
/// other job's bytes on top at that same rate, one factor on the whole.
struct Shares {
    moved: f64,
    took: f64,
    bias: f64,
}

impl Shares {
    /// Uncorrected.
    fn expect(&self, own: f64, bytes: f64) -> f64 {
        own + if self.moved > 0.0 {
            bytes * self.took / self.moved
        } else {
            0.0
        }
    }

    fn factor(&self) -> f64 {
        self.bias.exp().clamp(0.25, 4.0)
    }
}

#[derive(Clone, Copy)]
struct Ran {
    all: Duration,
    /// When the first compile started on a peer, and the tenth.
    first: Duration,
    tenth: Duration,
    there: usize,
    /// Slot time the peers' slots compiled, over what they had until the end.
    used: f64,
    /// The median over the units sent of how far off their expected time was, in percent.
    off: f64,
}

impl std::fmt::Debug for Ran {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "done at {:.0} s, first compile there at {:.1} s, tenth at {:.1} s, {} there, slots \
             there {:.0}% in use, estimates off by {:.0}%",
            self.all.as_secs_f64(),
            self.first.as_secs_f64(),
            self.tenth.as_secs_f64(),
            self.there,
            self.used * 100.0,
            self.off
        )
    }
}

/// `n` units of 2 to 50 s with 0.1 MB to `most` bytes to send each, as many between 1 and
/// 10 MB as between 10 and 100, as a build ready to start has them.
fn units(n: u64, most: f64) -> Vec<Job> {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x >> 11) as f64 / (1u64 << 53) as f64
    };
    (0..n)
        .map(|_| Job {
            compile: Duration::from_secs_f64(2.0 * 25f64.powf(next())),
            bytes: 1e5 * (most / 1e5).powf(next()),
            out: 1e6 * 20f64.powf(next()),
            at: At::Waiting,
            ticket: 0,
            placed: None,
            expected: (0.0, 0.0),
            first: None,
            arrived: Duration::ZERO,
            queued: Duration::ZERO,
        })
        .collect()
}

fn run(how: How, here: usize, peers: &[Machine], jobs: Vec<Job>) -> Ran {
    run_with(how, Full::PassedOver, here, peers, jobs)
}

fn run_with(how: How, full: Full, here: usize, peers: &[Machine], jobs: Vec<Job>) -> Ran {
    run_looking(how, full, here, peers, jobs, TICK)
}

/// [`run_with`], the units looking for a peer every `look` only.
fn run_looking(
    how: How,
    full: Full,
    here: usize,
    peers: &[Machine],
    mut jobs: Vec<Job>,
    look: Duration,
) -> Ran {
    let t0 = Instant::now();
    let mut links: Vec<Queue> = peers.iter().map(|_| Queue::default()).collect();
    let mut now = Duration::ZERO;
    let mut started = Vec::new();
    let mut busy = 0.0;
    let mut errors = Vec::new();
    let mut models: Vec<PeerModel> = peers.iter().map(|_| PeerModel::default()).collect();
    let mut shares: Vec<Shares> = (peers.iter())
        .map(|_| Shares {
            moved: 0.0,
            took: 0.0,
            bias: 0.0,
        })
        .collect();
    // Longest first, as the queue here has them.
    jobs.sort_by_key(|j| std::cmp::Reverse(j.compile));
    while jobs.iter().any(|j| j.at != At::Done) {
        now += TICK;
        assert!(now < Duration::from_secs(100_000), "never done");
        let clock = t0 + now;
        for j in &mut jobs {
            if let (At::Back(t), Some((p, placed))) = (j.at, j.placed)
                && t <= now
            {
                let (m, took) = (&peers[p], (now - placed).as_secs_f64());
                let compile = j.compile.mul_f64(m.speed);
                let (raw, said) = j.expected;
                errors.push((took / said).ln().abs());
                let first = j.first.unwrap_or(placed);
                let s = &mut shares[p];
                s.bias += ((took / raw).ln() - s.bias) * 0.1;
                s.moved = s.moved * 0.95 + j.bytes + j.out;
                s.took = s.took * 0.95 + (j.arrived - first).as_secs_f64() + j.out / m.down;
                let speed = links[p].speed([p as u8; 16], clock);
                let sample = JobSample {
                    overhead: (now - placed).saturating_sub(compile + (first - placed) + j.queued)
                        + RTT,
                    bytes: (j.bytes + j.out) as u64,
                    compile,
                    here: Some(j.compile),
                    moving: speed.map(|r| (j.bytes as u64, Duration::from_secs_f64(j.bytes / r))),
                    packed: Some((j.bytes as u64, j.bytes as u64)),
                    broke: false,
                };
                models[p].record(sample, clock);
                links[p].leave(j.ticket, clock);
            }
            j.at = match j.at {
                At::Here(t) | At::Back(t) if t <= now => At::Done,
                At::Compiling(p, t) if t <= now => {
                    At::Back(now + RTT + Duration::from_secs_f64(j.out / peers[p].down))
                }
                a => a,
            };
        }
        let mut free = here - jobs.iter().filter(|j| matches!(j.at, At::Here(_))).count();
        for j in &mut jobs {
            if free > 0 && j.at == At::Waiting {
                j.at = At::Here(now + j.compile);
                free -= 1;
            }
        }
        if now.as_millis().is_multiple_of(look.as_millis()) {
            place(
                how, full, here, peers, &mut links, &mut jobs, now, clock, &models, &shares,
            );
        }
        // The links move.
        for (p, m) in peers.iter().enumerate() {
            let mine: Vec<usize> = (0..jobs.len())
                .filter(|i| matches!(jobs[*i].at, At::Sending(q, _, from) if q == p && from <= now))
                .collect();
            let go: Vec<usize> = match how {
                How::SideBySide => mine,
                How::Queued => (mine.into_iter())
                    .filter(|i| links[p].turn(jobs[*i].ticket, clock))
                    .collect(),
            };
            let each = m.up * TICK.as_secs_f64() / go.len().max(1) as f64;
            for i in go {
                let At::Sending(_, left, from) = jobs[i].at else {
                    continue;
                };
                let sent = each.min(left) as u64;
                jobs[i].first.get_or_insert(now - TICK);
                jobs[i].arrived = now;
                links[p].sent(jobs[i].ticket, sent, sent, TICK.mul_f64(0.95), clock);
                jobs[i].at = if left - each <= 0.0 {
                    links[p].rests(jobs[i].ticket, true, clock);
                    At::Arrived(p)
                } else {
                    At::Sending(p, left - each, from)
                };
            }
            // The peer's slots.
            let mut slots = m.slots
                - (jobs.iter())
                    .filter(|j| matches!(j.at, At::Compiling(q, _) if q == p))
                    .count();
            busy += (m.slots - slots) as f64 * TICK.as_secs_f64();
            for j in &mut jobs {
                if slots > 0 && j.at == At::Arrived(p) {
                    j.queued = now.saturating_sub(j.arrived);
                    j.at = At::Compiling(p, now + j.compile.mul_f64(m.speed));
                    started.push(now);
                    slots -= 1;
                }
            }
        }
        // A job still sending is taken back when a slot here is free.
        if how == How::Queued && !jobs.iter().any(|j| j.at == At::Waiting) {
            for j in &mut jobs {
                let At::Sending(p, left, _) = j.at else {
                    continue;
                };
                let ahead = links[p].before(
                    Some(j.ticket),
                    links[p]
                        .uploads
                        .get(&j.ticket)
                        .map_or(worth(j).rank(left as u64), |u| u.rank(clock)),
                    clock,
                );
                let own = left * models[p].per_byte(None, clock);
                if free > 0 && ahead.as_secs_f64() + own > j.compile.as_secs_f64() {
                    links[p].leave(j.ticket, clock);
                    j.at = At::Here(now + j.compile);
                    j.placed = None;
                    free -= 1;
                }
            }
        }
    }
    errors.sort_by(f64::total_cmp);
    let had: usize = peers.iter().map(|m| m.slots).sum();
    Ran {
        all: now,
        first: started.first().copied().unwrap_or(now),
        tenth: started.get(9).copied().unwrap_or(now),
        there: started.len(),
        used: busy / (had as f64 * now.as_secs_f64()).max(1.0),
        off: (errors.get(errors.len() / 2)).map_or(0.0, |e| (e.exp() - 1.0) * 100.0),
    }
}

fn worth(j: &Job) -> Worth {
    Worth {
        critical: false,
        saves: j.compile.as_secs_f64(),
    }
}

/// Send the units waiting here that are expected to be done sooner on a peer with room.
#[allow(clippy::too_many_arguments)]
fn place(
    how: How,
    full: Full,
    here: usize,
    peers: &[Machine],
    links: &mut [Queue],
    jobs: &mut [Job],
    now: Duration,
    clock: Instant,
    models: &[PeerModel],
    shares: &[Shares],
) {
    let mut ahead_here: f64 = (jobs.iter())
        .map(|j| match j.at {
            At::Here(t) => t.saturating_sub(now).as_secs_f64(),
            _ => 0.0,
        })
        .sum();
    let typical = jobs.iter().map(|j| j.compile).sum::<Duration>() / jobs.len() as u32;
    let mut waiting = vec![0u32; peers.len()];
    for i in 0..jobs.len() {
        if jobs[i].at != At::Waiting {
            continue;
        }
        let wait = Duration::from_secs_f64(ahead_here / here as f64);
        ahead_here += jobs[i].compile.as_secs_f64();
        let mut best: Option<(f64, f64, usize)> = None;
        let mut best_full: Option<(f64, usize)> = None;
        for (p, m) in peers.iter().enumerate() {
            let held = (jobs.iter())
                .filter(|j| match j.at {
                    At::Sending(q, ..) => q == p && how == How::SideBySide,
                    At::Arrived(q) | At::Compiling(q, _) => q == p,
                    _ => false,
                })
                .count();
            // Those on their way with little to send.
            let light = (jobs.iter())
                .filter(|j| {
                    matches!(j.at, At::Sending(q, ..) if q == p)
                        && how == How::Queued
                        && j.bytes <= SMALL as f64
                })
                .count();
            let share = models[p].compiling_share();
            let taken = held + (light as f64 * share).ceil() as usize;
            let busy = (jobs.iter())
                .filter(|j| matches!(j.at, At::Compiling(q, _) if q == p))
                .count();
            // One that goes to wait there: the jobs before it.
            let behind = (held + light).saturating_sub(m.slots) as u32;
            let buffers = full == Full::Buffered && behind < buffer(busy as u32, share);
            let is_full = taken >= m.slots && !buffers;
            if is_full && full == Full::PassedOver {
                continue;
            }
            let j = &jobs[i];
            let own = (j.compile.mul_f64(m.speed) + RTT * 3).as_secs_f64();
            let (raw, there) = match how {
                How::SideBySide => {
                    let queued: f64 = (jobs.iter())
                        .filter(|j| matches!(j.at, At::Sending(q, ..) | At::Arrived(q) if q == p))
                        .map(|j| j.bytes)
                        .sum();
                    let raw = shares[p].expect(own, j.bytes + j.out + queued);
                    (raw, raw * shares[p].factor())
                }
                How::Queued => {
                    let ahead = links[p].ahead(worth(j), j.bytes as u64, clock);
                    let moves = Moves {
                        up: j.bytes as u64,
                        down: j.out as u64,
                    };
                    let zero = Duration::ZERO;
                    let f = models[p].expect(None, j.compile, moves, ahead, zero, zero, clock);
                    // Nothing known yet: a peer is tried.
                    let (f, sending) = f.map_or((own, zero), |f| (f.time.as_secs_f64(), f.sending));
                    let wait = if buffers && taken >= m.slots {
                        let each = typical.mul_f64(models[p].speed(clock));
                        slot_wait(busy as u32, behind, each).saturating_sub(sending)
                    } else {
                        zero
                    };
                    (f, f + wait.as_secs_f64())
                }
            };
            if is_full {
                let each = typical.mul_f64(models[p].speed(clock));
                let before = waiting[p] + (taken - m.slots) as u32;
                let done = there + slot_wait(m.slots as u32, before, each).as_secs_f64();
                if best_full.is_none_or(|(b, _)| done < b) {
                    best_full = Some((done, p));
                }
            } else if best.is_none_or(|(b, ..)| there < b) {
                best = Some((there, raw, p));
            }
        }
        let Some((there, raw, p)) = best else {
            continue;
        };
        let j = &mut jobs[i];
        if there >= (j.compile + wait).as_secs_f64() {
            continue;
        }
        if let Some((done, q)) = best_full
            && worth_waiting_for(
                Duration::from_secs_f64(done),
                Duration::from_secs_f64(there),
            )
        {
            waiting[q] += 1;
            continue;
        }
        let w = worth(j);
        if how == How::Queued && !links[p].place(i as u64, w, j.bytes as u64, clock) {
            continue;
        }
        j.ticket = links[p].enter(
            w,
            j.bytes as u64,
            models[p].per_byte(None, clock),
            [p as u8; 16],
        );
        j.placed = Some((p, now));
        j.expected = (raw, there);
        j.at = At::Sending(p, j.bytes, now + RTT);
    }
}

const SLOW: Machine = Machine {
    slots: 14,
    speed: 0.8,
    up: 2.0e6,
    down: 26.0e6,
};

/// Units with little to send, on a peer far away whose word on its slots comes twice a second:
/// with some of them waiting there for its next slots, those stay busy and the build ends
/// sooner; with few units left, none waits there longer than it would here.
#[test]
fn a_peers_slots_dont_run_dry() {
    let far = Machine {
        slots: 14,
        speed: 0.9,
        up: 2e6,
        down: 20e6,
    };
    let light = |n: u64, quick: f64| {
        let mut jobs = units(n, 2e5);
        for j in &mut jobs {
            j.compile = j.compile.div_f64(quick);
            j.out /= 10.0;
        }
        jobs
    };
    for (n, quick, gains) in [(600, 2.0, true), (600, 8.0, true), (40, 2.0, false)] {
        let look = Duration::from_millis(500);
        let r = |full| run_looking(How::Queued, full, 18, &[far], light(n, quick), look);
        let (old, new) = (r(Full::Weighed), r(Full::Buffered));
        println!(
            "{n} units, {quick} times quicker\n  none waits there: {old:?}\n  some do:          {new:?}"
        );
        if gains {
            assert!(new.used > old.used + 0.05, "{new:?} against {old:?}");
            assert!(new.all < old.all, "{new:?} against {old:?}");
        } else {
            assert!(new.all <= old.all.mul_f64(1.05), "{new:?} against {old:?}");
        }
    }
}

/// Three machines: this one, a fast one and one several times slower, both near. Waiting for a
/// slot on the fast one, once it is full, ends a short build sooner than giving the slow one
/// what it has room for. With some of the units waiting there no build ends later than either
/// without them or with a full one passed over.
#[test]
fn a_full_fast_peer_is_waited_for() {
    let near = |slots, speed| Machine {
        slots,
        speed,
        up: 100e6,
        down: 100e6,
    };
    for (n, here, fast, slow, gains) in [
        (30, 4, near(8, 0.5), near(8, 4.0), true),
        (60, 4, near(8, 0.5), near(8, 4.0), false),
        (300, 8, near(16, 0.7), near(8, 3.0), false),
        (100, 8, near(8, 1.0), near(8, 1.2), false),
    ] {
        let r = |full| run_with(How::Queued, full, here, &[fast, slow], units(n, 5e6));
        let (old, weighed) = (r(Full::PassedOver), r(Full::Weighed));
        let new = r(Full::Buffered);
        println!(
            "{n} units\n  passed over: {old:?}\n  weighed:     {weighed:?}\n  buffered:    {new:?}"
        );
        let least = old.all.min(weighed.all);
        assert!(new.all <= least.mul_f64(1.02), "{new:?} against {least:?}");
        if gains {
            assert!(new.all < old.all.mul_f64(0.9), "{new:?} against {old:?}");
        }
    }
}

/// A peer of 14 slots behind 2 MB/s, 18 slots here: more of the build compiles there, and the
/// build ends sooner.
#[test]
fn a_slow_link_sends_what_pays() {
    for most in [100e6, 1000e6] {
        let old = run(How::SideBySide, 18, &[SLOW], units(300, most));
        let new = run(How::Queued, 18, &[SLOW], units(300, most));
        println!(
            "up to {} MB each\n  side by side: {old:?}\n  queued:       {new:?}",
            most / 1e6
        );
        assert!(new.all < old.all, "{new:?} against {old:?}");
        assert!(new.tenth < old.tenth, "{new:?} against {old:?}");
        assert!(new.off < old.off / 2.0, "{new:?} against {old:?}");
    }
}
