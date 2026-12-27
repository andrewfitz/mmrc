//! Joining a farm over the farm port: by the join code an admin shows (`mmrc farm invite`,
//! one use, 10 minutes), or by a token an admin made (`mmrc farm token create`, for scripted
//! installs). Both run SPAKE2 over the secret, bound to the TLS channel; the admin then signs
//! the newcomer's member record and sends the farm's records, which the newcomer adopts.

use crate::daemon::state::State;
use crate::farm::members::{Body, How, Records, Role};
use crate::net::identity::{PublicKey, fingerprint, hex, unhex};
use crate::net::pake;
use crate::net::tls::{self, Admit, INTRO_MAX, Intent, ServerStream, read_small, write_small};
use crate::remote::proto::{PEER_MAX_DECODED, PEER_MAX_FRAME};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long a join code stays open.
pub const CODE_LIFE: Duration = Duration::from_secs(10 * 60);
/// Wrong codes before a code is spent.
pub const CODE_TRIES: u32 = 5;
/// Join attempts one address may make per minute.
pub const PER_ADDRESS_PER_MINUTE: usize = 10;
/// Longest a join exchange may take once connected.
const EXCHANGE_TIME: Duration = Duration::from_secs(30);
/// Longest a connection to a candidate address may take.
const CONNECT_TIME: Duration = Duration::from_secs(10);
const CODE_CONTEXT: &[u8] = b"mmrc join code v1";
const TOKEN_CONTEXT: &[u8] = b"mmrc join token v1";
/// Said to a joiner while no code is open.
const NO_CODE: &str = "no join code is open on that machine: run mmrc farm invite there";
/// What a token starts with.
const TOKEN_PREFIX: &str = "mmrc-token-";

/// An open join code.
struct Invite {
    code: String,
    until: Instant,
    wrong: u32,
}

/// This machine's open join code and the join attempts it has seen.
#[derive(Default)]
pub struct Joins {
    invite: Mutex<Option<Invite>>,
    attempts: Mutex<HashMap<IpAddr, VecDeque<Instant>>>,
}

impl std::fmt::Debug for Joins {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Joins")
            .field("inviting", &self.inviting())
            .finish()
    }
}

impl Joins {
    /// Open a new join code (replacing any open one). Returns it.
    pub fn invite(&self) -> String {
        let mut b = [0u8; 4];
        getrandom::getrandom(&mut b).expect("the OS random source");
        let code = format!("{:06}", u32::from_le_bytes(b) % 1_000_000);
        *self.invite.lock().unwrap_or_else(|p| p.into_inner()) = Some(Invite {
            code: code.clone(),
            until: Instant::now() + CODE_LIFE,
            wrong: 0,
        });
        code
    }

    /// How long ago the open code was opened (`None`: none is open).
    pub fn opened(&self) -> Option<Duration> {
        let g = self.invite.lock().unwrap_or_else(|p| p.into_inner());
        let left = (g.as_ref()?.until).checked_duration_since(Instant::now())?;
        Some(CODE_LIFE.saturating_sub(left))
    }

    /// Whether a join code is open.
    pub fn inviting(&self) -> bool {
        self.code().is_some()
    }

    /// The open code, if it is still open.
    fn code(&self) -> Option<String> {
        let mut g = self.invite.lock().unwrap_or_else(|p| p.into_inner());
        if g.as_ref().is_some_and(|i| Instant::now() >= i.until) {
            *g = None;
        }
        g.as_ref().map(|i| i.code.clone())
    }

    /// A wrong try at `code`: the code is spent after [`CODE_TRIES`].
    fn wrong(&self, code: &str) {
        let mut g = self.invite.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(i) = g.as_mut().filter(|i| i.code == code) {
            i.wrong += 1;
            if i.wrong >= CODE_TRIES {
                *g = None;
            }
        }
    }

    /// Use `code`: whether it was still open (one use only).
    fn spend(&self, code: &str) -> bool {
        let mut g = self.invite.lock().unwrap_or_else(|p| p.into_inner());
        if g.as_ref()
            .is_some_and(|i| i.code == code && Instant::now() < i.until)
        {
            *g = None;
            return true;
        }
        false
    }

