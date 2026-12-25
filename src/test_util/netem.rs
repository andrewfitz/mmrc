//! A TCP proxy on 127.0.0.1 that makes a link slow, late, lossy or dead, for tests: each
//! direction forwards through a delay line and a token bucket under a [`Plan`] that can change
//! while it runs. No root is needed: loss shows only as what it does to the application
//! (segments held back, throughput dips).

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Bytes read from one side at a time, and the unit of [`Plan::stall`].
pub const SEGMENT: usize = 64 << 10;
/// Bytes written at a time under a rate.
const PIECE: usize = 16 << 10;
/// How often a held direction checks its plan again.
const TICK: Duration = Duration::from_millis(5);

/// How one direction behaves.
#[derive(Clone, Debug, Default)]
pub struct Plan {
    /// Bytes per second; `None`: as fast as it goes.
    pub rate: Option<f64>,
    /// One-way delay of every byte.
    pub delay: Duration,
    /// Up to this much more delay, at random (bytes stay in order).
    pub jitter: Duration,
    /// With probability `.0` per [`SEGMENT`], hold that segment for `.1`.
    pub stall: Option<(f64, Duration)>,
    /// Forward nothing, and read nothing, while set; both connections stay open.
    pub blackhole: bool,
    /// Cut the connection carrying them once this many more bytes have gone this way.
    pub cut_after: Option<u64>,
    /// Every `.0`, hold everything for `.1`.
    pub periodic: Option<(Duration, Duration)>,
    /// The connections share `rate` (one link), instead of each having it to itself.
    pub shared: bool,
}

impl Plan {
    /// A link of `bits` per second and `rtt` round trip (half of it each way).
    pub fn link(bits: f64, rtt: Duration) -> Plan {
        Plan {
            rate: Some(bits / 8.0),
            delay: rtt / 2,
            ..Plan::default()
        }
    }
}

/// One direction: its plan, the bytes it forwarded, and when a shared rate is free next.
#[derive(Default)]
struct Way {
    plan: Mutex<Plan>,
    moved: AtomicU64,
    next_free: Mutex<Option<Instant>>,
}

/// The two sockets of one proxied connection.
struct Conn {
    a: TcpStream,
    b: TcpStream,
    dead: Arc<AtomicBool>,
}

impl Conn {
    /// End both sides with a reset (linger 0).
    fn cut(&self) {
        self.dead.store(true, Ordering::SeqCst);
        for s in [&self.a, &self.b] {
            let _ = socket2::SockRef::from(s).set_linger(Some(Duration::ZERO));
            let _ = s.shutdown(Shutdown::Both);
        }
    }
}

