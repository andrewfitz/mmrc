//! Managing the farm from this machine: join codes, joining, the member list, removing and
//! restoring machines, extra addresses, tokens (`mmrc farm invite|join|members|remove|restore|
//! add|token|tokens`).

use crate::daemon::state::State;
use crate::farm::FarmControlReply;
use crate::farm::join::{self, Token};
use crate::farm::members::{Body, How, Role};
use crate::net::identity::{PublicKey, fingerprint, hex, is_code, long_code, node_of};
use serde::{Deserialize, Serialize};
use std::sync::atomic::Ordering;
use std::time::Duration;

/// A member, as `mmrc farm members` lists it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct MemberRow {
    pub name: String,
    pub fingerprint: String,
    /// The code to compare its key by ([`long_code`]).
    pub key: String,
    /// `admin` or `worker`; `removed` for a machine no longer in the farm.
    pub role: String,
    /// How it joined: `founder`, `code`, `private network <id>`, `token <id>`, `restored`.
    pub how: String,
    pub admitted_by: Option<String>,
    /// Seconds since the epoch on the admitting machine's clock.
    pub since: u64,
    pub ephemeral: bool,
    /// This machine.
    pub me: bool,
}

/// A live token, as `mmrc farm tokens` lists it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TokenRow {
    /// Its id (hex).
    pub id: String,
    pub ephemeral: bool,
    /// Seconds since the epoch, on the maker's clock.
    pub expires: Option<u64>,
    /// The machine that made it (the one that admits with it).
    pub by: String,
}

/// The longest a machine that leaves its farm waits for the others to know.
const LEAVING: Duration = Duration::from_secs(3);

/// Why this machine, where the farm port is closed, takes no other in.
const NO_PORT: &str = "the farm port is not open here: mmrc doctor says why";

fn refused(e: impl Into<String>) -> FarmControlReply {
    FarmControlReply::Refused(e.into())
}

/// Refused unless this machine is an admin of its farm.
fn admin_only(state: &State, what: &str) -> Option<FarmControlReply> {
    let m = &state.membership;
    (!m.view().is_admin(&m.key())).then(|| {
        refused(format!(
            "only an admin of the farm can {what}: this machine is a worker"
        ))
    })
}

/// Open a join code here.
pub fn invite(state: &State) -> FarmControlReply {
    if let Some(r) = admin_only(state, "invite machines") {
        return r;
    }
    let port = state.farm_port.load(Ordering::Relaxed);
    if port == 0 {
        return refused(NO_PORT);
    }
    let before = state.joins.opened();
    let code = state.joins.invite();
    let at: Vec<String> = join::own_addresses(port)
        .iter()
        .map(|a| a.to_string())
        .collect();
    let mut t = format!(
        "join code {code} (one use, open {} minutes)\n",
        join::CODE_LIFE.as_secs() / 60
    );
    match at.split_first() {
        Some((first, rest)) => {
            t.push_str(&format!(
                "on the other machine: mmrc farm join {code} --at {first}"
            ));
            if !rest.is_empty() {
                t.push_str(&format!("\n(or --at {})", rest.join(", or --at ")));
            }
        }
        None => t.push_str(&format!(
            "on the other machine: mmrc farm join {code} --at <this machine's address>:{port}"
        )),
    }
    if let Some(name) = state.vpn.own().name {
        t.push_str(&format!("\n(over the vpn: --at {name}:{port})"));
    }
    if let Some(ago) = before {
        t.push_str(&format!(
            "\nthis replaces the code opened here {} ago, which no longer works",
            crate::farm::ago(ago.as_secs())
        ));
    }
    FarmControlReply::Done(t)
}

/// Join the farm behind `at` with `code`.
pub fn join_code(state: &State, code: &str, at: &[String]) -> FarmControlReply {
    let at = match join::resolve(at) {
        Ok(a) if a.is_empty() => {
            let near = super::nearby::inviting(state);
            if near.is_empty() {
                return refused(
                    "no machine nearby has a join code open: give its address with --at <host>",
                );
            }
            near
        }
        Ok(a) => a,
        Err(e) => return refused(e),
    };
    match join::join_by_code(state, &at, code) {
        Ok(t) => FarmControlReply::Done(t),
        Err(e) => refused(e),
    }
}