    /// Count an attempt from `ip`: whether it is within [`PER_ADDRESS_PER_MINUTE`].
    pub(crate) fn allow(&self, ip: IpAddr) -> bool {
        let now = Instant::now();
        let mut g = self.attempts.lock().unwrap_or_else(|p| p.into_inner());
        g.retain(|_, q| {
            while q
                .front()
                .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(60))
            {
                q.pop_front();
            }
            !q.is_empty()
        });
        let q = g.entry(ip).or_default();
        if q.len() >= PER_ADDRESS_PER_MINUTE {
            return false;
        }
        q.push_back(now);
        true
    }
}

/// The admin's last word in a join.
#[derive(Serialize, Deserialize, Debug)]
pub(crate) enum Admitted {
    /// The farm's records and its tag secret.
    Records(Box<Records>, Option<crate::farm::secret::FarmSecret>),
    Refused(String),
}

/// A token's parts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub id: [u8; 16],
    pub secret: [u8; 32],
    /// The key of the admin that made it: the only machine that admits with it.
    pub admin: PublicKey,
    /// Where the admin that made it listened.
    pub at: Vec<SocketAddr>,
}

impl Token {
    /// `mmrc-token-<id><secret><admin>[@addr,addr]`, all hex.
    pub fn text(&self) -> String {
        let mut t = format!(
            "{TOKEN_PREFIX}{}{}{}",
            hex(&self.id),
            hex(&self.secret),
            hex(&self.admin)
        );
        if !self.at.is_empty() {
            let at: Vec<String> = self.at.iter().map(SocketAddr::to_string).collect();
            t.push('@');
            t.push_str(&at.join(","));
        }
        t
    }

    pub fn parse(text: &str) -> Result<Token, String> {
        let bad = || "that is not an mmrc token (mmrc-token-…)".to_string();
        let rest = text.trim().strip_prefix(TOKEN_PREFIX).ok_or_else(bad)?;
        let (body, at) = match rest.split_once('@') {
            Some((b, a)) => (b, a),
            None => (rest, ""),
        };
        let bytes = unhex(body).filter(|b| b.len() == 80).ok_or_else(bad)?;
        let at = at
            .split(',')
            .filter(|a| !a.is_empty())
            .map(|a| a.parse::<SocketAddr>().map_err(|_| bad()))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Token {
            id: bytes[..16].try_into().expect("16 bytes"),
            secret: bytes[16..48].try_into().expect("32 bytes"),
            admin: bytes[48..].try_into().expect("32 bytes"),
            at,
        })
    }
}

/// The hash a token record keeps of its secret.
pub fn token_hash(secret: &[u8; 32]) -> [u8; 32] {
    *blake3::hash(secret).as_bytes()
}

pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The addresses other machines may reach this one at: each reachable interface address with
/// the farm port.
pub fn own_addresses(port: u16) -> Vec<SocketAddr> {
    crate::net::netif::addresses()
        .into_iter()
        .filter(|a| a.reachable())
        .map(|a| SocketAddr::new(a.addr, port))
        .collect()
}

/// Make a token (this machine must be an admin): its record goes to the farm, its secret stays
/// here, and only this machine admits with it.
pub fn make_token(
    state: &State,
    ephemeral: bool,
    expires_in: Option<Duration>,
) -> Result<Token, String> {
    let expires = match expires_in {
        // Kept as the date it is, far within what a clock can say.
        Some(d) => Some(
            (now_secs().checked_add(d.as_secs()))
                .filter(|t| i64::try_from(*t).is_ok())
                .ok_or("that is too far away: leave --expires out for a token without an end")?,
        ),
        None => None,
    };
    let mut id = [0u8; 16];
    let mut secret = [0u8; 32];
    getrandom::getrandom(&mut id).map_err(|e| e.to_string())?;
    getrandom::getrandom(&mut secret).map_err(|e| e.to_string())?;
    state.membership.add(Body::Token {
        id,
        hash: token_hash(&secret),
        ephemeral,
        expires,
    })?;
    state.membership.keep_token(&id, &secret);
    let port = state.farm_port.load(std::sync::atomic::Ordering::Relaxed);
    Ok(Token {
        id,
        secret,
        admin: state.membership.key(),
        at: own_addresses(port),
    })
}

