//! TLS 1.3 between machines, and the identity proof inside it.
//!
//! Certificates identify nothing: each side uses a throwaway self-signed one (the server's made
//! once per process), no SNI is sent, and the client accepts any server certificate. Identity
//! is proven inside the channel, bound to it by the TLS exporter: the client sends its public
//! key and its signature over the exporter, the server checks it (a farm member, or an intent
//! that doesn't need one), and only then sends its own key and signature. A relaying middle sees
//! two different exporters and fails both proofs; a non-member learns the server's key (by an
//! intent to join) and nothing else.

use super::identity::{Identity, PublicKey, verify};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, ServerConfig, ServerConnection,
    StreamOwned,
};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// The version of the intro exchange. Frozen: a new field is a new intent, never a new layout.
pub const INTRO_VERSION: u32 = 1;
/// Largest intro frame (before anyone is authenticated).
pub const INTRO_MAX: usize = 4096;
/// The exporter label the proofs sign.
const EXPORTER_LABEL: &[u8] = b"EXPORTER-mmrc-farm-auth";

/// Why a client connects: what the server lets it do after the proof.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Intent {
    /// A peer protocol session (control, job, pull), bridged into the daemon. Members only.
    Peer,
    /// A join by code (SPAKE2). Anyone; rate limited.
    Join,
    /// A join by token. Anyone; rate limited.
    Token,
    /// A join on a private network. Anyone on the network; checked by the admin.
    PrivateJoin,
    /// Proving the PIN (SPAKE2). Members only.
    Pin,
    /// The frozen upgrade exchange. Admin members only.
    Upgrade,
    /// "Is this network private for you, and which farm is this?" Anyone; answered only when it
    /// is.
    Ask,
}

/// The client's intro, after the TLS handshake.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ClientIntro {
    pub version: u32,
    pub intent: Intent,
    pub key: PublicKey,
    #[serde(with = "sig_serde")]
    pub sig: [u8; 64],
}

/// The server's answer.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum ServerIntro {
    Accepted {
        key: PublicKey,
        #[serde(with = "sig_serde")]
        sig: [u8; 64],
    },
    /// Refused, with a reason fit for the client's user (it names nothing of the server's).
    Refused(String),
}

mod sig_serde {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &[u8; 64], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(v)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 64], D::Error> {
        let v: Vec<u8> = Vec::deserialize(d)?;
        v.try_into()
            .map_err(|_| serde::de::Error::custom("a signature is 64 bytes"))
    }
}

/// The text a side signs: its role, the exporter, and the intent.
fn proof_text(role: &[u8], exporter: &[u8; 32], intent: Intent) -> Vec<u8> {
    let mut m = role.to_vec();
    m.extend_from_slice(exporter);
    m.push(intent as u8);
    m
}

/// Write a length-prefixed postcard frame of at most `max` bytes.
pub fn write_small<W: Write, T: Serialize>(w: &mut W, msg: &T, max: usize) -> io::Result<()> {
    let body = postcard::to_stdvec(msg).map_err(io::Error::other)?;
    if body.len() > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "frame too large",
        ));
    }
    let mut out = (body.len() as u32).to_be_bytes().to_vec();
    out.extend_from_slice(&body);
    w.write_all(&out)?;
    w.flush()
}

/// Read a frame written by [`write_small`], refusing one over `max` bytes, or whose value
/// would take more than 64 times that decoded.
pub fn read_small<R: Read, T: serde::de::DeserializeOwned>(r: &mut R, max: usize) -> io::Result<T> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    let (msg, _) = crate::bounded::take_from_bytes(&body, 64 * max)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(msg)
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    static P: OnceLock<Arc<rustls::crypto::CryptoProvider>> = OnceLock::new();
    P.get_or_init(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .clone()
}

/// A throwaway self-signed certificate.
fn throwaway_cert() -> io::Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).map_err(io::Error::other)?;
    let params =
        rcgen::CertificateParams::new(vec!["mmrc".to_string()]).map_err(io::Error::other)?;
    let cert = params.self_signed(&key).map_err(io::Error::other)?;
    let der = PrivatePkcs8KeyDer::from(key.serialize_der());
    Ok((vec![cert.der().clone()], PrivateKeyDer::Pkcs8(der)))
}

/// The server config: TLS 1.3 only, one throwaway certificate per process, no client certs.
pub fn server_config() -> io::Result<Arc<ServerConfig>> {
    static C: OnceLock<Arc<ServerConfig>> = OnceLock::new();
    if let Some(c) = C.get() {
        return Ok(c.clone());
    }
    let (certs, key) = throwaway_cert()?;
    let cfg = ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(io::Error::other)?;
    Ok(C.get_or_init(|| Arc::new(cfg)).clone())
}

