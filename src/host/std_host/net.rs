use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use crate::host::{IoOpOutcome, SysError};
use crate::net::{format_host_port, normalize_dns_host, split_host_port};
use crate::perm::PermissionManifest;

pub(super) struct StdTcpListener {
    pub listener: TcpListener,
    pub pending_accepted: VecDeque<(TcpStream, SocketAddr)>,
    pub nonblocking: bool,
    pub read_timeout_ms: Option<i64>,
}

pub(super) struct StdTcpStream {
    pub stream: TcpStream,
    pub nonblocking: bool,
    pub read_timeout_ms: Option<i64>,
    pub write_timeout_ms: Option<i64>,
    pub peer_closed: bool,
    pub shut_read: bool,
    pub shut_write: bool,
    #[cfg(feature = "tls")]
    pub tls: Option<Box<btvm_tls::TlsSession>>,
}

impl StdTcpStream {
    pub(super) fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            nonblocking: false,
            read_timeout_ms: None,
            write_timeout_ms: None,
            peer_closed: false,
            shut_read: false,
            shut_write: false,
            #[cfg(feature = "tls")]
            tls: None,
        }
    }
}

pub(super) struct StdUdpSocket {
    pub socket: UdpSocket,
    pub nonblocking: bool,
    pub read_timeout_ms: Option<i64>,
    pub write_timeout_ms: Option<i64>,
    pub connected_peer: Option<SocketAddr>,
}