/// Whether `key` may start a join by code or token. A stranger only while a code is open here, or
/// a token made here holds: accepting it shows this machine's lasting key, by which it could be
/// recognised on every network it is on.
pub fn admit_joiner(state: &State, key: &PublicKey, intent: Intent) -> Admit {
    let m = &state.membership;
    if intent == Intent::Join {
        if state.joins.inviting() || m.is_member(key) {
            return Admit::Yes;
        }
        return Admit::No(NO_CODE.into());
    }
    let holds = |id: &[u8; 16], expires: Option<u64>| {
        expires.is_none_or(|e| now_secs() < e) && m.token_secret(id).is_some()
    };
    if (m.view().tokens.iter()).any(|(id, t)| holds(id, t.expires)) {
        return Admit::Yes;
    }
    Admit::No(
        "that is not the machine that made that token, or the token was revoked or expired".into(),
    )
}

/// Serve a join by code from `key` at `from`.
pub fn serve_code(state: &State, mut s: ServerStream, key: PublicKey, from: SocketAddr) {
    if let Err(e) = serve_code_on(state, &mut s, key, from) {
        tracing::debug!("join from {from}: {e}");
    }
}

fn serve_code_on(
    state: &State,
    s: &mut ServerStream,
    key: PublicKey,
    from: SocketAddr,
) -> io::Result<()> {
    timeouts(&s.sock)?;
    let ex = tls::server_exporter(s)?;
    let theirs = pake::read_start(s)?;
    if let Some(why) = refusal(state, from) {
        return pake::refuse(s, &why);
    }
    let member = state.membership.is_member(&key);
    let Some(code) = state.joins.code() else {
        return pake::refuse(
            s,
            if member {
                "that machine is already in this farm (if it lost it, it joins with a new code: \
                 mmrc farm invite on a machine of the farm)"
            } else {
                NO_CODE
            },
        );
    };
    let me = state.membership.key();
    if !pake::server(s, &theirs, code.as_bytes(), CODE_CONTEXT, &ex, &key, &me)? {
        state.joins.wrong(&code);
        tracing::info!("join from {from}: wrong code");
        return pake::refuse(s, "wrong code");
    }
    if !state.joins.spend(&code) {
        return send_end(s, Admitted::Refused("that code was just used".into()));
    }
    // One this farm counts as its own may have left it for its own farm: put back after it heard
    // it was removed, or gone while no other machine was on to be told.
    if state.membership.view().is_admin(&key) {
        return send_end(s, admitted(state));
    }
    admit(state, s, key, from, Role::Admin, How::Code)
}

/// Serve a join by token from `key` at `from`.
pub fn serve_token(state: &State, mut s: ServerStream, key: PublicKey, from: SocketAddr) {
    if let Err(e) = serve_token_on(state, &mut s, key, from) {
        tracing::debug!("token join from {from}: {e}");
    }
}