/// Join the farm `token` names (through `at`, else the token's own addresses).
pub fn join_token(state: &State, token: &str, at: &[String]) -> FarmControlReply {
    let token = match Token::parse(token) {
        Ok(t) => t,
        Err(e) => return refused(e),
    };
    let at = match join::resolve(at) {
        Ok(a) => a,
        Err(e) => return refused(e),
    };
    match join::join_by_token(state, &at, &token) {
        Ok(t) => FarmControlReply::Done(t),
        Err(e) => refused(e),
    }
}

fn how_text(how: &Option<How>) -> String {
    match how {
        None => "founder".into(),
        Some(How::Code) => "code".into(),
        Some(How::PrivateNetwork(id)) => format!("private network {id}"),
        Some(How::Token(id)) => format!("token {}", &hex(id)[..8]),
        Some(How::Restored) => "restored".into(),
    }
}

/// The members, then the machines removed.
pub fn members(state: &State) -> Vec<MemberRow> {
    let m = &state.membership;
    let view = m.view();
    let me = m.key();
    let name_of = |k: &PublicKey| {
        view.members
            .get(k)
            .and_then(|x| x.name.clone())
            .or_else(|| view.names.get(k).cloned())
            .unwrap_or_else(|| fingerprint(k))
    };
    let mut rows: Vec<MemberRow> = view
        .members
        .values()
        .map(|x| MemberRow {
            name: name_of(&x.key),
            fingerprint: fingerprint(&x.key),
            key: long_code(&x.key),
            role: match x.role {
                Role::Admin => "admin".into(),
                Role::Worker => "worker".into(),
            },
            how: how_text(&x.how),
            admitted_by: x.admitted_by.as_ref().map(name_of),
            since: x.since,
            ephemeral: x.ephemeral,
            me: x.key == me,
        })
        .collect();
    rows.sort_by(|a, b| (!a.me, &a.name).cmp(&(!b.me, &b.name)));
    for (k, r) in &view.removed {
        rows.push(MemberRow {
            name: name_of(k),
            fingerprint: fingerprint(k),
            key: long_code(k),
            role: "removed".into(),
            how: format!("removed by {}", name_of(&r.by)),
            admitted_by: None,
            since: 0,
            ephemeral: r.was.ephemeral,
            me: false,
        });
    }
    rows
}

/// The members as text.
pub fn members_text(rows: &[MemberRow]) -> String {
    let mut t = String::new();
    // Every CI runner that ever was: a count is enough.
    let brief = |r: &&MemberRow| r.role == "removed" && r.ephemeral;
    for r in rows.iter().filter(|r| !brief(r)) {
        let me = if r.me { "  (this machine)" } else { "" };
        let by = r
            .admitted_by
            .as_ref()
            .map_or(String::new(), |b| format!(", added by {b}"));
        let eph = if r.ephemeral { ", ephemeral" } else { "" };
        t.push_str(&format!(
            "{} ({})  {}  {}{by}{eph}  key {}{me}\n",
            r.name, r.fingerprint, r.role, r.how, r.key
        ));
    }
    let gone = rows.iter().filter(brief).count();
    if gone > 0 {
        t.push_str(&format!(
            "and {gone} short-lived machine(s) that are gone (--json lists them)\n"
        ));
    }
    t
}

/// The key `machine` names among the members, or (with `removed`) the removed machines.
fn key_of(state: &State, machine: &str, removed: bool) -> Result<PublicKey, String> {
    let view = state.membership.view();
    if !removed {
        return view.find(machine).map(|m| m.key);
    }
    let want = machine.to_ascii_lowercase();
    let hits: Vec<PublicKey> = view
        .removed
        .keys()
        .filter(|k| {
            is_code(&node_of(k), super::book::code_in(&want))
                || view
                    .names
                    .get(*k)
                    .is_some_and(|n| crate::placement::same_name(n, machine))
        })
        .copied()
        .collect();
    match hits.as_slice() {
        [k] => Ok(*k),
        [] => Err(format!("no removed machine is called {machine}")),
        _ => Err(format!(
            "several removed machines are called {machine}: use its key from mmrc farm members"
        )),
    }
}