/// The client config: TLS 1.3 only, no SNI, any server certificate (identity is proven inside).
pub fn client_config() -> io::Result<Arc<ClientConfig>> {
    static C: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    if let Some(c) = C.get() {
        return Ok(c.clone());
    }
    let mut cfg = ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCert))
        .with_no_client_auth();
    cfg.enable_sni = false;
    Ok(C.get_or_init(|| Arc::new(cfg)).clone())
}

/// Accepts any server certificate, but checks the handshake signature against it (the server
/// holds the throwaway key it presented).
#[derive(Debug)]
struct AnyCert;

impl ServerCertVerifier for AnyCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.2 is not used".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// An established, authenticated client connection.
pub type ClientStream = StreamOwned<ClientConnection, TcpStream>;
/// An established server connection (the client's proof checked).
pub type ServerStream = StreamOwned<ServerConnection, TcpStream>;

fn exporter<C>(conn: &rustls::ConnectionCommon<C>) -> io::Result<[u8; 32]> {
    let mut out = [0u8; 32];
    conn.export_keying_material(&mut out, EXPORTER_LABEL, None)
        .map_err(io::Error::other)?;
    Ok(out)
}

/// A connection idle this long is probed, and ends when no probe is answered.
const KEEPALIVE: Duration = Duration::from_secs(30);
const KEEPALIVE_PROBE_EVERY: Duration = Duration::from_secs(10);

/// Have the system probe `tcp` while it is idle: a machine that lost its power or its network
/// ends no connection, and a side only waiting for it would wait for ever.
fn keep_alive(tcp: &TcpStream) {
    let k = socket2::TcpKeepalive::new()
        .with_time(KEEPALIVE)
        .with_interval(KEEPALIVE_PROBE_EVERY);
    // Windows sends 10 probes, always.
    #[cfg(not(windows))]
    let k = k.with_retries(3);
    if let Err(e) = socket2::SockRef::from(tcp).set_tcp_keepalive(&k) {
        tracing::debug!("setting keepalive on a connection: {e}");
    }
}

/// Shuts a connection at its limit, unless dropped before ([`shut_after`]).
pub struct ShutAfter {
    _running: std::sync::mpsc::Sender<()>,
}

/// Shut `tcp` in `whole` from now, unless the guard is dropped before: a timeout on the socket
/// is each read's, and a stranger may answer a byte at a time without end.
pub fn shut_after(tcp: &TcpStream, whole: Duration) -> io::Result<ShutAfter> {
    use std::sync::mpsc::{RecvTimeoutError, channel};
    let (running, done) = channel::<()>();
    let tcp = tcp.try_clone()?;
    std::thread::Builder::new()
        .name("mmrc-shut-after".into())
        .spawn(move || {
            if done.recv_timeout(whole) == Err(RecvTimeoutError::Timeout) {
                let _ = tcp.shutdown(std::net::Shutdown::Both);
            }
        })?;
    Ok(ShutAfter { _running: running })
}

/// Connect to `addr` within `timeout`, as `me`, for `intent`, and check the server's proof.
/// Returns the stream and the server's key. `Err(PermissionDenied)` carries the server's
/// refusal.
pub fn connect(
    addr: SocketAddr,
    me: &Identity,
    intent: Intent,
    timeout: Duration,
) -> io::Result<(ClientStream, PublicKey)> {
    connect_over(
        TcpStream::connect_timeout(&addr, timeout)?,
        me,
        intent,
        timeout,
    )
}

/// [`connect`] over TCP connection `tcp`, already connected.
pub fn connect_over(
    tcp: TcpStream,
    me: &Identity,
    intent: Intent,
    timeout: Duration,
) -> io::Result<(ClientStream, PublicKey)> {
    tcp.set_nodelay(true)?;
    keep_alive(&tcp);
    tcp.set_read_timeout(Some(timeout))?;
    tcp.set_write_timeout(Some(timeout))?;
    let name = ServerName::try_from("mmrc").expect("a valid name");
    let conn = ClientConnection::new(client_config()?, name).map_err(io::Error::other)?;
    let mut s = StreamOwned::new(conn, tcp);
    while s.conn.is_handshaking() {
        s.conn.complete_io(&mut s.sock)?;
    }
    let ex = exporter(&s.conn)?;
    let intro = ClientIntro {
        version: INTRO_VERSION,
        intent,
        key: me.public(),
        sig: me.sign(&proof_text(b"mmrc client", &ex, intent)),
    };
    write_small(&mut s, &intro, INTRO_MAX)?;
    match read_small::<_, ServerIntro>(&mut s, INTRO_MAX)? {
        ServerIntro::Accepted { key, sig } => {
            if !verify(&key, &proof_text(b"mmrc server", &ex, intent), &sig) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the other machine's identity proof failed",
                ));
            }
            s.sock.set_read_timeout(None)?;
            s.sock.set_write_timeout(None)?;
            Ok((s, key))
        }
        ServerIntro::Refused(why) => Err(io::Error::new(io::ErrorKind::PermissionDenied, why)),
    }
}

