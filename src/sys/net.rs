//! The local socket the wrapper and daemon talk over (a Unix domain socket: on Windows the
//! AF_UNIX sockets of Windows 10 1803 and later), and `poll` over sockets.

use std::io;

#[cfg(unix)]
pub use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(windows)]
pub use uds_windows::{UnixListener, UnixStream};

#[cfg(unix)]
pub use libc::{POLLERR, POLLHUP, POLLIN, POLLNVAL, POLLOUT, pollfd};
#[cfg(windows)]
pub use windows_sys::Win32::Networking::WinSock::{
    POLLERR, POLLHUP, POLLIN, POLLNVAL, POLLOUT, WSAPOLLFD as pollfd,
};

/// A socket as `poll` names it.
#[cfg(unix)]
pub type RawSock = std::os::fd::RawFd;
/// A socket as `poll` names it.
#[cfg(windows)]
pub type RawSock = windows_sys::Win32::Networking::WinSock::SOCKET;

/// Whether [`poll`] reports a Unix stream hung up (`POLLHUP`) exactly when its other end can
/// neither send nor receive, whatever events were asked for (Linux). Elsewhere a stream whose
/// other end only stopped sending may read as hung up, and one asked for no events may report
/// nothing.
pub const UNIX_HUP_IS_GONE: bool = cfg!(any(target_os = "linux", target_os = "android"));

/// The socket `s` as [`poll`] names it.
#[cfg(unix)]
pub fn raw(s: &impl std::os::fd::AsRawFd) -> RawSock {
    s.as_raw_fd()
}

/// The socket `s` as [`poll`] names it.
#[cfg(windows)]
pub fn raw(s: &impl std::os::windows::io::AsRawSocket) -> RawSock {
    s.as_raw_socket() as RawSock
}

/// An entry for [`poll`]: `fd`, waiting for `events`.
pub fn entry(fd: RawSock, events: i16) -> pollfd {
    pollfd {
        fd,
        events,
        revents: 0,
    }
}

/// `poll(2)` (Windows `WSAPoll`) on sockets: how many entries have `revents`, waiting at most
/// `timeout_ms` (negative: no limit). An interrupted wait is `ErrorKind::Interrupted`.
pub fn poll(fds: &mut [pollfd], timeout_ms: i32) -> io::Result<usize> {
    #[cfg(unix)]
    // SAFETY: `fds` is a valid array of `fds.len()` entries for the duration of the call.
    let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
    #[cfg(windows)]
    // SAFETY: as above.
    let n = unsafe {
        windows_sys::Win32::Networking::WinSock::WSAPoll(
            fds.as_mut_ptr(),
            fds.len() as u32,
            timeout_ms,
        )
    };
    if n < 0 {
        #[cfg(windows)]
        return Err(io::Error::from_raw_os_error(unsafe {
            windows_sys::Win32::Networking::WinSock::WSAGetLastError()
        }));
        #[cfg(unix)]
        return Err(io::Error::last_os_error());
    }
    Ok(n as usize)
}

/// Whether `e`, from a nonblocking socket's `connect`, says the connection is under way
/// (`EINPROGRESS`; `WSAEWOULDBLOCK` on Windows).
pub fn connect_pending(e: &io::Error) -> bool {
    #[cfg(unix)]
    return e.raw_os_error() == Some(libc::EINPROGRESS);
    #[cfg(windows)]
    return e.raw_os_error() == Some(windows_sys::Win32::Networking::WinSock::WSAEWOULDBLOCK);
}

/// The pid of the process at the other end of `s`, if the OS says (`LOCAL_PEERPID` on macOS,
/// `SO_PEERCRED` on Linux, `SIO_AF_UNIX_GETPEERPID` on Windows), and its user.
pub fn peer(s: &UnixStream) -> Option<(crate::sys::Pid, crate::sys::Uid)> {
    crate::sys::peer_of(s)
}

/// Nothing listens on the socket a connect failed on: no file there, or a stale one. Windows
/// says `WSAENETDOWN` for a path in a dir that is not there.
pub fn nobody_listens(e: &io::Error) -> bool {
    let kind = e.kind();
    matches!(
        kind,
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    ) || (cfg!(windows) && kind == io::ErrorKind::NetworkDown)
}

/// Connect to the socket at `path` within `timeout`.
pub fn connect(path: &std::path::Path, timeout: std::time::Duration) -> io::Result<UnixStream> {
    let addr = socket2::SockAddr::unix(path)?;
    let s = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    s.connect_timeout(&addr, timeout)?;
    #[cfg(unix)]
    {
        Ok(s.into())
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::{FromRawSocket, IntoRawSocket};
        // SAFETY: a connected stream socket we own, handed over whole.
        Ok(unsafe { UnixStream::from_raw_socket(s.into_raw_socket()) })
    }
}