/// Remove `machine` from the farm.
pub fn remove(state: &State, machine: &str) -> FarmControlReply {
    if let Some(r) = admin_only(state, "remove machines") {
        return r;
    }
    let key = match key_of(state, machine, false) {
        Ok(k) => k,
        Err(e) => return refused(e),
    };
    let m = &state.membership;
    if key == m.key() {
        return refused("that is this machine: mmrc farm leave");
    }
    let view = m.view();
    let label = view
        .members
        .get(&key)
        .map(|x| x.label())
        .unwrap_or_default();
    let admitted: Vec<String> = view
        .admitted_by(&key)
        .iter()
        .filter_map(|k| view.members.get(k).map(|x| x.label()))
        .collect();
    if let Err(e) = m.add(Body::Remove { key }) {
        return refused(e);
    }
    let mut t = format!("removed {label} from the farm");
    if !admitted.is_empty() {
        t.push_str(&format!(
            "\nit added: {} (remove them too if they are not yours: mmrc farm remove <machine>)",
            admitted.join(", ")
        ));
    }
    if let Some(still) = way_back(&view, &key) {
        t.push_str(&still);
    }
    FarmControlReply::Done(t)
}

/// What `state`'s farm loses if this machine leaves it: a warning when no admin is left.
pub(super) fn last_admin(view: &super::members::View, me: &PublicKey) -> Option<String> {
    let rest = view.members.values().filter(|m| m.key != *me);
    let (mut others, mut admins) = (0, 0);
    for m in rest {
        others += 1;
        admins += usize::from(m.role == Role::Admin);
    }
    (view.is_admin(me) && others > 0 && admins == 0).then(|| {
        format!(
            "\nit was the only admin of the farm it left: no one can manage the {others} \
             machine(s) still in it, until each joins another farm"
        )
    })
}