/// A running proxy. Dropping it stops new connections; open ones run on, out of any blackhole:
/// they end when either side ends them.
pub struct Proxy {
    at: SocketAddr,
    /// Client to target.
    up: Arc<Way>,
    /// Target to client.
    down: Arc<Way>,
    conns: Arc<Mutex<Vec<Conn>>>,
    refusing: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl Proxy {
    /// A proxy to `to`, forwarding as fast as it goes until told otherwise.
    pub fn start(to: SocketAddr) -> Proxy {
        let l = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
        let at = l.local_addr().expect("its address");
        let p = Proxy {
            at,
            up: Arc::default(),
            down: Arc::default(),
            conns: Arc::default(),
            refusing: Arc::default(),
            stop: Arc::default(),
        };
        let (up, down, conns) = (p.up.clone(), p.down.clone(), p.conns.clone());
        let (refusing, stop) = (p.refusing.clone(), p.stop.clone());
        std::thread::spawn(move || {
            for a in l.incoming() {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                let Ok(a) = a else { continue };
                if refusing.load(Ordering::SeqCst) {
                    let _ = socket2::SockRef::from(&a).set_linger(Some(Duration::ZERO));
                    continue;
                }
                let Ok(b) = TcpStream::connect(to) else {
                    continue;
                };
                let _ = a.set_nodelay(true);
                let _ = b.set_nodelay(true);
                small_buffers(&a);
                small_buffers(&b);
                let dead = Arc::new(AtomicBool::new(false));
                let (Ok(a2), Ok(b2), Ok(a3), Ok(b3)) =
                    (a.try_clone(), b.try_clone(), a.try_clone(), b.try_clone())
                else {
                    continue;
                };
                let mut all = conns.lock().unwrap_or_else(|p| p.into_inner());
                all.retain(|c| !c.dead.load(Ordering::SeqCst));
                all.push(Conn {
                    a: a3,
                    b: b3,
                    dead: dead.clone(),
                });
                drop(all);
                let (u, d) = (up.clone(), down.clone());
                let conns_u = conns.clone();
                let conns_d = conns.clone();
                let dead2 = dead.clone();
                std::thread::spawn(move || forward(a, b2, u, dead, conns_u));
                std::thread::spawn(move || forward(b, a2, d, dead2, conns_d));
            }
        });
        p
    }

    /// Where clients connect.
    pub fn addr(&self) -> SocketAddr {
        self.at
    }

    /// Change the client-to-target direction's plan.
    pub fn up(&self, f: impl FnOnce(&mut Plan)) {
        f(&mut self.up.plan.lock().unwrap_or_else(|p| p.into_inner()));
    }

    /// Change the target-to-client direction's plan.
    pub fn down(&self, f: impl FnOnce(&mut Plan)) {
        f(&mut self.down.plan.lock().unwrap_or_else(|p| p.into_inner()));
    }

    /// Change both directions' plans.
    pub fn both(&self, f: impl Fn(&mut Plan)) {
        self.up(&f);
        self.down(&f);
    }

    /// Cut every open connection now (a reset to both sides).
    pub fn cut_all(&self) {
        let mut all = self.conns.lock().unwrap_or_else(|p| p.into_inner());
        for c in all.drain(..) {
            c.cut();
        }
    }

    /// Cut every open connection after `after`.
    pub fn cut_in(&self, after: Duration) {
        let conns = self.conns.clone();
        std::thread::spawn(move || {
            std::thread::sleep(after);
            for c in conns.lock().unwrap_or_else(|p| p.into_inner()).drain(..) {
                c.cut();
            }
        });
    }

    /// While set, new connections are reset as they arrive.
    pub fn refuse(&self, on: bool) {
        self.refusing.store(on, Ordering::SeqCst);
    }

    /// Bytes forwarded so far: client to target, and target to client.
    pub fn moved(&self) -> (u64, u64) {
        (
            self.up.moved.load(Ordering::SeqCst),
            self.down.moved.load(Ordering::SeqCst),
        )
    }

    /// Open connections.
    pub fn open(&self) -> usize {
        let all = self.conns.lock().unwrap_or_else(|p| p.into_inner());
        all.iter()
            .filter(|c| !c.dead.load(Ordering::SeqCst))
            .count()
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.both(|p| p.blackhole = false);
        let _ = TcpStream::connect(self.at);
    }
}

/// Hold little of what `s` carries in the kernel: Linux lets loopback buffers grow to many
/// megabytes, which would count as gone before the slow link ever took them.
fn small_buffers(s: &TcpStream) {
    if cfg!(target_os = "linux") {
        let s = socket2::SockRef::from(s);
        let _ = s.set_recv_buffer_size(2 * SEGMENT);
        let _ = s.set_send_buffer_size(2 * SEGMENT);
    }
}

/// A random number in [0, 1).
fn uniform() -> f64 {
    let mut b = [0u8; 8];
    let _ = getrandom::getrandom(&mut b);
    (u64::from_le_bytes(b) >> 11) as f64 / (1u64 << 53) as f64
}

fn plan_of(way: &Way) -> Plan {
    way.plan.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

/// Forward `from` to `to` under `way`'s plan until either ends: a reader thread feeds a
/// delay line, this thread writes it out.
fn forward(
    mut from: TcpStream,
    mut to: TcpStream,
    way: Arc<Way>,
    dead: Arc<AtomicBool>,
    conns: Arc<Mutex<Vec<Conn>>>,
) {
    let first = plan_of(&way);
    let bdp = first.rate.unwrap_or(1e9) * (first.delay + first.jitter).as_secs_f64();
    let cap = (bdp / SEGMENT as f64) as usize + 8;
    let (tx, rx): (SyncSender<(Instant, Vec<u8>)>, Receiver<_>) = sync_channel(cap);
    let reader_way = way.clone();
    let reader_dead = dead.clone();
    std::thread::spawn(move || {
        let mut last = Instant::now();
        loop {
            while plan_of(&reader_way).blackhole && !reader_dead.load(Ordering::SeqCst) {
                std::thread::sleep(TICK);
            }
            let mut b = vec![0u8; SEGMENT];
            let n = match from.read(&mut b) {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            b.truncate(n);
            let p = plan_of(&reader_way);
            let extra = p.jitter.mul_f64(uniform());
            let due = (Instant::now() + p.delay + extra).max(last);
            last = due;
            if tx.send((due, b)).is_err() {
                return;
            }
        }
    });
    let started = Instant::now();
    let mut next_free = Instant::now();
    let mut periodic_at: Option<Instant> = None;
    let wait = |until: Instant| {
        let now = Instant::now();
        if until > now {
            std::thread::sleep(until - now);
        }
    };
    loop {
        if dead.load(Ordering::SeqCst) {
            break;
        }
        let (due, b) = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(x) => x,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        wait(due);
        let mut p = plan_of(&way);
        while p.blackhole && !dead.load(Ordering::SeqCst) {
            std::thread::sleep(TICK);
            p = plan_of(&way);
        }
        if let Some((every, hold)) = p.periodic {
            let at = *periodic_at.get_or_insert(started + every);
            if Instant::now() >= at {
                std::thread::sleep(hold);
                periodic_at = Some(at + every);
            }
        } else {
            periodic_at = None;
        }
        if let Some((prob, hold)) = p.stall
            && uniform() < prob
        {
            std::thread::sleep(hold);
        }
        let mut data = &b[..];
        let mut cut = false;
        if let Some(left) = p.cut_after {
            let mut plan = way.plan.lock().unwrap_or_else(|p| p.into_inner());
            if (data.len() as u64) >= left {
                data = &data[..left as usize];
                plan.cut_after = None;
                cut = true;
            } else {
                plan.cut_after = Some(left - data.len() as u64);
            }
        }
        let mut ok = true;
        for piece in data.chunks(PIECE) {
            let plan = plan_of(&way);
            if let Some(rate) = plan.rate {
                let took = Duration::from_secs_f64(piece.len() as f64 / rate);
                let floor = Instant::now() - Duration::from_millis(20);
                if plan.shared {
                    let mut g = way.next_free.lock().unwrap_or_else(|p| p.into_inner());
                    let at = g.map_or(floor, |t| t.max(floor)) + took;
                    *g = Some(at);
                    drop(g);
                    wait(at);
                } else {
                    next_free = next_free.max(floor) + took;
                    wait(next_free);
                }
            }
            if to.write_all(piece).is_err() {
                ok = false;
                break;
            }
            way.moved.fetch_add(piece.len() as u64, Ordering::SeqCst);
        }
        if cut {
            let mut all = conns.lock().unwrap_or_else(|p| p.into_inner());
            for c in all.iter().filter(|c| Arc::ptr_eq(&c.dead, &dead)) {
                c.cut();
            }
            all.retain(|c| !c.dead.load(Ordering::SeqCst));
            break;
        }
        if !ok {
            break;
        }
    }
    let _ = to.shutdown(Shutdown::Write);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An echo server on 127.0.0.1: its address.
    fn echo() -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = l.local_addr().unwrap();
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                std::thread::spawn(move || {
                    let mut r = s.try_clone().unwrap();
                    let mut w = s;
                    let _ = std::io::copy(&mut r, &mut w);
                });
            }
        });
        at
    }

    /// Send `n` bytes through and read them back: the time it took, or the error.
    fn round(at: SocketAddr, n: usize) -> std::io::Result<Duration> {
        let s = TcpStream::connect(at)?;
        s.set_read_timeout(Some(Duration::from_secs(10)))?;
        let mut w = s.try_clone()?;
        let began = Instant::now();
        let send = std::thread::spawn(move || w.write_all(&vec![7u8; n]));
        let mut back = vec![0u8; n];
        (&s).read_exact(&mut back)?;
        let _ = send.join();
        Ok(began.elapsed())
    }

    /// The rate and delay hold, and a cut ends the connection after the bytes it allows.
    #[test]
    fn rate_delay_and_cut() {
        let p = Proxy::start(echo());
        assert!(round(p.addr(), 1000).unwrap() < Duration::from_millis(500));
        p.up(|pl| pl.delay = Duration::from_millis(150));
        let t = round(p.addr(), 1000).unwrap();
        assert!(t >= Duration::from_millis(150), "{t:?}");
        p.up(|pl| {
            pl.delay = Duration::ZERO;
            pl.rate = Some(2e6);
        });
        let t = round(p.addr(), 1 << 20).unwrap();
        assert!(t >= Duration::from_millis(400), "{t:?}");
        assert!(t < Duration::from_secs(3), "{t:?}");
        p.up(|pl| {
            pl.rate = None;
            pl.cut_after = Some(100_000);
        });
        assert!(round(p.addr(), 1 << 20).is_err());
        assert!(round(p.addr(), 1000).is_ok(), "the cut was once");
    }

    /// Two connections on a shared rate take twice as long as one alone.
    #[test]
    fn a_shared_rate_is_split() {
        let p = Proxy::start(echo());
        p.up(|pl| {
            pl.rate = Some(4e6);
            pl.shared = true;
        });
        let at = p.addr();
        let two: Vec<_> = (0..2)
            .map(|_| std::thread::spawn(move || round(at, 2 << 20).unwrap()))
            .collect();
        let slowest = two.into_iter().map(|t| t.join().unwrap()).max().unwrap();
        assert!(slowest >= Duration::from_millis(900), "{slowest:?}");
    }

    /// A blackhole holds the bytes until it lifts; the connection stays open.
    #[test]
    fn blackhole_holds_then_lets_go() {
        let p = Proxy::start(echo());
        p.down(|pl| pl.blackhole = true);
        let lift = {
            let down = p.down.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                down.plan.lock().unwrap().blackhole = false;
            })
        };
        let t = round(p.addr(), 1000).unwrap();
        assert!(t >= Duration::from_millis(300), "{t:?}");
        lift.join().unwrap();
    }
}