pub(super) enum StdNetPollTarget<'a> {
    TcpListener(&'a mut StdTcpListener),
    TcpStream(&'a mut StdTcpStream),
    UdpSocket(&'a mut StdUdpSocket),
}

struct PendingConnect {
    addr: String,
    result: Option<io::Result<TcpStream>>,
    rx: mpsc::Receiver<io::Result<TcpStream>>,
}

pub(super) struct StdNetState {
    pending_connects: HashMap<usize, PendingConnect>,
    pub cli_net_manifest: PermissionManifest,
    local_progress: bool,
}

impl Default for StdNetState {
    fn default() -> Self {
        Self::new()
    }
}

impl StdNetState {
    pub fn new() -> Self {
        Self {
            pending_connects: HashMap::new(),
            cli_net_manifest: PermissionManifest::default(),
            local_progress: false,
        }
    }

    pub fn mark_progress(&mut self) {
        self.local_progress = true;
    }

    pub fn take_progress(&mut self) -> bool {
        let mut ready = self.local_progress;
        self.local_progress = false;
        for pending in self.pending_connects.values_mut() {
            if pending.result.is_some() {
                ready = true;
                continue;
            }
            match pending.rx.try_recv() {
                Ok(res) => {
                    pending.result = Some(res);
                    ready = true;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    pending.result = Some(Err(io::Error::other("connect worker disconnected")));
                    ready = true;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        ready
    }

    pub fn has_pending_connects(&self) -> bool {
        !self.pending_connects.is_empty()
    }

    pub fn cancel_controller(&mut self, controller_idx: usize) {
        self.pending_connects.remove(&controller_idx);
    }

    pub fn start_or_poll_connect(
        &mut self,
        controller_idx: usize,
        addr: &str,
        timeout_ms: i64,
    ) -> IoOpOutcome<StdTcpStream> {
        if let Some(existing) = self.pending_connects.get(&controller_idx)
            && existing.addr != addr
        {
            self.pending_connects.remove(&controller_idx);
        }

        if let Some(pending) = self.pending_connects.get_mut(&controller_idx) {
            let outcome = if let Some(res) = pending.result.take() {
                Some(res)
            } else {
                match pending.rx.try_recv() {
                    Ok(res) => Some(res),
                    Err(mpsc::TryRecvError::Empty) => None,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        Some(Err(io::Error::other("connect worker disconnected")))
                    }
                }
            };
            if let Some(res) = outcome {
                self.pending_connects.remove(&controller_idx);
                return IoOpOutcome::Ready(finish_connected_stream(res));
            }
            if timeout_ms == 0 {
                self.pending_connects.remove(&controller_idx);
                return IoOpOutcome::Ready(Err(SysError::Eagain));
            }
            return IoOpOutcome::WouldBlock {
                timeout_ms: (timeout_ms >= 0).then_some(timeout_ms),
            };
        }

        let sock_addrs = match resolve_socket_addrs(addr) {
            Ok(addrs) => addrs,
            Err(err) => return IoOpOutcome::Ready(Err(err)),
        };

        if timeout_ms == 0 {
            let res = connect_any_with_timeout(&sock_addrs, Duration::from_millis(2));
            return match res {
                Ok(stream) => IoOpOutcome::Ready(finish_connected_stream(Ok(stream))),
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) =>
                {
                    IoOpOutcome::Ready(Err(SysError::Eagain))
                }
                Err(err) => IoOpOutcome::Ready(Err(map_net_io_error(err))),
            };
        }

        let (tx, rx) = mpsc::channel();
        let worker_timeout = (timeout_ms > 0).then(|| Duration::from_millis(timeout_ms as u64));
        thread::spawn(move || {
            let res = match worker_timeout {
                Some(dur) => connect_any_with_timeout(&sock_addrs, dur),
                None => connect_any_blocking(&sock_addrs),
            };
            let _ = tx.send(res);
        });

        // Give local loopback connections a tiny window to complete without parking.
        match rx.recv_timeout(Duration::from_micros(500)) {
            Ok(res) => IoOpOutcome::Ready(finish_connected_stream(res)),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.pending_connects.insert(
                    controller_idx,
                    PendingConnect {
                        addr: addr.to_string(),
                        result: None,
                        rx,
                    },
                );
                IoOpOutcome::WouldBlock {
                    timeout_ms: (timeout_ms >= 0).then_some(timeout_ms),
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => IoOpOutcome::Ready(Err(SysError::Eio)),
        }
    }
}

fn finish_connected_stream(res: io::Result<TcpStream>) -> Result<StdTcpStream, SysError> {
    let stream = res.map_err(map_net_io_error)?;
    stream.set_nonblocking(true).map_err(map_net_io_error)?;
    Ok(StdTcpStream::new(stream))
}

fn connect_any_blocking(addrs: &[SocketAddr]) -> io::Result<TcpStream> {
    let mut last_err = io::Error::new(io::ErrorKind::InvalidInput, "no socket addresses");
    for sa in addrs {
        match TcpStream::connect(sa) {
            Ok(s) => return Ok(s),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

fn connect_any_with_timeout(addrs: &[SocketAddr], timeout: Duration) -> io::Result<TcpStream> {
    let mut last_err = io::Error::new(io::ErrorKind::TimedOut, "connect timed out");
    let per_addr = (timeout / (addrs.len().max(1) as u32)).max(Duration::from_millis(1));
    for sa in addrs {
        match TcpStream::connect_timeout(sa, per_addr) {
            Ok(s) => return Ok(s),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

pub(super) fn map_net_io_error(err: io::Error) -> SysError {
    match err.kind() {
        io::ErrorKind::WouldBlock => SysError::Eagain,
        io::ErrorKind::TimedOut => SysError::Etimedout,
        io::ErrorKind::ConnectionRefused => SysError::Econnrefused,
        io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::BrokenPipe => SysError::Econnreset,
        io::ErrorKind::AddrInUse => SysError::Eaddrinuse,
        io::ErrorKind::NotConnected => SysError::Enotconn,
        io::ErrorKind::AddrNotAvailable
        | io::ErrorKind::InvalidInput
        | io::ErrorKind::InvalidData => SysError::Einval,
        io::ErrorKind::PermissionDenied => SysError::Eacces,
        io::ErrorKind::NotFound => SysError::Enoent,
        io::ErrorKind::AlreadyExists => SysError::Eexist,
        _ => SysError::Eio,
    }
}

pub(super) fn format_socket_addr(sa: SocketAddr) -> String {
    format_host_port(&sa.ip().to_string(), sa.port())
}

pub(super) fn resolve_socket_addrs(addr: &str) -> Result<Vec<SocketAddr>, SysError> {
    let (host, port) = split_host_port(addr)?;
    let addrs: Vec<SocketAddr> = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| match e.kind() {
            io::ErrorKind::InvalidInput => SysError::Einval,
            _ => SysError::Enoent,
        })?
        .collect();
    if addrs.is_empty() {
        return Err(SysError::Enoent);
    }
    Ok(addrs)
}

pub(super) fn resolve_host_ips(host: &str) -> Result<Vec<String>, SysError> {
    let norm = normalize_dns_host(host)?;
    let addrs = (norm.as_str(), 0_u16)
        .to_socket_addrs()
        .map_err(|_| SysError::Enoent)?;
    let mut out = Vec::new();
    for sa in addrs {
        let ip = sa.ip().to_string();
        if !out.contains(&ip) {
            out.push(ip);
        }
    }
    if out.is_empty() {
        return Err(SysError::Enoent);
    }
    Ok(out)
}

pub(super) fn tcp_listen(addr: &str) -> Result<(StdTcpListener, u16), SysError> {
    let addrs = resolve_socket_addrs(addr)?;
    let listener = TcpListener::bind(addrs.as_slice()).map_err(map_net_io_error)?;
    listener.set_nonblocking(true).map_err(map_net_io_error)?;
    let port = listener.local_addr().map_err(map_net_io_error)?.port();
    Ok((
        StdTcpListener {
            listener,
            pending_accepted: VecDeque::new(),
            nonblocking: false,
            read_timeout_ms: None,
        },
        port,
    ))
}

pub(super) fn tcp_accept(
    listener: &mut StdTcpListener,
    timeout_ms: i64,
) -> IoOpOutcome<(StdTcpStream, String)> {
    if let Some((stream, peer)) = listener.pending_accepted.pop_front() {
        return IoOpOutcome::Ready(Ok((StdTcpStream::new(stream), format_socket_addr(peer))));
    }
    match listener.listener.accept() {
        Ok((stream, peer)) => {
            if let Err(err) = stream.set_nonblocking(true) {
                return IoOpOutcome::Ready(Err(map_net_io_error(err)));
            }
            IoOpOutcome::Ready(Ok((StdTcpStream::new(stream), format_socket_addr(peer))))
        }
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
            if listener.nonblocking || timeout_ms == 0 {
                IoOpOutcome::Ready(Err(SysError::Eagain))
            } else {
                let eff_timeout = if timeout_ms > 0 {
                    Some(timeout_ms)
                } else {
                    listener.read_timeout_ms
                };
                IoOpOutcome::WouldBlock {
                    timeout_ms: eff_timeout,
                }
            }
        }
        Err(err) => IoOpOutcome::Ready(Err(map_net_io_error(err))),
    }
}

pub(super) fn tcp_read(stream: &mut StdTcpStream, buf: &mut [u8]) -> IoOpOutcome<usize> {
    #[cfg(feature = "tls")]
    if stream.tls.is_some() {
        return super::tls::tls_read(stream, buf);
    }
    if stream.shut_read || buf.is_empty() {
        return IoOpOutcome::Ready(Ok(0));
    }
    match stream.stream.read(buf) {
        Ok(0) => {
            stream.peer_closed = true;
            IoOpOutcome::Ready(Ok(0))
        }
        Ok(n) => IoOpOutcome::Ready(Ok(n)),
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
            if stream.nonblocking {
                IoOpOutcome::Ready(Err(SysError::Eagain))
            } else {
                IoOpOutcome::WouldBlock {
                    timeout_ms: stream.read_timeout_ms,
                }
            }
        }
        Err(err) => IoOpOutcome::Ready(Err(map_net_io_error(err))),
    }
}

pub(super) fn tcp_write(stream: &mut StdTcpStream, buf: &[u8]) -> IoOpOutcome<usize> {
    #[cfg(feature = "tls")]
    if stream.tls.is_some() {
        return super::tls::tls_write(stream, buf);
    }
    if stream.shut_write {
        return IoOpOutcome::Ready(Err(SysError::Econnreset));
    }
    if buf.is_empty() {
        return IoOpOutcome::Ready(Ok(0));
    }
    match stream.stream.write(buf) {
        Ok(n) => IoOpOutcome::Ready(Ok(n)),
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
            if stream.nonblocking {
                IoOpOutcome::Ready(Err(SysError::Eagain))
            } else {
                IoOpOutcome::WouldBlock {
                    timeout_ms: stream.write_timeout_ms,
                }
            }
        }
        Err(err) => IoOpOutcome::Ready(Err(map_net_io_error(err))),
    }
}

pub(super) fn udp_bind(addr: &str) -> Result<(StdUdpSocket, u16), SysError> {
    let addrs = resolve_socket_addrs(addr)?;
    let socket = UdpSocket::bind(addrs.as_slice()).map_err(map_net_io_error)?;
    socket.set_nonblocking(true).map_err(map_net_io_error)?;
    let port = socket.local_addr().map_err(map_net_io_error)?.port();
    Ok((
        StdUdpSocket {
            socket,
            nonblocking: false,
            read_timeout_ms: None,
            write_timeout_ms: None,
            connected_peer: None,
        },
        port,
    ))
}

pub(super) fn udp_sendto(sock: &StdUdpSocket, addr: &str, data: &[u8]) -> Result<usize, SysError> {
    let addrs = resolve_socket_addrs(addr)?;
    sock.socket
        .send_to(data, addrs[0])
        .map_err(map_net_io_error)
}

pub(super) fn udp_recvfrom(
    sock: &StdUdpSocket,
    buf: &mut [u8],
    timeout_ms: i64,
) -> IoOpOutcome<(usize, String)> {
    match sock.socket.recv_from(buf) {
        Ok((n, peer)) => IoOpOutcome::Ready(Ok((n, format_socket_addr(peer)))),
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
            if sock.nonblocking || timeout_ms == 0 {
                IoOpOutcome::Ready(Err(SysError::Eagain))
            } else {
                let eff_timeout = if timeout_ms > 0 {
                    Some(timeout_ms)
                } else {
                    sock.read_timeout_ms
                };
                IoOpOutcome::WouldBlock {
                    timeout_ms: eff_timeout,
                }
            }
        }
        Err(err) => IoOpOutcome::Ready(Err(map_net_io_error(err))),
    }
}

pub(super) fn udp_connect(sock: &mut StdUdpSocket, addr: &str) -> Result<(), SysError> {
    let addrs = resolve_socket_addrs(addr)?;
    sock.socket.connect(addrs[0]).map_err(map_net_io_error)?;
    sock.connected_peer = Some(addrs[0]);
    Ok(())
}

pub(super) fn udp_read(sock: &StdUdpSocket, buf: &mut [u8]) -> IoOpOutcome<usize> {
    if sock.connected_peer.is_none() {
        return IoOpOutcome::Ready(Err(SysError::Enotconn));
    }
    match sock.socket.recv(buf) {
        Ok(n) => IoOpOutcome::Ready(Ok(n)),
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
            if sock.nonblocking {
                IoOpOutcome::Ready(Err(SysError::Eagain))
            } else {
                IoOpOutcome::WouldBlock {
                    timeout_ms: sock.read_timeout_ms,
                }
            }
        }
        Err(err) => IoOpOutcome::Ready(Err(map_net_io_error(err))),
    }
}

pub(super) fn udp_write(sock: &StdUdpSocket, buf: &[u8]) -> IoOpOutcome<usize> {
    if sock.connected_peer.is_none() {
        return IoOpOutcome::Ready(Err(SysError::Enotconn));
    }
    match sock.socket.send(buf) {
        Ok(n) => IoOpOutcome::Ready(Ok(n)),
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
            if sock.nonblocking {
                IoOpOutcome::Ready(Err(SysError::Eagain))
            } else {
                IoOpOutcome::WouldBlock {
                    timeout_ms: sock.write_timeout_ms,
                }
            }
        }
        Err(err) => IoOpOutcome::Ready(Err(map_net_io_error(err))),
    }
}