/// Sign that this machine left its farm, and wait a little for the members it has a session to:
/// each ends it once it has the record, which a link closed right behind it could lose.
pub(super) fn say_left(state: &State) -> Result<(), String> {
    state.membership.add(Body::Left)?;
    let until = std::time::Instant::now() + LEAVING;
    while !state.peers.sessions().is_empty() && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// Leave the farm: the others drop this machine, and it starts a farm of its own.
pub fn leave(state: &State) -> FarmControlReply {
    let m = &state.membership;
    if !m.has_others() {
        return refused("this machine is in no farm with others");
    }
    let alone = last_admin(&m.view(), &m.key()).unwrap_or_default();
    if let Err(e) = say_left(state) {
        return refused(e);
    }
    m.start_over();
    FarmControlReply::Done(format!(
        "left the farm: this machine is on its own now{alone}"
    ))
}

/// What still lets in whoever runs member `key`, under another key: the token it joined with, or
/// its private network, and how to end that.
fn way_back(view: &super::members::View, key: &PublicKey) -> Option<String> {
    match view.members.get(key)?.how.as_ref()? {
        How::Token(id) => {
            let t = view.tokens.get(id)?;
            let live = t.expires.is_none_or(|e| join::now_secs() < e);
            live.then(|| {
                let id = &hex(id)[..8];
                format!(
                    "\nthe token it joined with still lets machines in, this one too under a new \
                     key: mmrc farm token revoke {id}"
                )
            })
        }
        How::PrivateNetwork(id) => (view.networks.get(id) == Some(&true)).then(|| {
            format!(
                "\nany machine on network {id} may still join, this one too under a new key: \
                 mmrc farm network not-private --id {id}"
            )
        }),
        _ => None,
    }
}

/// Put removed `machine` back, with the role it had when it was removed.
pub fn restore(state: &State, machine: &str) -> FarmControlReply {
    if let Some(r) = admin_only(state, "restore machines") {
        return r;
    }
    let key = match key_of(state, machine, true) {
        Ok(k) => k,
        Err(e) => return refused(e),
    };
    let m = &state.membership;
    let role = (m.view().removed.get(&key)).map_or(Role::Worker, |r| r.was.role);
    if let Err(e) = m.add(Body::Member {
        key,
        role,
        how: How::Restored,
    }) {
        return refused(e);
    }
    if !m.view().is_member(&key) {
        return refused("the farm's records still keep that machine out");
    }
    FarmControlReply::Done(format!(
        "restored {machine} ({})\nif it heard that it was removed, it has a farm of its own now \
         and joins this one again with a code: mmrc farm invite here, mmrc farm join there",
        fingerprint(&key)
    ))
}

/// Keep `at` as an address where members may answer.
pub fn add_address(state: &State, at: &str) -> FarmControlReply {
    let addrs = match join::resolve(&[at.to_string()]) {
        Ok(a) => a,
        Err(e) => return refused(e),
    };
    for a in &addrs {
        state.membership.add_address(*a);
    }
    state.peers.reload(&state.cfg());
    FarmControlReply::Done(format!(
        "members are looked for at {} too",
        addrs
            .iter()
            .map(|a| a.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

/// Make a token.
pub fn token_create(state: &State, ephemeral: bool, expires: Option<Duration>) -> FarmControlReply {
    if let Some(r) = admin_only(state, "make tokens") {
        return r;
    }
    // A token names where this machine listens.
    if state.farm_port.load(Ordering::Relaxed) == 0 {
        return refused(NO_PORT);
    }
    match join::make_token(state, ephemeral, expires) {
        Ok(t) => FarmControlReply::Done(format!(
            "{}\n(shown once. This machine admits with it. On a new machine, \
             mmrc setup --join-token <token>, or MMRC_JOIN_TOKEN=<token> mmrc setup --yes)",
            t.text()
        )),
        Err(e) => refused(e),
    }
}

/// The live tokens.
pub fn tokens(state: &State) -> Vec<TokenRow> {
    let view = state.membership.view();
    let name_of = |k: &PublicKey| {
        view.members
            .get(k)
            .map_or_else(|| fingerprint(k), |m| m.label())
    };
    view.tokens
        .values()
        .map(|t| TokenRow {
            id: hex(&t.id),
            ephemeral: t.ephemeral,
            expires: t.expires,
            by: name_of(&t.by),
        })
        .collect()
}

/// Revoke the token whose id starts with `id`.
pub fn token_revoke(state: &State, id: &str) -> FarmControlReply {
    if let Some(r) = admin_only(state, "revoke tokens") {
        return r;
    }
    let want = id.trim().to_ascii_lowercase();
    if want.len() < 4 {
        return refused("give at least 4 characters of the token's id (mmrc farm tokens)");
    }
    let view = state.membership.view();
    let hits: Vec<[u8; 16]> = view
        .tokens
        .keys()
        .filter(|k| hex(*k).starts_with(&want))
        .copied()
        .collect();
    let id = match hits.as_slice() {
        [k] => *k,
        [] => return refused(format!("no live token's id starts with {want}")),
        _ => {
            return refused(format!(
                "several tokens' ids start with {want}: give more of it"
            ));
        }
    };
    if let Err(e) = state.membership.add(Body::TokenRevoke { id }) {
        return refused(e);
    }
    state.membership.forget_token(&id);
    FarmControlReply::Done(format!("token {} revoked", &hex(&id)[..8]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A token names where its maker listens: with the farm port closed none is made.
    #[test]
    fn no_token_is_made_while_the_farm_port_is_closed() {
        let td = tempfile::tempdir().unwrap();
        let paths = crate::test_util::state_paths(td.path());
        let opts = crate::daemon::server::Options::for_paths(&paths);
        let st = State::new(&paths, crate::config::Config::default(), opts);
        match token_create(&st, false, None) {
            FarmControlReply::Refused(e) => assert!(e.contains("farm port is not open"), "{e}"),
            other => panic!("{other:?}"),
        }
        assert!(st.membership.view().tokens.is_empty());
        st.farm_port.store(47811, Ordering::Relaxed);
        let made = token_create(&st, false, None);
        assert!(matches!(made, FarmControlReply::Done(_)), "{made:?}");
    }

    /// A removed machine is put back by its name, its code, or both as `farm members` shows them.
    #[test]
    fn a_removed_machine_is_named_as_it_is_shown() {
        let td = tempfile::tempdir().unwrap();
        let paths = crate::test_util::state_paths(td.path());
        let opts = crate::daemon::server::Options::for_paths(&paths);
        let st = State::new(&paths, crate::config::Config::default(), opts);
        let gone = crate::net::identity::Identity::generate().public();
        st.membership
            .add(Body::Member {
                key: gone,
                role: Role::Worker,
                how: How::Code,
            })
            .unwrap();
        st.membership.add(Body::Remove { key: gone }).unwrap();
        let code = fingerprint(&gone);
        for name in [code.clone(), format!("runner ({code})")] {
            assert_eq!(key_of(&st, &name, true), Ok(gone), "{name}");
        }
        assert!(key_of(&st, "runner (000000)", true).is_err());
    }
}