/// Ask for send and receive buffers of `bytes` on `s` (as much as the system allows).
pub fn set_buffers(s: &UnixStream, bytes: usize) {
    #[cfg(unix)]
    let s = socket2::SockRef::from(s);
    #[cfg(windows)]
    // SAFETY: the socket stays open while `s` is borrowed, past this function.
    let b = unsafe { std::os::windows::io::BorrowedSocket::borrow_raw(raw(s) as _) };
    #[cfg(windows)]
    let s = socket2::SockRef::from(&b);
    let _ = s.set_send_buffer_size(bytes);
    let _ = s.set_recv_buffer_size(bytes);
}

/// End all I/O on `s`, also a read or write another thread is blocked in ([`shutdown`]).
#[cfg(unix)]
pub fn end(s: &impl std::os::fd::AsRawFd) {
    shutdown(raw(s));
}

/// End all I/O on `s`, also a read or write another thread is blocked in ([`shutdown`]).
#[cfg(windows)]
pub fn end(s: &impl std::os::windows::io::AsRawSocket) {
    shutdown(raw(s));
}

/// End all I/O on socket `s` (`shutdown(SHUT_RDWR)`); never waits. On Windows a shutdown alone
/// leaves a read already blocked in another thread where it is: that one is cancelled, and tried
/// again finds the socket shut.
pub fn shutdown(s: RawSock) {
    // SAFETY: shutdown on a socket number the caller keeps open; it only ends I/O.
    #[cfg(unix)]
    unsafe {
        libc::shutdown(s, libc::SHUT_RDWR)
    };
    // SAFETY: as above.
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::Networking::WinSock::shutdown(
            s,
            windows_sys::Win32::Networking::WinSock::SD_BOTH,
        );
        windows_sys::Win32::System::IO::CancelIoEx(
            s as windows_sys::Win32::Foundation::HANDLE,
            std::ptr::null(),
        );
    };
}

/// One `send` of `buf` on `s`: bytes sent, or -1 with the OS error set. Unix sends with
/// `MSG_DONTWAIT`; Windows, which has no such flag, sends under the socket's write timeout
/// (callers send only once [`poll`] says writable).
pub fn send_nowait(s: &UnixStream, buf: &[u8]) -> isize {
    #[cfg(unix)]
    // SAFETY: send from a live buffer on an open socket.
    unsafe {
        libc::send(raw(s), buf.as_ptr().cast(), buf.len(), libc::MSG_DONTWAIT)
    }
    #[cfg(windows)]
    // SAFETY: as above.
    unsafe {
        windows_sys::Win32::Networking::WinSock::send(
            raw(s),
            buf.as_ptr(),
            buf.len().min(i32::MAX as usize) as i32,
            0,
        ) as isize
    }
}

/// What the kernel knows of a TCP connection: its smoothed round trip and the variation of
/// it, and the payload bytes it sent and of them sent again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TcpInfo {
    pub rtt_us: u32,
    pub rttvar_us: u32,
    /// Payload bytes sent; 0 where the kernel doesn't count them.
    pub sent: u64,
    /// Of `sent`, the bytes retransmitted.
    pub retrans: u64,
    /// Retransmission timeouts in all, where the kernel counts them.
    pub timeouts: u32,
}

/// The kernel's `struct tcp_info`. The `libc` crate's for musl ends before the count of
/// timeouts: the fields up to it follow.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[repr(C)]
struct Told {
    info: libc::tcp_info,
    #[cfg(target_env = "musl")]
    _rcv_wnd: u32,
    #[cfg(target_env = "musl")]
    _rehash: u32,
    #[cfg(target_env = "musl")]
    total_rto: u16,
}

// Where the kernel puts it.
#[cfg(all(target_os = "linux", target_env = "musl"))]
const _: () = assert!(std::mem::offset_of!(Told, total_rto) == 240);

