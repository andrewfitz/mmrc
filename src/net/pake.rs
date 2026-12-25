//! SPAKE2 over a secret both sides know (a join code, a token's secret, a PIN), bound to the
//! TLS channel by its exporter, with key confirmation: the client proves the shared key first,
//! then the server. A side that doesn't know the secret learns only that it was wrong; a
//! recording of the exchange can't be used to guess the secret offline.

use super::identity::PublicKey;
use super::tls::{INTRO_MAX, read_small, write_small};
use serde::{Deserialize, Serialize};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use std::io::{self, Read, Write};

/// One message of the exchange.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum PakeMsg {
    /// A side's SPAKE2 message.
    Start(Vec<u8>),
    /// A side's proof of the shared key.
    Confirm([u8; 32]),
    /// The server won't go on, and why (fit for the client's user).
    Refused(String),
}

/// The text each side's SPAKE2 binds: what the secret is for, and the channel.
fn binding(context: &[u8], exporter: &[u8; 32]) -> Vec<u8> {
    let mut b = context.to_vec();
    b.extend_from_slice(exporter);
    b
}

/// The proof of shared key `k` by `role`, naming both keys and the context.
fn proof(
    k: &[u8],
    role: &[u8],
    context: &[u8],
    client: &PublicKey,
    server: &PublicKey,
) -> [u8; 32] {
    let key = blake3::derive_key("mmrc pake confirm v1", k);
    let mut h = blake3::Hasher::new_keyed(&key);
    h.update(role);
    h.update(context);
    h.update(client);
    h.update(server);
    *h.finalize().as_bytes()
}

/// The client's side on `s`: `Ok(Ok(()))` when both sides proved the secret, `Ok(Err(why))`
/// when the server refused or did not prove it.
pub fn client<S: Read + Write>(
    s: &mut S,
    secret: &[u8],
    context: &[u8],
    exporter: &[u8; 32],
    me: &PublicKey,
    server: &PublicKey,
) -> io::Result<Result<(), String>> {
    let (state, start) = Spake2::<Ed25519Group>::start_symmetric(
        &Password::new(secret),
        &Identity::new(&binding(context, exporter)),
    );
    write_small(s, &PakeMsg::Start(start), INTRO_MAX)?;
    let theirs = match read_small::<_, PakeMsg>(s, INTRO_MAX)? {
        PakeMsg::Start(m) => m,
        PakeMsg::Refused(why) => return Ok(Err(why)),
        PakeMsg::Confirm(_) => return Err(odd()),
    };
    let Ok(k) = state.finish(&theirs) else {
        return Err(odd());
    };
    write_small(
        s,
        &PakeMsg::Confirm(proof(&k, b"client", context, me, server)),
        INTRO_MAX,
    )?;
    match read_small::<_, PakeMsg>(s, INTRO_MAX)? {
        PakeMsg::Confirm(p) if p == proof(&k, b"server", context, me, server) => Ok(Ok(())),
        PakeMsg::Confirm(_) => Ok(Err(
            "the other machine does not know that secret: it is not the one you meant".into(),
        )),
        PakeMsg::Refused(why) => Ok(Err(why)),
        PakeMsg::Start(_) => Err(odd()),
    }
}

/// The client's first message, read by the server before it decides to go on.
pub fn read_start<S: Read>(s: &mut S) -> io::Result<Vec<u8>> {
    match read_small::<_, PakeMsg>(s, INTRO_MAX)? {
        PakeMsg::Start(m) => Ok(m),
        _ => Err(odd()),
    }
}

/// Tell the client why the exchange stops.
pub fn refuse<S: Write>(s: &mut S, why: &str) -> io::Result<()> {
    write_small(s, &PakeMsg::Refused(why.to_string()), INTRO_MAX)
}

/// The server's side on `s`, after [`read_start`] gave `theirs`: `Ok(true)` when the client
/// proved the secret (and this side's proof was sent); `Ok(false)` when it did not (nothing is
/// sent: the caller refuses).
pub fn server<S: Read + Write>(
    s: &mut S,
    theirs: &[u8],
    secret: &[u8],
    context: &[u8],
    exporter: &[u8; 32],
    client: &PublicKey,
    me: &PublicKey,
) -> io::Result<bool> {
    let (state, start) = Spake2::<Ed25519Group>::start_symmetric(
        &Password::new(secret),
        &Identity::new(&binding(context, exporter)),
    );
    write_small(s, &PakeMsg::Start(start), INTRO_MAX)?;
    let Ok(k) = state.finish(theirs) else {
        return Err(odd());
    };
    let PakeMsg::Confirm(p) = read_small::<_, PakeMsg>(s, INTRO_MAX)? else {
        return Err(odd());
    };
    if p != proof(&k, b"client", context, client, me) {
        return Ok(false);
    }
    write_small(
        s,
        &PakeMsg::Confirm(proof(&k, b"server", context, client, me)),
        INTRO_MAX,
    )?;
    Ok(true)
}

fn odd() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "not a valid exchange")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::net::UnixStream;

    fn run(client_secret: &[u8], server_secret: &[u8]) -> (Result<(), String>, bool) {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        let (ck, sk) = ([1u8; 32], [2u8; 32]);
        let ex = [7u8; 32];
        let ss = server_secret.to_vec();
        let srv = std::thread::spawn(move || {
            let theirs = read_start(&mut b).unwrap();
            let ok = server(&mut b, &theirs, &ss, b"test", &ex, &ck, &sk).unwrap();
            if !ok {
                refuse(&mut b, "wrong").unwrap();
            }
            ok
        });
        let c = client(&mut a, client_secret, b"test", &ex, &ck, &sk).unwrap();
        (c, srv.join().unwrap())
    }

    #[test]
    fn same_secret_confirms_both_sides() {
        let (c, s) = run(b"123456", b"123456");
        assert_eq!(c, Ok(()));
        assert!(s);
    }

    #[test]
    fn different_secret_is_refused() {
        let (c, s) = run(b"123456", b"654321");
        assert_eq!(c, Err("wrong".to_string()));
        assert!(!s);
    }

    /// Another channel (exporter) or context gives another key: no confirmation.
    #[test]
    fn binding_differs_by_context_and_channel() {
        let k = |ctx: &[u8], ex: [u8; 32]| binding(ctx, &ex);
        assert_ne!(k(b"join", [1; 32]), k(b"join", [2; 32]));
        assert_ne!(k(b"join", [1; 32]), k(b"pin", [1; 32]));
        assert_ne!(
            proof(b"k", b"client", b"c", &[1; 32], &[2; 32]),
            proof(b"k", b"server", b"c", &[1; 32], &[2; 32])
        );
    }
}
