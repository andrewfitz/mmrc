//! A machine's PIN: while it is on, a member that hasn't proved it gets only a bare control
//! session here (loads and the farm's records): no jobs, pulls, cache lookups, actions,
//! upgrades or toolchain installs. A member proves it with `mmrc farm pin enter`, by SPAKE2
//! over the PIN bound to the TLS channel; this machine then keeps its key. The PIN is kept
//! only here, as a hash (`<state dir>/pin`, 0600), and never leaves.

use crate::daemon::listen::Arrival;
use crate::daemon::state::State;
use crate::net::identity::{PublicKey, hex, replace_private, unhex};
use crate::net::pake;
use crate::net::tls::{self, Intent, ServerStream};
use crate::remote::proto::Purpose;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Where the PIN's hash is kept, in the state dir.
pub const PIN_FILE: &str = "pin";
/// Tries a machine takes per minute from one member.
pub const TRIES_PER_MINUTE: usize = 5;
/// The first lockout of a member once they are spent; each next one doubles, up to
/// [`LOCKOUT_MAX`].
pub const LOCKOUT: Duration = Duration::from_secs(60);
pub const LOCKOUT_MAX: Duration = Duration::from_secs(3600);
/// Wrong tries this machine takes in an hour from all members together, whoever they are: an
/// admin can add members, each with tries of its own.
pub const WRONG_PER_HOUR: usize = 20;
/// The shortest PIN.
pub const MIN_DIGITS: usize = 6;
const CONTEXT: &[u8] = b"mmrc pin v1";
/// Longest a PIN exchange may take once connected.
const EXCHANGE_TIME: Duration = Duration::from_secs(30);

/// What both sides run SPAKE2 over: a hash of the PIN.
pub fn hash(pin: &str) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"mmrc pin v1\0");
    h.update(pin.trim().as_bytes());
    *h.finalize().as_bytes()
}

/// Why `pin` can't be a PIN, if it can't.
pub fn invalid(pin: &str) -> Option<String> {
    let pin = pin.trim();
    if pin.len() < MIN_DIGITS || !pin.bytes().all(|b| b.is_ascii_digit()) {
        return Some(format!("a PIN is {MIN_DIGITS} or more digits"));
    }
    None
}

#[derive(Default)]
struct Tries {
    recent: VecDeque<Instant>,
    locked_until: Option<Instant>,
    lockouts: u32,
}

/// This machine's PIN and each member's tries at it.
#[derive(Default)]
pub struct Pin {
    file: Option<PathBuf>,
    hash: Mutex<Option<[u8; 32]>>,
    tries: Mutex<HashMap<PublicKey, Tries>>,
    /// When the wrong tries of the last hour were, those under way with them.
    wrong: Mutex<VecDeque<Instant>>,
}