fn serve_token_on(
    state: &State,
    s: &mut ServerStream,
    key: PublicKey,
    from: SocketAddr,
) -> io::Result<()> {
    timeouts(&s.sock)?;
    let ex = tls::server_exporter(s)?;
    let id: [u8; 16] = read_small(s, INTRO_MAX)?;
    let theirs = pake::read_start(s)?;
    let token_ended = || -> Option<String> {
        let view = state.membership.view();
        let Some(t) = view.tokens.get(&id) else {
            return Some("that token was revoked, or is of another farm".into());
        };
        if t.expires.is_some_and(|e| now_secs() >= e) {
            return Some("that token expired".into());
        }
        None
    };
    if let Some(why) = refusal(state, from).or_else(token_ended) {
        return pake::refuse(s, &why);
    }
    let Some(secret) = state.membership.token_secret(&id) else {
        return pake::refuse(
            s,
            "that token was made on another machine of the farm: join through that one",
        );
    };
    let me = state.membership.key();
    if !pake::server(s, &theirs, &secret, TOKEN_CONTEXT, &ex, &key, &me)? {
        tracing::info!("token join from {from}: wrong token");
        return pake::refuse(s, "wrong token");
    }
    // Again: the client proves it at its own pace.
    if let Some(why) = token_ended() {
        return send_end(s, Admitted::Refused(why));
    }
    let view = state.membership.view();
    if view.is_member(&key) {
        return send_end(s, admitted(state));
    }
    if let Some(why) = view.kept_out(&key) {
        return send_end(s, Admitted::Refused(why));
    }
    admit(state, s, key, from, Role::Worker, How::Token(id))
}

/// Why a join from `from` is refused before any secret is tried.
fn refusal(state: &State, from: SocketAddr) -> Option<String> {
    if !state.joins.allow(from.ip()) {
        return Some("too many join attempts from this address: wait a minute".into());
    }
    if !state.membership.view().is_admin(&state.membership.key()) {
        return Some("that machine is not an admin of its farm: it cannot add machines".into());
    }
    None
}

/// Sign `key` in as a member and send it the farm's records.
pub(crate) fn admit(
    state: &State,
    s: &mut ServerStream,
    key: PublicKey,
    from: SocketAddr,
    role: Role,
    how: How,
) -> io::Result<()> {
    match state.membership.add(Body::Member { key, role, how }) {
        Ok(_) => {
            tracing::info!(
                "{} joined the farm from {from} as {}",
                fingerprint(&key),
                match role {
                    Role::Admin => "an admin",
                    Role::Worker => "a worker",
                }
            );
            heard_from(state, &key, from.ip());
            send_end(s, admitted(state))
        }
        Err(why) => send_end(s, Admitted::Refused(why)),
    }
}

/// New member `key` joined from `ip`: it likely answers there on the farm port, where nothing
/// else may tell (another network, a VPN whose search asked it before it was a member).
fn heard_from(state: &State, key: &PublicKey, ip: std::net::IpAddr) {
    let ip = ip.to_canonical();
    if ip.is_loopback() {
        return;
    }
    let at: Vec<SocketAddr> = (super::vpn::ports(state).into_iter())
        .map(|p| SocketAddr::new(ip, p))
        .collect();
    state.membership.heard(key, &at);
    state.vpn.forget_asked(ip);
    state.peers.heard_from(key);
}

/// The farm as a newcomer gets it.
pub(crate) fn admitted(state: &State) -> Admitted {
    Admitted::Records(
        Box::new(state.membership.records()),
        state.membership.secret(),
    )
}

pub(crate) fn send_end(s: &mut ServerStream, end: Admitted) -> io::Result<()> {
    crate::protocol::write_frame(s, &end)
}

fn timeouts(sock: &std::net::TcpStream) -> io::Result<()> {
    sock.set_read_timeout(Some(EXCHANGE_TIME))?;
    sock.set_write_timeout(Some(EXCHANGE_TIME))
}

/// The addresses `at` names: `host:port`, or a host alone (the default farm port).
pub fn resolve(at: &[String]) -> Result<Vec<SocketAddr>, String> {
    let mut out = Vec::new();
    for a in at {
        let port = crate::config::FARM_PORT;
        let with_port = if a.parse::<SocketAddr>().is_ok() {
            a.clone()
        } else if let Ok(ip) = a.parse::<IpAddr>() {
            SocketAddr::new(ip, port).to_string()
        } else if a
            .rsplit_once(':')
            .is_some_and(|(_, p)| p.parse::<u16>().is_ok())
        {
            a.clone()
        } else {
            format!("{a}:{port}")
        };
        let found: Vec<SocketAddr> = with_port
            .to_socket_addrs()
            .map_err(|e| format!("{a}: {e}"))?
            .collect();
        if found.is_empty() {
            return Err(format!("{a}: no address"));
        }
        out.extend(found);
    }
    Ok(out)
}