/// What the server decides about a client's proven key and intent.
pub enum Admit {
    Yes,
    No(String),
}

/// Run the server side on accepted `tcp` within `timeout`: the TLS handshake, the client's
/// intro and proof, `admit`'s decision, and (when admitted) this side's proof. Returns the
/// stream, the client's key and intent.
pub fn accept(
    tcp: TcpStream,
    me: &Identity,
    timeout: Duration,
    admit: &dyn Fn(&PublicKey, Intent) -> Admit,
) -> io::Result<(ServerStream, PublicKey, Intent)> {
    tcp.set_nodelay(true)?;
    keep_alive(&tcp);
    tcp.set_read_timeout(Some(timeout))?;
    tcp.set_write_timeout(Some(timeout))?;
    let conn = ServerConnection::new(server_config()?).map_err(io::Error::other)?;
    let mut s = StreamOwned::new(conn, tcp);
    while s.conn.is_handshaking() {
        s.conn.complete_io(&mut s.sock)?;
    }
    let ex = exporter(&s.conn)?;
    let intro: ClientIntro = read_small(&mut s, INTRO_MAX)?;
    if intro.version != INTRO_VERSION {
        write_small(
            &mut s,
            &ServerIntro::Refused(format!(
                "intro version {} is not {INTRO_VERSION}",
                intro.version
            )),
            INTRO_MAX,
        )?;
        return Err(io::Error::new(io::ErrorKind::InvalidData, "intro version"));
    }
    if !verify(
        &intro.key,
        &proof_text(b"mmrc client", &ex, intro.intent),
        &intro.sig,
    ) {
        write_small(
            &mut s,
            &ServerIntro::Refused("identity proof failed".into()),
            INTRO_MAX,
        )?;
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "client proof failed",
        ));
    }
    if let Admit::No(why) = admit(&intro.key, intro.intent) {
        write_small(&mut s, &ServerIntro::Refused(why.clone()), INTRO_MAX)?;
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, why));
    }
    let answer = ServerIntro::Accepted {
        key: me.public(),
        sig: me.sign(&proof_text(b"mmrc server", &ex, intro.intent)),
    };
    write_small(&mut s, &answer, INTRO_MAX)?;
    s.sock.set_read_timeout(None)?;
    s.sock.set_write_timeout(None)?;
    Ok((s, intro.key, intro.intent))
}

/// The exporter of an established connection, for binding a PAKE to the channel.
pub fn client_exporter(s: &ClientStream) -> io::Result<[u8; 32]> {
    exporter(&s.conn)
}

/// [`client_exporter`] for the server side.
pub fn server_exporter(s: &ServerStream) -> io::Result<[u8; 32]> {
    exporter(&s.conn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// Both ends of a connection: the client's and the server's results, and their identities.
    type Pair = (
        io::Result<(ClientStream, PublicKey)>,
        io::Result<(ServerStream, PublicKey, Intent)>,
        Identity,
        Identity,
    );

    fn pair(intent: Intent, allow: bool) -> Pair {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let (a, b) = (Identity::generate(), Identity::generate());
        let b2 = b.clone();
        let server = std::thread::spawn(move || {
            let (tcp, _) = l.accept().unwrap();
            accept(tcp, &b2, Duration::from_secs(5), &|_, _| {
                if allow {
                    Admit::Yes
                } else {
                    Admit::No("not a member".into())
                }
            })
        });
        let c = connect(addr, &a, intent, Duration::from_secs(5));
        let s = server.join().unwrap();
        (c, s, a, b)
    }

    #[test]
    fn both_sides_learn_each_others_key_and_talk() {
        let (c, s, a, b) = pair(Intent::Peer, true);
        let (mut c, server_key) = c.unwrap();
        let (mut s, client_key, intent) = s.unwrap();
        assert_eq!(server_key, b.public());
        assert_eq!(client_key, a.public());
        assert_eq!(intent, Intent::Peer);
        c.write_all(b"ping").unwrap();
        c.flush().unwrap();
        let mut buf = [0u8; 4];
        s.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ping");
        assert_eq!(client_exporter(&c).unwrap(), server_exporter(&s).unwrap());
    }

    #[test]
    fn a_refused_client_learns_no_key() {
        let (c, s, _, _) = pair(Intent::Peer, false);
        let e = c.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(e.to_string(), "not a member");
        assert!(s.is_err());
    }

    /// Both ends probe an idle connection, so one whose other machine vanished ends.
    #[test]
    fn idle_connections_are_probed() {
        let (c, s, _, _) = pair(Intent::Peer, true);
        let (c, s) = (c.unwrap().0, s.unwrap().0);
        for sock in [&c.sock, &s.sock] {
            assert!(socket2::SockRef::from(sock).keepalive().unwrap());
        }
    }
}