impl std::fmt::Debug for Pin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pin").field("on", &self.on()).finish()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Pin {
    /// The PIN kept in state dir `dir`, if any (an unreadable file counts as a PIN no one
    /// knows: nothing is served until it is set again or switched off).
    pub fn open(dir: &Path) -> Pin {
        let file = dir.join(PIN_FILE);
        let hash = match std::fs::read_to_string(&file) {
            Ok(t) => unhex(t.trim()).and_then(|b| b.try_into().ok()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Pin {
                    file: Some(file),
                    ..Pin::default()
                };
            }
            Err(e) => {
                tracing::warn!("{}: {e}", file.display());
                None
            }
        };
        let hash = Some(hash.unwrap_or_else(|| {
            tracing::warn!(
                "{} cannot be read: nothing is served to other machines until the PIN is set \
                 again (mmrc farm pin set) or switched off",
                file.display()
            );
            [0xff; 32]
        }));
        Pin {
            file: Some(file),
            hash: Mutex::new(hash),
            tries: Mutex::new(HashMap::new()),
            wrong: Mutex::default(),
        }
    }

    /// Whether the PIN is on.
    pub fn on(&self) -> bool {
        lock(&self.hash).is_some()
    }

    /// Set the PIN to `pin` (`None`: off).
    pub fn set(&self, pin: Option<&str>) -> io::Result<()> {
        let h = pin.map(hash);
        if let Some(file) = &self.file {
            match h {
                Some(h) => replace_private(file, &hex(&h))?,
                None => match std::fs::remove_file(file) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                    _ => {}
                },
            }
        }
        *lock(&self.hash) = h;
        lock(&self.tries).clear();
        lock(&self.wrong).clear();
        Ok(())
    }

    /// Take a try of member `key` now, or say why not (too many of its tries in the last
    /// minute: it is locked out for a while; or too many wrong ones of all members in the last
    /// hour). Other members' tries count apart. One taken counts as wrong until it is said not
    /// to be ([`Pin::not_wrong`], with what this returns), so tries made at once are no more
    /// than one after another.
    pub fn try_now(&self, key: &PublicKey) -> Result<Instant, String> {
        let now = Instant::now();
        const HOUR: Duration = Duration::from_secs(3600);
        let mut wrong = lock(&self.wrong);
        wrong.retain(|at| now.duration_since(*at) < HOUR);
        if let Some(first) = wrong.front().filter(|_| wrong.len() >= WRONG_PER_HOUR) {
            let wait = HOUR.saturating_sub(now.duration_since(*first)).as_secs();
            return Err(format!(
                "too many wrong tries at this machine's PIN from the farm: wait {} min, or \
                 set the PIN again on it",
                wait.div_ceil(60).max(1)
            ));
        }
        let mut all = lock(&self.tries);
        let t = all.entry(*key).or_default();
        if let Some(until) = t.locked_until {
            if now < until {
                return Err(format!(
                    "too many tries at this machine's PIN: wait {} s",
                    (until - now).as_secs().max(1)
                ));
            }
            t.locked_until = None;
        }
        while t
            .recent
            .front()
            .is_some_and(|at| now.duration_since(*at) >= Duration::from_secs(60))
        {
            t.recent.pop_front();
        }
        if t.recent.len() >= TRIES_PER_MINUTE {
            let wait = LOCKOUT
                .checked_mul(1 << t.lockouts.min(16))
                .unwrap_or(LOCKOUT_MAX)
                .min(LOCKOUT_MAX);
            t.lockouts += 1;
            t.locked_until = Some(now + wait);
            t.recent.clear();
            return Err(format!(
                "too many tries at this machine's PIN: wait {} s",
                wait.as_secs()
            ));
        }
        t.recent.push_back(now);
        wrong.push_back(now);
        Ok(now)
    }

    /// The try taken at `at` ([`Pin::try_now`]) was not wrong: it proved the PIN, or broke off
    /// untold. Others may be under way, and the PIN set again since, which forgets them all.
    fn not_wrong(&self, at: Instant) {
        let mut wrong = lock(&self.wrong);
        if let Some(i) = wrong.iter().rposition(|w| *w == at) {
            wrong.remove(i);
        }
    }

    /// A try of member `key` succeeded: its lockouts start over.
    fn proved(&self, key: &PublicKey) {
        lock(&self.tries).remove(key);
    }
}

/// Whether member `key`, arrived as `arrival` says, may use this machine: the PIN is off, it
/// proved it, or it is a member that came in on one of this machine's direct interfaces
/// ([`Arrival::direct`], what this machine saw of the connection, nothing the dialer said).
pub fn allowed(state: &State, key: &PublicKey, arrival: Arrival) -> bool {
    !state.pin.on()
        || (arrival.direct && state.membership.view().is_member(key))
        || state.membership.local().pin_allowed.contains(&hex(key))
}

/// What a member that hasn't proved the PIN is told.
pub fn needed(state: &State) -> String {
    let name = state.membership.name();
    format!("{name} needs its PIN: mmrc farm pin enter {name}")
}

/// Whether member `key`, arrived as `arrival` says, may open a `purpose` session here: `Err`
/// says why not.
pub fn gate(
    state: &State,
    key: &PublicKey,
    purpose: Purpose,
    arrival: Arrival,
) -> Result<(), String> {
    if purpose == Purpose::Control || allowed(state, key, arrival) {
        Ok(())
    } else {
        Err(needed(state))
    }
}

