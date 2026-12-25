//! Carry an established TLS connection to and from a Unix socket, so the peer protocol runs
//! over TLS exactly as it runs over any daemon socket (`Session` keeps its `UnixStream`).
//!
//! One thread per connection drives the TLS state by hand with poll(2) on both sockets:
//! bytes from the Unix side are encrypted onto TCP, bytes from TCP are decrypted onto the Unix
//! side. Each direction closes on its own (a Unix EOF sends close_notify; a close_notify shuts
//! the Unix side's write half), so half-closed sessions behave as on a plain socket.

use crate::sys::net::{self as net, POLLERR, POLLHUP, POLLIN, POLLNVAL, POLLOUT, UnixStream};
use rustls::Connection;
use std::io::{self, Read, Write};
use std::net::TcpStream;

/// Most plaintext held for the Unix side before TCP reads pause (backpressure).
const PENDING_MAX: usize = 4 << 20;
/// One read's buffer, on either socket.
const CHUNK: usize = 256 * 1024;
/// The send and receive buffer asked for on each end of a bridged Unix pair.
const UNIX_BUF: usize = 2 << 20;

/// Bytes waiting to be written, consumed from the front without moving the rest.
struct Pending {
    buf: Vec<u8>,
    start: usize,
}

impl Pending {
    fn len(&self) -> usize {
        self.buf.len() - self.start
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn bytes(&self) -> &[u8] {
        &self.buf[self.start..]
    }

    fn extend(&mut self, b: &[u8]) {
        if self.start > 0 && self.start >= self.buf.len() / 2 {
            self.buf.drain(..self.start);
            self.start = 0;
        }
        self.buf.extend_from_slice(b);
    }

    fn consume(&mut self, n: usize) {
        self.start += n;
        if self.start == self.buf.len() {
            self.buf.clear();
            self.start = 0;
        }
    }
}

/// Pump between `conn` over `tcp` and `unix` until both directions are closed or either side
/// fails. `already` is plaintext the TLS side delivered before the pump started (it goes to the
/// Unix side first).
///
/// TCP is read `CHUNK` bytes at a time into a buffer of its own, which feeds the TLS state in
/// the small pieces it takes, its plaintext taken out after each piece.
pub fn pump(conn: Connection, mut tcp: TcpStream, unix: UnixStream, already: Vec<u8>) {
    pump_on(conn, &mut tcp, unix, already);
}

/// [`pump`] for a socket `held` notes as dialed through a direct interface; the note is
/// forgotten before the socket closes.
fn pump_held(
    conn: Connection,
    mut tcp: TcpStream,
    unix: UnixStream,
    already: Vec<u8>,
    held: crate::net::direct::Held,
) {
    pump_on(conn, &mut tcp, unix, already);
    drop(held);
    drop(tcp);
}

#[cfg(test)]
thread_local! {
    /// The waits this thread's pump made.
    static WAITS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// [`pump`] over `tcp`.
fn pump_on(mut conn: Connection, tcp: &mut TcpStream, mut unix: UnixStream, already: Vec<u8>) {
    if tcp.set_nonblocking(true).is_err() || unix.set_nonblocking(true).is_err() {
        return;
    }
    conn.set_buffer_limit(None);
    let mut to_unix = Pending {
        buf: already,
        start: 0,
    };
    // Directions: TCP→Unix open until close_notify/EOF from TCP; Unix→TCP until Unix EOF.
    let mut tcp_in_open = true;
    let mut unix_in_open = true;
    let mut unix_write_shut = false;
    // TLS bytes read from TCP and not yet given to `conn`: `tls_in[fed..got]`.
    let mut tls_in = vec![0u8; CHUNK];
    let (mut fed, mut got) = (0usize, 0usize);
    // TCP reached its end; `conn` is told once every byte before it was fed.
    let mut tcp_eof = false;
    let mut buf = vec![0u8; CHUNK];
    loop {
        // Plaintext the TLS side has, and the TLS bytes read for it: to the pending Unix buffer.
        while tcp_in_open && to_unix.len() < PENDING_MAX {
            match conn.reader().read(&mut buf) {
                Ok(0) => {
                    tcp_in_open = false;
                    break;
                }
                Ok(n) => {
                    to_unix.extend(&buf[..n]);
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => return,
            }
            if fed < got {
                let mut piece = &tls_in[fed..got];
                match conn.read_tls(&mut piece) {
                    Ok(n) => fed += n,
                    Err(_) => return,
                }
            } else if tcp_eof {
                // EOF without close_notify: the other end is gone.
                let _ = conn.read_tls(&mut io::empty());
                let _ = conn.process_new_packets();
                tcp_in_open = false;
                break;
            } else {
                break;
            }
            if conn.process_new_packets().is_err() {
                let _ = conn.write_tls(tcp);
                return;
            }
        }
        if fed == got {
            (fed, got) = (0, 0);
        }
        let was_full = to_unix.len() >= PENDING_MAX;
        // Pending plaintext to the Unix side.
        while !to_unix.is_empty() {
            match unix.write(to_unix.bytes()) {
                Ok(0) => return,
                Ok(n) => to_unix.consume(n),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
        if !tcp_in_open && to_unix.is_empty() && !unix_write_shut {
            let _ = unix.shutdown(std::net::Shutdown::Write);
            unix_write_shut = true;
        }
        // Encrypted bytes to TCP.
        while conn.wants_write() {
            match conn.write_tls(tcp) {
                Ok(0) => return,
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
        if !tcp_in_open && !unix_in_open && to_unix.is_empty() && !conn.wants_write() {
            let _ = tcp.shutdown(std::net::Shutdown::Both);
            return;
        }
        // Room again for what the TLS side holds, or what TCP gave it: take that first.
        if tcp_in_open && was_full && to_unix.len() < PENDING_MAX {
            continue;
        }
        // Wait for something to do.
        let tls_backlog = conn.wants_write();
        let want_tcp = tcp_in_open && !tcp_eof && got == 0 && to_unix.len() < PENDING_MAX;
        let unix_events = (if unix_in_open && !tls_backlog {
            POLLIN
        } else {
            0
        }) | (if to_unix.is_empty() { 0 } else { POLLOUT });
        let mut fds = [
            net::entry(
                net::raw(&*tcp),
                (if want_tcp { POLLIN } else { 0 }) | (if tls_backlog { POLLOUT } else { 0 }),
            ),
            net::entry(net::raw(&unix), unix_events),
        ];
        if fds[0].events == 0 && unix_events == 0 {
            // Nothing can move: one side is done and the other has nothing to send.
            if !tcp_in_open && !unix_in_open {
                return;
            }
        }
        // The Unix side is watched while something is asked of it; with nothing asked, only
        // where a hang-up says its other end is gone (it then ends the pump).
        let watched = if unix_events != 0 || net::UNIX_HUP_IS_GONE {
            2
        } else {
            1
        };
        #[cfg(test)]
        WAITS.with(|w| w.set(w.get() + 1));
        if let Err(e) = net::poll(&mut fds[..watched], 60_000) {
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        let unix_revents = if watched == 2 { fds[1].revents } else { 0 };
        let bad = POLLERR | POLLNVAL;
        if fds[0].revents & bad != 0 || unix_revents & POLLNVAL != 0 {
            return;
        }
        if net::UNIX_HUP_IS_GONE && !unix_in_open && unix_revents & POLLHUP != 0 {
            // The Unix side's other end can take nothing more: what TCP sends has nowhere to
            // go. The close_notify already queued goes out, then TCP is shut.
            while conn.wants_write() {
                if !matches!(conn.write_tls(tcp), Ok(n) if n > 0) {
                    break;
                }
            }
            let _ = tcp.shutdown(std::net::Shutdown::Both);
            return;
        }
        // TCP readable (or hung up): take its bytes in.
        if fds[0].revents & (POLLIN | POLLHUP) != 0 && want_tcp {
            match tcp.read(&mut tls_in) {
                Ok(0) => tcp_eof = true,
                Ok(n) => got = n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
        // Unix readable (or hung up): encrypt what it sent.
        if unix_revents & (POLLIN | POLLHUP) != 0 && unix_in_open {
            match unix.read(&mut buf) {
                Ok(0) => {
                    unix_in_open = false;
                    conn.send_close_notify();
                }
                Ok(n) => {
                    if conn.writer().write_all(&buf[..n]).is_err() {
                        return;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => {
                    unix_in_open = false;
                    conn.send_close_notify();
                }
            }
        }
    }
}

/// A connected Unix pair whose ends hold up to [`UNIX_BUF`] bytes each way (as much as the
/// system allows).
fn unix_pair() -> io::Result<(UnixStream, UnixStream)> {
    let (a, b) = UnixStream::pair()?;
    for s in [&a, &b] {
        net::set_buffers(s, UNIX_BUF);
    }
    Ok((a, b))
}

/// Start [`pump`] on its own thread for an established connection, returning the Unix end the
/// caller uses as a plain socket.
pub fn spawn(conn: Connection, tcp: TcpStream, already: Vec<u8>) -> io::Result<UnixStream> {
    let (ours, theirs) = unix_pair()?;
    std::thread::Builder::new()
        .name("mmrc-bridge".into())
        .spawn(move || pump(conn, tcp, theirs, already))?;
    Ok(ours)
}

/// [`spawn`] for a socket dialed through the direct interface with index `cable` (0: none),
/// held for [`crate::net::direct::cut_dialed`] while it is pumped.
pub fn spawn_dialed(
    conn: Connection,
    tcp: TcpStream,
    already: Vec<u8>,
    cable: u32,
) -> io::Result<UnixStream> {
    if cable == 0 {
        return spawn(conn, tcp, already);
    }
    let held = crate::net::direct::hold(cable, &tcp);
    let (ours, theirs) = unix_pair()?;
    std::thread::Builder::new()
        .name("mmrc-bridge".into())
        .spawn(move || pump_held(conn, tcp, theirs, already, held))?;
    Ok(ours)
}

/// [`pump`] between `conn` over `tcp` and an existing Unix stream, on its own thread.
pub fn spawn_to(
    conn: Connection,
    tcp: TcpStream,
    unix: UnixStream,
    already: Vec<u8>,
) -> io::Result<()> {
    std::thread::Builder::new()
        .name("mmrc-bridge".into())
        .spawn(move || pump(conn, tcp, unix, already))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::identity::Identity;
    use crate::net::tls::{self, Admit, Intent};
    use std::net::TcpListener;
    use std::time::Duration;

    /// A client's Unix end talks to a server's Unix end through TLS, both ways, with large
    /// payloads and half-closes.
    #[test]
    fn bytes_cross_both_ways_and_eof_follows() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let (a, b) = (Identity::generate(), Identity::generate());
        let server = std::thread::spawn(move || {
            let (tcp, _) = l.accept().unwrap();
            let (s, _, _) =
                tls::accept(tcp, &b, Duration::from_secs(5), &|_, _| Admit::Yes).unwrap();
            let (conn, tcp) = (s.conn, s.sock);
            spawn(Connection::Server(conn), tcp, Vec::new()).unwrap()
        });
        let (c, _) = tls::connect(addr, &a, Intent::Peer, Duration::from_secs(5)).unwrap();
        let mut client = spawn(Connection::Client(c.conn), c.sock, Vec::new()).unwrap();
        let mut srv = server.join().unwrap();
        let big: Vec<u8> = (0..5_000_000u32).map(|i| (i % 251) as u8).collect();
        let big2 = big.clone();
        let writer = std::thread::spawn(move || {
            client.write_all(&big2).unwrap();
            client.shutdown(std::net::Shutdown::Write).unwrap();
            let mut back = Vec::new();
            client.read_to_end(&mut back).unwrap();
            back
        });
        let mut got = Vec::new();
        srv.read_to_end(&mut got).unwrap();
        assert_eq!(got.len(), big.len());
        assert!(got == big);
        srv.write_all(b"done").unwrap();
        srv.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(writer.join().unwrap(), b"done");
    }

    /// The session closes its Unix end while the far end keeps its connection open and says
    /// nothing: the pump waits quietly (never spinning), and ends once the far end closes, or
    /// at once where a hang-up says the session is gone.
    #[test]
    fn a_closed_session_end_leaves_the_pump_quiet() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let (a, b) = (Identity::generate(), Identity::generate());
        let server = std::thread::spawn(move || {
            let (tcp, _) = l.accept().unwrap();
            let (s, _, _) =
                tls::accept(tcp, &b, Duration::from_secs(5), &|_, _| Admit::Yes).unwrap();
            let (ours, theirs) = unix_pair().unwrap();
            let pump = std::thread::spawn(move || {
                pump(Connection::Server(s.conn), s.sock, theirs, Vec::new());
                WAITS.with(std::cell::Cell::get)
            });
            (ours, pump)
        });
        let (c, _) = tls::connect(addr, &a, Intent::Peer, Duration::from_secs(5)).unwrap();
        let (mut conn, mut sock) = (c.conn, c.sock);
        let (srv, pump) = server.join().unwrap();
        srv.shutdown(std::net::Shutdown::Both).unwrap();
        drop(srv);
        // The far end reads the close_notify, and stays open.
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut buf = [0u8; 64];
        let closed = loop {
            match std::io::Read::read(&mut rustls::Stream::new(&mut conn, &mut sock), &mut buf) {
                Ok(0) => break true,
                Ok(_) => {}
                Err(e) => panic!("{e}"),
            }
        };
        assert!(closed, "close_notify");
        std::thread::sleep(Duration::from_millis(500));
        drop(sock);
        let waits = pump.join().unwrap();
        assert!(waits < 50, "the pump waited {waits} times");
    }

    /// The session stops reading while the far end sends more than the bridge holds, then
    /// the far end goes (closing, or resetting the connection): the pump waits quietly for
    /// the session (never spinning on the hung-up connection) and ends once the session reads;
    /// after a close, the session gets what the bridge held.
    #[test]
    fn a_far_end_gone_while_the_session_reads_nothing_leaves_the_pump_quiet() {
        for reset in [false, true] {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = l.local_addr().unwrap();
            let (a, b) = (Identity::generate(), Identity::generate());
            let server = std::thread::spawn(move || {
                let (tcp, _) = l.accept().unwrap();
                let (s, _, _) =
                    tls::accept(tcp, &b, Duration::from_secs(5), &|_, _| Admit::Yes).unwrap();
                let (ours, theirs) = unix_pair().unwrap();
                let pump = std::thread::spawn(move || {
                    pump(Connection::Server(s.conn), s.sock, theirs, Vec::new());
                    WAITS.with(std::cell::Cell::get)
                });
                (ours, pump)
            });
            let (c, _) = tls::connect(addr, &a, Intent::Peer, Duration::from_secs(5)).unwrap();
            let (mut conn, mut sock) = (c.conn, c.sock);
            let (mut srv, pump) = server.join().unwrap();
            sock.set_write_timeout(Some(Duration::from_millis(500)))
                .unwrap();
            sock.set_read_timeout(Some(Duration::from_millis(500)))
                .unwrap();
            let chunk = vec![7u8; 256 * 1024];
            let mut stream = rustls::Stream::new(&mut conn, &mut sock);
            for _ in 0..256 {
                if std::io::Write::write_all(&mut stream, &chunk).is_err() {
                    break;
                }
            }
            if reset {
                socket2::SockRef::from(&sock)
                    .set_linger(Some(Duration::ZERO))
                    .unwrap();
            }
            drop(sock);
            std::thread::sleep(Duration::from_secs(1));
            srv.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut got = Vec::new();
            let _ = srv.read_to_end(&mut got);
            drop(srv);
            let waits = pump.join().unwrap();
            assert!(
                waits < 500,
                "reset {reset}: the pump waited {waits} times for {} bytes",
                got.len()
            );
            if !reset {
                assert!(got.len() > PENDING_MAX, "{} bytes", got.len());
            }
        }
    }

    /// A Unix reader slower than TCP: the bridge holds what it can, and every byte still
    /// arrives once the reader catches up, with the writer done and the connection still open.
    #[test]
    fn a_slow_reader_gets_every_byte() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let (a, b) = (Identity::generate(), Identity::generate());
        let server = std::thread::spawn(move || {
            let (tcp, _) = l.accept().unwrap();
            let (s, _, _) =
                tls::accept(tcp, &b, Duration::from_secs(5), &|_, _| Admit::Yes).unwrap();
            spawn(Connection::Server(s.conn), s.sock, Vec::new()).unwrap()
        });
        let (c, _) = tls::connect(addr, &a, Intent::Peer, Duration::from_secs(5)).unwrap();
        let mut client = spawn(Connection::Client(c.conn), c.sock, Vec::new()).unwrap();
        let srv = server.join().unwrap();
        for size in [PENDING_MAX + 12_345, 3 * PENDING_MAX + 5] {
            let big: Vec<u8> = (0..size as u32).map(|i| (i % 253) as u8).collect();
            let mut w = srv.try_clone().unwrap();
            let sent = big.clone();
            let writer = std::thread::spawn(move || w.write_all(&sent).unwrap());
            client
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            std::thread::sleep(Duration::from_millis(500));
            let mut got = vec![0u8; size];
            client.read_exact(&mut got).unwrap();
            writer.join().unwrap();
            assert!(got == big);
        }
    }
}