/// Join a farm by `code` through the first of `at` that answers. Returns what happened.
pub fn join_by_code(state: &State, at: &[SocketAddr], code: &str) -> Result<String, String> {
    let code = code.trim();
    if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("{code:?} is not a join code (6 digits)"));
    }
    try_each(state, at, Intent::Join, None, |s, me, server| {
        let ex = tls::client_exporter(s)?;
        pake::client(s, code.as_bytes(), CODE_CONTEXT, &ex, me, server)
    })
}

/// Join a farm with `token` through the first of `at` (else the token's own addresses) that
/// answers as the admin that made it.
pub fn join_by_token(state: &State, at: &[SocketAddr], token: &Token) -> Result<String, String> {
    let at = if at.is_empty() { &token.at[..] } else { at };
    try_each(
        state,
        at,
        Intent::Token,
        Some(token.admin),
        |s, me, server| {
            let ex = tls::client_exporter(s)?;
            write_small(s, &token.id, INTRO_MAX)?;
            pake::client(s, &token.secret, TOKEN_CONTEXT, &ex, me, server)
        },
    )
}

/// [`tls::connect`] for a join, all of it done within [`EXCHANGE_TIME`]: whatever answers at
/// an address heard nearby may be anyone.
pub(super) fn dial(
    addr: SocketAddr,
    me: &crate::net::identity::Identity,
    intent: Intent,
    timeout: Duration,
) -> io::Result<(tls::ClientStream, PublicKey, tls::ShutAfter)> {
    let tcp = std::net::TcpStream::connect_timeout(&addr, timeout)?;
    let end = tls::shut_after(&tcp, EXCHANGE_TIME)?;
    let (s, key) = tls::connect_over(tcp, me, intent, timeout)?;
    Ok((s, key, end))
}

/// Connect to each of `at` in turn for `intent`, run `prove`, and adopt the farm the first one
/// that proves sends (only from machine `only`, if given). A machine that refuses (another
/// machine's code, a wrong token) leaves the next one to try, and is not tried again at another
/// of its addresses. Without `only`, any machine may be one that announced itself to guess the
/// code: each proof given to one is a guess, and there are [`CODE_TRIES`] in all.
fn try_each(
    state: &State,
    at: &[SocketAddr],
    intent: Intent,
    only: Option<PublicKey>,
    prove: impl Fn(&mut tls::ClientStream, &PublicKey, &PublicKey) -> io::Result<Result<(), String>>,
) -> Result<String, String> {
    if at.is_empty() {
        return Err(
            "no address to join at: give --at <host:port> (mmrc farm invite prints it)".into(),
        );
    }
    let me = state.membership.key();
    let mut last = String::new();
    // The last refusal: what is said when no machine admits this one.
    let mut refused: Option<String> = None;
    let mut refusers: Vec<PublicKey> = Vec::new();
    let mut tries = 0;
    for &addr in at {
        if tries >= CODE_TRIES && only.is_none() {
            let why = refused.unwrap_or_default();
            return Err(format!(
                "{why}: {tries} machines did not take the code, and no more are asked: name the \
                 one that showed it with --at <host:port>"
            ));
        }
        let (mut s, server, _end) =
            match dial(addr, state.membership.identity(), intent, CONNECT_TIME) {
                Ok(x) => x,
                // It answered, and takes no join now: no guess was given to it.
                Err(e)
                    if e.kind() == io::ErrorKind::PermissionDenied
                        && e.raw_os_error().is_none() =>
                {
                    refused.get_or_insert(e.to_string());
                    continue;
                }
                Err(e) => {
                    last = format!("{addr}: {e}");
                    continue;
                }
            };
        if server == me {
            last = format!("{addr} is this machine");
            continue;
        }
        if only.is_some_and(|k| k != server) {
            last = format!("{addr} is not the machine that made that token");
            continue;
        }
        if refusers.contains(&server) {
            continue;
        }
        if let Err(e) = timeouts(&s.sock) {
            last = format!("{addr}: {e}");
            continue;
        }
        let proved = match prove(&mut s, &me, &server) {
            Ok(Err(why)) => {
                refusers.push(server);
                Err(why)
            }
            Ok(Ok(())) => Ok(()),
            Err(e) => Err(e.to_string()),
        };
        if let Err(e) = proved {
            refused = Some(e);
            tries += 1;
            continue;
        }
        let end: Admitted =
            match crate::protocol::read_frame_bounded(&mut s, PEER_MAX_FRAME, PEER_MAX_DECODED) {
                Ok(end) => end,
                Err(e) => {
                    last = format!("{addr}: {e}");
                    continue;
                }
            };
        match end {
            Admitted::Records(records, secret) => match take(state, *records, secret, server, addr)
            {
                Ok(done) => return Ok(done),
                Err(why) => refused = Some(why),
            },
            Admitted::Refused(why) => refused = Some(why),
        }
    }
    Err(refused.unwrap_or_else(|| format!("no machine to join answered: {last}")))
}