/// Set this machine's PIN (`None`: off). Every member proves the new one again.
pub fn set(state: &State, pin: Option<&str>) -> Result<String, String> {
    if let Some(p) = pin
        && let Some(why) = invalid(p)
    {
        return Err(why);
    }
    state
        .pin
        .set(pin)
        .map_err(|e| format!("keeping the PIN: {e}"))?;
    state.membership.set_local(|l| l.pin_allowed.clear());
    Ok(match pin {
        Some(_) => "PIN on: other machines of the farm use this one only after mmrc farm pin \
                    enter <this machine> there"
            .into(),
        None => "PIN off: every machine of the farm may use this one".into(),
    })
}

/// Serve [`Intent::Pin`] from member `key` at `from`.
pub fn serve(state: &State, mut s: ServerStream, key: PublicKey, from: SocketAddr) {
    if let Err(e) = serve_on(state, &mut s, key) {
        tracing::debug!("PIN from {from}: {e}");
    }
}

fn serve_on(state: &State, s: &mut ServerStream, key: PublicKey) -> io::Result<()> {
    s.sock.set_read_timeout(Some(EXCHANGE_TIME))?;
    s.sock.set_write_timeout(Some(EXCHANGE_TIME))?;
    let ex = tls::server_exporter(s)?;
    let theirs = pake::read_start(s)?;
    let Some(h) = *lock(&state.pin.hash) else {
        return pake::refuse(s, "that machine has no PIN on");
    };
    let at = match state.pin.try_now(&key) {
        Ok(at) => at,
        Err(why) => return pake::refuse(s, &why),
    };
    let me = state.membership.key();
    let right = pake::server(s, &theirs, &h, CONTEXT, &ex, &key, &me);
    if !matches!(right, Ok(false)) {
        state.pin.not_wrong(at);
    }
    if !right? {
        let name = state.membership.name_of(&key).unwrap_or_default();
        tracing::warn!("wrong PIN from {name}");
        return pake::refuse(s, "wrong PIN");
    }
    let_in(state, &key, &h);
    Ok(())
}

/// Let member `key` use this machine: it proved the PIN of hash `h`. Not if that is no longer
/// the PIN: setting one ([`set`]) has every member prove it again.
fn let_in(state: &State, key: &PublicKey, h: &[u8; 32]) -> bool {
    // Held to the end: a PIN set from now on forgets this member too.
    let pin = lock(&state.pin.hash);
    if *pin != Some(*h) {
        return false;
    }
    state.pin.proved(key);
    state.membership.set_local(|l| {
        l.pin_allowed.insert(hex(key));
    });
    true
}