/// [`TcpInfo`] of `s` (`TCP_INFO` on Linux, `TCP_CONNECTION_INFO` on macOS, `SIO_TCP_INFO`
/// on Windows); `None` where the kernel doesn't tell.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn tcp_info(s: &std::net::TcpStream) -> Option<TcpInfo> {
    use std::os::fd::AsRawFd;
    // SAFETY: a zeroed tcp_info is a valid value; the kernel fills what it knows of it.
    let mut i: Told = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<Told>() as libc::socklen_t;
    // SAFETY: `i` is `len` bytes, and `len` is written back.
    let r = unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            (&raw mut i).cast(),
            &mut len,
        )
    };
    (r == 0).then_some(TcpInfo {
        rtt_us: i.info.tcpi_rtt,
        rttvar_us: i.info.tcpi_rttvar,
        sent: i.info.tcpi_bytes_sent,
        retrans: i.info.tcpi_bytes_retrans,
        #[cfg(not(target_env = "musl"))]
        timeouts: u32::from(i.info.tcpi_total_rto),
        #[cfg(target_env = "musl")]
        timeouts: u32::from(i.total_rto),
    })
}

/// [`TcpInfo`] of `s`.
#[cfg(target_os = "macos")]
pub fn tcp_info(s: &std::net::TcpStream) -> Option<TcpInfo> {
    use std::os::fd::AsRawFd;
    // SAFETY: a zeroed tcp_connection_info is a valid value.
    let mut i: libc::tcp_connection_info = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::tcp_connection_info>() as libc::socklen_t;
    // SAFETY: `i` is `len` bytes, and `len` is written back.
    let r = unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_CONNECTION_INFO,
            (&raw mut i).cast(),
            &mut len,
        )
    };
    (r == 0).then_some(TcpInfo {
        rtt_us: i.tcpi_srtt.saturating_mul(1000),
        rttvar_us: i.tcpi_rttvar.saturating_mul(1000),
        sent: i.tcpi_txbytes,
        retrans: i.tcpi_txretransmitbytes,
        timeouts: 0,
    })
}

/// [`TcpInfo`] of `s`.
#[cfg(windows)]
pub fn tcp_info(s: &std::net::TcpStream) -> Option<TcpInfo> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{SIO_TCP_INFO, TCP_INFO_v0, WSAIoctl};
    let version: u32 = 0;
    let mut i = TCP_INFO_v0::default();
    let mut got = 0u32;
    // SAFETY: the in buffer is the version (4 bytes), the out buffer `i`, both sized as
    // given; no overlapped I/O.
    let r = unsafe {
        WSAIoctl(
            s.as_raw_socket() as _,
            SIO_TCP_INFO,
            (&raw const version).cast(),
            4,
            (&raw mut i).cast(),
            std::mem::size_of::<TCP_INFO_v0>() as u32,
            &mut got,
            std::ptr::null_mut(),
            None,
        )
    };
    (r == 0).then_some(TcpInfo {
        rtt_us: i.RttUs,
        rttvar_us: 0,
        sent: i.BytesOut,
        retrans: u64::from(i.BytesRetrans),
        timeouts: i.TimeoutEpisodes,
    })
}

/// [`TcpInfo`] of `s`: not told on this OS.
#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    windows
)))]
pub fn tcp_info(_s: &std::net::TcpStream) -> Option<TcpInfo> {
    None
}

#[cfg(test)]
mod tcp_tests {
    /// A loopback connection tells its round trip and the bytes it sent.
    #[test]
    fn tcp_info_of_a_loopback_connection() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut a = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (mut b, _) = l.accept().unwrap();
        a.write_all(&[1u8; 100_000]).unwrap();
        let mut got = vec![0u8; 100_000];
        b.read_exact(&mut got).unwrap();
        let i = super::tcp_info(&a);
        if cfg!(any(target_os = "linux", target_os = "macos", windows)) {
            let i = i.expect("told");
            assert!(i.sent >= 100_000 || i.sent == 0, "{i:?}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::time::{Duration, Instant};

    /// A read blocked in another thread returns once the socket is ended, long before its
    /// timeout, on both kinds of socket.
    #[test]
    fn a_blocked_read_returns_when_its_socket_is_ended() {
        fn ends(mut reading: impl Read + Send + 'static, end: impl FnOnce()) {
            let began = Instant::now();
            let read = std::thread::spawn(move || reading.read(&mut [0; 8]).unwrap_or(0));
            std::thread::sleep(Duration::from_millis(300));
            end();
            assert_eq!(read.join().unwrap(), 0);
            assert!(began.elapsed() < Duration::from_secs(20));
        }
        let wait = Some(Duration::from_secs(60));
        let (a, _b) = UnixStream::pair().unwrap();
        a.set_read_timeout(wait).unwrap();
        ends(a.try_clone().unwrap(), || super::end(&a));
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let a = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let _b = l.accept().unwrap();
        a.set_read_timeout(wait).unwrap();
        ends(a.try_clone().unwrap(), || super::end(&a));
    }
}