/// Adopt `records` from admin `server` reached at `addr`: records of one farm, each signed by its
/// author, its founder the farm's own ([`crate::farm::membership::Membership::adopt`]).
pub(crate) fn take(
    state: &State,
    records: Records,
    secret: Option<crate::farm::secret::FarmSecret>,
    server: PublicKey,
    addr: SocketAddr,
) -> Result<String, String> {
    records.whole()?;
    let view = records.view();
    if !view.is_admin(&server) {
        return Err("the machine that answered is not an admin of the farm it sent".into());
    }
    let m = &state.membership;
    if !view.is_member(&m.key()) {
        return Err("the machine that answered did not take this one into its farm".into());
    }
    let mut alone = None;
    if !m.in_farm(&records) && m.has_others() {
        alone = super::manage::last_admin(&m.view(), &m.key());
        let _ = super::manage::say_left(state);
    }
    m.adopt(records, secret)?;
    m.heard(&server, &[addr]);
    if crate::net::netif::is_link_local(addr.ip()) {
        m.heard_direct(&server, addr);
    }
    let view = m.view();
    let admin = view
        .members
        .get(&server)
        .map_or_else(|| fingerprint(&server), |x| x.label());
    Ok(format!(
        "joined the farm through {admin}: {} machine(s) in it{}",
        view.members.len(),
        alone.unwrap_or_default()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_text_round_trips() {
        let t = Token {
            id: [3; 16],
            secret: [9; 32],
            admin: [7; 32],
            at: vec![
                "192.168.1.5:47811".parse().unwrap(),
                "[fd00::1]:47811".parse().unwrap(),
            ],
        };
        assert_eq!(Token::parse(&t.text()), Ok(t.clone()));
        let bare = Token { at: vec![], ..t };
        assert_eq!(Token::parse(&bare.text()), Ok(bare.clone()));
        assert!(!bare.text().contains('@'));
        assert!(Token::parse("mmrc-token-zz").is_err());
        assert!(Token::parse("hello").is_err());
    }

    /// Records that don't have this machine are refused before it leaves the farm it is in.
    #[test]
    fn a_farm_without_this_machine_is_not_joined() {
        use crate::net::identity::Identity;
        let td = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths {
            dir: td.path().join("state"),
            socket: td.path().join("state/d.sock"),
            config_file: td.path().join("none.toml"),
        };
        let opts = crate::daemon::server::Options::for_paths(&paths);
        let st = State::new(&paths, crate::config::Config::default(), opts);
        let (role, how) = (Role::Worker, How::Code);
        let key = Identity::generate().public();
        (st.membership.add(Body::Member { key, role, how })).unwrap();
        let before = st.membership.records();
        let other = Identity::generate();
        let theirs = Records::found(&other, "other");
        let e = take(
            &st,
            theirs,
            None,
            other.public(),
            "10.0.0.1:1".parse().unwrap(),
        );
        assert!(e.unwrap_err().contains("did not take this one"));
        assert_eq!(st.membership.records(), before);
    }

    /// The inviter looks for a new member where it joined from, at the farm port.
    #[test]
    fn a_new_member_is_looked_for_where_it_joined_from() {
        let td = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths {
            dir: td.path().join("state"),
            socket: td.path().join("state/d.sock"),
            config_file: td.path().join("none.toml"),
        };
        let opts = crate::daemon::server::Options::for_paths(&paths);
        let st = State::new(&paths, crate::config::Config::default(), opts);
        (st.farm_port).store(47811, std::sync::atomic::Ordering::Relaxed);
        let key = crate::net::identity::Identity::generate().public();
        let (role, how) = (Role::Worker, How::Code);
        (st.membership.add(Body::Member { key, role, how })).unwrap();
        heard_from(&st, &key, "::ffff:100.64.0.9".parse().unwrap());
        let at = st.membership.addresses_of(&key);
        assert_eq!(at, ["100.64.0.9:47811".parse().unwrap()]);
    }

    /// A client's stream that calls `then` once, after the first bytes it reads.
    struct Midway<'a, F: FnOnce()> {
        s: &'a mut tls::ClientStream,
        then: Option<F>,
    }

    impl<F: FnOnce()> io::Read for Midway<'_, F> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = io::Read::read(self.s, buf)?;
            if let Some(f) = self.then.take() {
                f();
            }
            Ok(n)
        }
    }

    impl<F: FnOnce()> io::Write for Midway<'_, F> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            io::Write::write(self.s, buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            io::Write::flush(self.s)
        }
    }

    /// A token revoked while a machine still proves it admits nobody.
    #[test]
    fn a_token_revoked_during_a_join_admits_nobody() {
        use crate::net::identity::Identity;
        let td = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths {
            dir: td.path().join("state"),
            socket: td.path().join("state/d.sock"),
            config_file: td.path().join("none.toml"),
        };
        let opts = crate::daemon::server::Options::for_paths(&paths);
        let st = State::new(&paths, crate::config::Config::default(), opts);
        let token = make_token(&st, false, None).unwrap();
        let new = Identity::generate();
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = l.local_addr().unwrap();
        let end = std::thread::scope(|sc| {
            sc.spawn(|| {
                let (tcp, from) = l.accept().unwrap();
                let admit = |k: &PublicKey, i| st.membership.admit(k, i);
                let me = st.membership.identity();
                let (s, key, _) = tls::accept(tcp, me, EXCHANGE_TIME, &admit).unwrap();
                serve_token(&st, s, key, from);
            });
            let (mut s, server) = tls::connect(at, &new, Intent::Token, EXCHANGE_TIME).unwrap();
            let ex = tls::client_exporter(&s).unwrap();
            write_small(&mut s, &token.id, INTRO_MAX).unwrap();
            let id = token.id;
            let mut midway = Midway {
                s: &mut s,
                then: Some(|| {
                    (st.membership.add(Body::TokenRevoke { id })).unwrap();
                }),
            };
            let me = new.public();
            pake::client(&mut midway, &token.secret, TOKEN_CONTEXT, &ex, &me, &server)
                .unwrap()
                .unwrap();
            crate::protocol::read_frame::<_, Admitted>(&mut s).unwrap()
        });
        assert!(matches!(end, Admitted::Refused(why) if why.contains("revoked")));
        assert!(!st.membership.is_member(&new.public()));
    }

    /// Machines that announce an open code to guess the one typed here get as many guesses in
    /// all as one machine gets at an admin's, and each one guess whatever its addresses.
    #[test]
    fn machines_nearby_get_few_guesses_at_a_typed_code() {
        use crate::net::identity::Identity;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU32, Ordering};
        let guesses = Arc::new(AtomicU32::new(0));
        let rogue = || {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let at = l.local_addr().unwrap();
            let guesses = guesses.clone();
            std::thread::spawn(move || {
                let id = Identity::generate();
                let me = id.public();
                while let Ok((tcp, _)) = l.accept() {
                    let any = |_: &PublicKey, _| tls::Admit::Yes;
                    let Ok((mut s, key, _)) = tls::accept(tcp, &id, EXCHANGE_TIME, &any) else {
                        continue;
                    };
                    let ex = tls::server_exporter(&s).unwrap();
                    let Ok(theirs) = pake::read_start(&mut s) else {
                        continue;
                    };
                    guesses.fetch_add(1, Ordering::SeqCst);
                    let proved =
                        pake::server(&mut s, &theirs, b"000000", CODE_CONTEXT, &ex, &key, &me);
                    assert!(!proved.unwrap());
                    let _ = pake::refuse(&mut s, "wrong code");
                }
            });
            at
        };
        let td = tempfile::tempdir().unwrap();
        let paths = crate::test_util::state_paths(td.path());
        let opts = crate::daemon::server::Options::for_paths(&paths);
        let st = State::new(&paths, crate::config::Config::default(), opts);
        let one = rogue();
        let e = join_by_code(&st, &[one; 8], "123456").unwrap_err();
        assert_eq!(e, "wrong code");
        assert_eq!(guesses.swap(0, Ordering::SeqCst), 1, "one machine");
        let many: Vec<SocketAddr> = (0..CODE_TRIES + 3).map(|_| rogue()).collect();
        let e = join_by_code(&st, &many, "123456").unwrap_err();
        assert!(e.contains("wrong code") && e.contains("--at"), "{e}");
        assert_eq!(guesses.load(Ordering::SeqCst), CODE_TRIES);
    }

    #[test]
    fn a_code_is_single_use_and_spent_after_wrong_tries() {
        let j = Joins::default();
        let code = j.invite();
        assert_eq!(code.len(), 6);
        assert!(j.inviting());
        assert!(j.spend(&code));
        assert!(!j.spend(&code), "one use");
        assert!(!j.inviting());
        let code = j.invite();
        for _ in 0..CODE_TRIES - 1 {
            j.wrong(&code);
        }
        assert!(j.inviting());
        j.wrong(&code);
        assert!(!j.inviting(), "spent");
    }

    #[test]
    fn attempts_are_limited_per_address() {
        let j = Joins::default();
        let a: IpAddr = "10.0.0.1".parse().unwrap();
        let b: IpAddr = "10.0.0.2".parse().unwrap();
        for _ in 0..PER_ADDRESS_PER_MINUTE {
            assert!(j.allow(a));
        }
        assert!(!j.allow(a));
        assert!(j.allow(b));
    }

    #[test]
    fn addresses_resolve_with_the_default_port() {
        let r = resolve(&["127.0.0.1".into(), "127.0.0.1:9".into(), "::1".into()]).unwrap();
        assert_eq!(
            r,
            vec![
                format!("127.0.0.1:{}", crate::config::FARM_PORT)
                    .parse()
                    .unwrap(),
                "127.0.0.1:9".parse().unwrap(),
                format!("[::1]:{}", crate::config::FARM_PORT)
                    .parse()
                    .unwrap(),
            ]
        );
    }

    #[test]
    fn vpn_addresses_and_names_resolve() {
        let port = crate::config::FARM_PORT;
        let r = resolve(&[
            "100.101.102.103".into(),
            "fd7a:115c:a1e0::1".into(),
            "[fd7a:115c:a1e0::1]:9".into(),
        ])
        .unwrap();
        assert_eq!(
            r,
            vec![
                format!("100.101.102.103:{port}").parse().unwrap(),
                format!("[fd7a:115c:a1e0::1]:{port}").parse().unwrap(),
                "[fd7a:115c:a1e0::1]:9".parse().unwrap(),
            ]
        );
        // A name (a MagicDNS name, here one every machine resolves), with or without a port.
        let named = resolve(&["localhost".into(), "localhost:9".into()]).unwrap();
        assert!(
            named.contains(&format!("127.0.0.1:{port}").parse().unwrap())
                || named.contains(&format!("[::1]:{port}").parse().unwrap()),
            "{named:?}"
        );
        assert!(named.iter().any(|a| a.port() == 9), "{named:?}");
    }
}