/// Prove `pin` to member `machine`.
pub fn enter(state: &State, machine: &str, pin: &str) -> Result<String, String> {
    let view = state.membership.view();
    let m = view.find(machine)?;
    if m.key == state.membership.key() {
        return Err("that is this machine: its PIN is for the others".into());
    }
    let label = m.label();
    let addrs = state.membership.addresses_of(&m.key);
    if addrs.is_empty() {
        return Err(format!("{label}: no address known yet"));
    }
    let me = state.membership.identity();
    let mut last = String::new();
    for addr in addrs {
        let (mut s, server) = match tls::connect(addr, me, Intent::Pin, EXCHANGE_TIME) {
            Ok(x) => x,
            Err(e) => {
                last = format!("{addr}: {e}");
                continue;
            }
        };
        if server != m.key {
            last = format!("{addr} is another machine now");
            continue;
        }
        s.sock
            .set_read_timeout(Some(EXCHANGE_TIME))
            .and_then(|()| s.sock.set_write_timeout(Some(EXCHANGE_TIME)))
            .map_err(|e| e.to_string())?;
        let ex = tls::client_exporter(&s).map_err(|e| e.to_string())?;
        return match pake::client(&mut s, &hash(pin), CONTEXT, &ex, &me.public(), &server)
            .map_err(|e| e.to_string())?
        {
            Ok(()) => {
                state.peers.nudge();
                Ok(format!("{label} takes this machine's work now"))
            }
            Err(why) => Err(format!("{label}: {why}")),
        };
    }
    Err(format!("{label} did not answer: {last}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pins_are_six_or_more_digits() {
        assert!(invalid("123456").is_none());
        assert!(invalid(" 12345678 ").is_none());
        assert!(invalid("12345").is_some());
        assert!(invalid("12345a").is_some());
        assert!(invalid("").is_some());
        assert_eq!(hash("123456"), hash(" 123456\n"));
        assert_ne!(hash("123456"), hash("123457"));
    }

    /// Wrong tries of many members together end everyone's for a while: an admin that adds
    /// members of its own gets no more of them. Setting the PIN again starts over.
    #[test]
    fn many_members_share_the_wrong_tries() {
        let td = tempfile::tempdir().unwrap();
        let p = Pin::open(td.path());
        p.set(Some("246810")).unwrap();
        let mut last = None;
        for i in 0..WRONG_PER_HOUR {
            // Each counts from its start: tries made at once get no more.
            last = Some(p.try_now(&[u8::try_from(i / 4).unwrap(); 32]).unwrap());
        }
        let e = p.try_now(&[99; 32]).unwrap_err();
        assert!(e.contains("wait 60 min"), "{e}");
        // One that proves the PIN makes room.
        p.not_wrong(last.unwrap());
        p.try_now(&[98; 32]).unwrap();
        assert!(p.try_now(&[99; 32]).is_err());
        p.set(Some("135790")).unwrap();
        p.try_now(&[99; 32]).unwrap();
    }

    /// Of tries under way at once, one that was not wrong takes back its own; one from before
    /// the PIN was set again none of the new PIN's.
    #[test]
    fn a_try_that_was_not_wrong_takes_back_its_own() {
        let p = Pin::default();
        let tried = |k: u8| {
            std::thread::sleep(Duration::from_millis(2));
            p.try_now(&[k; 32]).unwrap()
        };
        let (a, b) = (tried(1), tried(2));
        p.not_wrong(a);
        assert_eq!(*lock(&p.wrong), [b]);
        p.set(Some("135790")).unwrap();
        let c = tried(3);
        p.not_wrong(b);
        assert_eq!(*lock(&p.wrong), [c]);
    }

    #[test]
    fn five_tries_a_minute_then_lockouts_that_double() {
        let p = Pin::default();
        const K: PublicKey = [1; 32];
        let tries = |p: &Pin, f: &dyn Fn(&mut Tries)| f(lock(&p.tries).get_mut(&K).unwrap());
        for _ in 0..TRIES_PER_MINUTE {
            p.try_now(&K).unwrap();
        }
        let e = p.try_now(&K).unwrap_err();
        assert!(e.contains("wait 60 s"), "{e}");
        assert!(p.try_now(&K).unwrap_err().contains("wait"));
        // The next lockout doubles.
        tries(&p, &|t| t.locked_until = Some(Instant::now()));
        for _ in 0..TRIES_PER_MINUTE {
            p.try_now(&K).unwrap();
        }
        assert!(p.try_now(&K).unwrap_err().contains("wait 120 s"));
        // Up to an hour.
        tries(&p, &|t| t.lockouts = 30);
        tries(&p, &|t| t.locked_until = Some(Instant::now()));
        for _ in 0..TRIES_PER_MINUTE {
            p.try_now(&K).unwrap();
        }
        assert!(p.try_now(&K).unwrap_err().contains("wait 3600 s"));
        // A success starts over.
        tries(&p, &|t| t.locked_until = None);
        p.proved(&K);
        p.try_now(&K).unwrap();
        assert_eq!(lock(&p.tries)[&K].lockouts, 0);
    }

    /// One member's tries lock out only that member: another may still try.
    #[test]
    fn a_members_lockout_leaves_the_others_their_tries() {
        let p = Pin::default();
        let (a, b): (PublicKey, PublicKey) = ([1; 32], [2; 32]);
        for _ in 0..TRIES_PER_MINUTE {
            p.try_now(&a).unwrap();
        }
        assert!(p.try_now(&a).is_err());
        for _ in 0..TRIES_PER_MINUTE {
            p.try_now(&b).unwrap();
        }
        assert!(p.try_now(&b).is_err());
        assert!(p.try_now(&a).is_err(), "still locked out");
    }

    #[test]
    fn the_pin_is_kept_as_a_hash_and_switched_off() {
        let td = tempfile::tempdir().unwrap();
        let p = Pin::open(td.path());
        assert!(!p.on());
        p.set(Some("246810")).unwrap();
        assert!(p.on());
        let kept = std::fs::read_to_string(td.path().join(PIN_FILE)).unwrap();
        assert!(!kept.contains("246810"));
        assert_eq!(kept.trim(), hex(&hash("246810")));
        assert!(Pin::open(td.path()).on());
        p.set(None).unwrap();
        assert!(!p.on());
        assert!(!td.path().join(PIN_FILE).exists());
        std::fs::write(td.path().join(PIN_FILE), "garbage").unwrap();
        assert!(Pin::open(td.path()).on(), "an unreadable PIN still gates");
        std::fs::write(td.path().join(PIN_FILE), [0xff, 0xfe, 0x80]).unwrap();
        assert!(
            Pin::open(td.path()).on(),
            "a PIN file that is not text still gates"
        );
        std::fs::remove_file(td.path().join(PIN_FILE)).unwrap();
        std::fs::create_dir(td.path().join(PIN_FILE)).unwrap();
        assert!(
            Pin::open(td.path()).on(),
            "a PIN file that cannot be read still gates"
        );
    }

    use crate::farm::members::{Body, How, Role};
    use crate::net::identity::Identity;

    /// A daemon state in `td` with its PIN on.
    fn pinned(td: &tempfile::TempDir) -> State {
        let paths = crate::config::Paths {
            dir: td.path().join("state"),
            socket: td.path().join("state/d.sock"),
            config_file: td.path().join("none.toml"),
        };
        let opts = crate::daemon::server::Options::for_paths(&paths);
        let st = State::new(&paths, crate::config::Config::default(), opts);
        st.pin.set(Some("246810")).unwrap();
        st
    }

    const DIRECT: Arrival = Arrival {
        local: None,
        from: None,
        direct: true,
        index: 9,
    };
    const ROUTED: Arrival = Arrival {
        local: None,
        from: None,
        direct: false,
        index: 0,
    };

    /// A member that arrived on a direct interface is not asked the PIN; the same member
    /// over any other network is, and a machine outside the farm is refused either way.
    #[test]
    fn a_member_on_a_direct_interface_skips_the_pin() {
        let td = tempfile::tempdir().unwrap();
        let st = pinned(&td);
        let key = Identity::generate().public();
        (st.membership)
            .add(Body::Member {
                key,
                role: Role::Worker,
                how: How::Code,
            })
            .unwrap();
        assert!(allowed(&st, &key, DIRECT));
        assert!(gate(&st, &key, Purpose::Job, DIRECT).is_ok());
        assert!(!allowed(&st, &key, ROUTED));
        assert!(gate(&st, &key, Purpose::Job, ROUTED).is_err());
        let stranger = Identity::generate().public();
        assert!(!allowed(&st, &stranger, DIRECT));
        assert!(gate(&st, &stranger, Purpose::Job, DIRECT).is_err());
    }

    /// A member that proved the PIN while another was being set proves the new one too.
    #[test]
    fn proving_the_old_pin_lets_no_one_in() {
        let td = tempfile::tempdir().unwrap();
        let st = pinned(&td);
        let key = Identity::generate().public();
        set(&st, Some("135790")).unwrap();
        assert!(!let_in(&st, &key, &hash("246810")));
        assert!(!allowed(&st, &key, ROUTED));
        assert!(let_in(&st, &key, &hash("135790")));
        assert!(allowed(&st, &key, ROUTED));
    }

    /// Over any other network a member is asked the PIN until it proves it.
    #[test]
    fn a_member_proves_the_pin_however_it_came() {
        let td = tempfile::tempdir().unwrap();
        let st = pinned(&td);
        let key = Identity::generate().public();
        (st.membership)
            .add(Body::Member {
                key,
                role: Role::Worker,
                how: How::Code,
            })
            .unwrap();
        assert!(!allowed(&st, &key, ROUTED));
        assert!(gate(&st, &key, Purpose::Job, ROUTED).is_err());
        assert!(gate(&st, &key, Purpose::Control, ROUTED).is_ok());
        st.membership.set_local(|l| {
            l.pin_allowed.insert(hex(&key));
        });
        assert!(allowed(&st, &key, ROUTED));
        assert!(gate(&st, &key, Purpose::Job, ROUTED).is_ok());
        st.pin.set(None).unwrap();
        let stranger = Identity::generate().public();
        assert!(allowed(&st, &stranger, ROUTED), "the PIN off: no PIN asked");
    }
}
