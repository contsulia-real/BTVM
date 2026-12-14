use std::io;

use crate::host::{IoOpOutcome, SysError};
use crate::net::{
    NET_CTL_LOCAL_ADDR, NET_CTL_PEER_ADDR, NET_CTL_SET_NODELAY, NET_CTL_SET_NONBLOCK,
    NET_CTL_SET_READ_TIMEOUT, NET_CTL_SET_WRITE_TIMEOUT, NET_CTL_SHUTDOWN, NetCtlResult,
    NetShutdown, PollEntry, canonical_net_target, decode_poll_mask, encode_poll_mask,
    normalize_dns_host,
};
use crate::perm::PermissionKind;

use super::net::{
    StdNetPollTarget, StdTcpListener, StdTcpStream, StdUdpSocket, format_socket_addr,
    map_net_io_error, resolve_host_ips, tcp_accept, tcp_listen, udp_bind, udp_recvfrom, udp_sendto,
};

fn ctl_listener(
    listener: &mut StdTcpListener,
    cmd: i64,
    arg0: i64,
) -> Result<NetCtlResult, SysError> {
    match cmd {
        NET_CTL_SET_NONBLOCK => {
            listener.nonblocking = arg0 != 0;
            Ok(NetCtlResult::Unit)
        }
        NET_CTL_SET_READ_TIMEOUT => {
            listener.read_timeout_ms = (arg0 > 0).then_some(arg0);
            Ok(NetCtlResult::Unit)
        }
        NET_CTL_LOCAL_ADDR => {
            let sa = listener.listener.local_addr().map_err(map_net_io_error)?;
            Ok(NetCtlResult::Addr(format_socket_addr(sa)))
        }
        NET_CTL_PEER_ADDR => Err(SysError::Enotconn),
        _ => Err(SysError::Einval),
    }
}

fn ctl_stream(stream: &mut StdTcpStream, cmd: i64, arg0: i64) -> Result<NetCtlResult, SysError> {
    match cmd {
        NET_CTL_SHUTDOWN => {
            let how = match NetShutdown::from_word(arg0)? {
                NetShutdown::Read => {
                    stream.shut_read = true;
                    std::net::Shutdown::Read
                }
                NetShutdown::Write => {
                    stream.shut_write = true;
                    std::net::Shutdown::Write
                }
                NetShutdown::Both => {
                    stream.shut_read = true;
                    stream.shut_write = true;
                    std::net::Shutdown::Both
                }
            };
            stream.stream.shutdown(how).map_err(map_net_io_error)?;
            Ok(NetCtlResult::Unit)
        }
        NET_CTL_SET_NONBLOCK => {
            stream.nonblocking = arg0 != 0;
            Ok(NetCtlResult::Unit)
        }
        NET_CTL_SET_READ_TIMEOUT => {
            stream.read_timeout_ms = (arg0 > 0).then_some(arg0);
            Ok(NetCtlResult::Unit)
        }
        NET_CTL_SET_WRITE_TIMEOUT => {
            stream.write_timeout_ms = (arg0 > 0).then_some(arg0);
            Ok(NetCtlResult::Unit)
        }
        NET_CTL_SET_NODELAY => {
            stream
                .stream
                .set_nodelay(arg0 != 0)
                .map_err(map_net_io_error)?;
            Ok(NetCtlResult::Unit)
        }
        NET_CTL_LOCAL_ADDR => {
            let sa = stream.stream.local_addr().map_err(map_net_io_error)?;
            Ok(NetCtlResult::Addr(format_socket_addr(sa)))
        }
        NET_CTL_PEER_ADDR => {
            let sa = stream.stream.peer_addr().map_err(map_net_io_error)?;
            Ok(NetCtlResult::Addr(format_socket_addr(sa)))
        }
        _ => Err(SysError::Einval),
    }
}

fn ctl_udp(sock: &mut StdUdpSocket, cmd: i64, arg0: i64) -> Result<NetCtlResult, SysError> {
    match cmd {
        NET_CTL_SET_NONBLOCK => {
            sock.nonblocking = arg0 != 0;
            Ok(NetCtlResult::Unit)
        }
        NET_CTL_SET_READ_TIMEOUT => {
            sock.read_timeout_ms = (arg0 > 0).then_some(arg0);
            Ok(NetCtlResult::Unit)
        }
        NET_CTL_SET_WRITE_TIMEOUT => {
            sock.write_timeout_ms = (arg0 > 0).then_some(arg0);
            Ok(NetCtlResult::Unit)
        }
        NET_CTL_LOCAL_ADDR => {
            let sa = sock.socket.local_addr().map_err(map_net_io_error)?;
            Ok(NetCtlResult::Addr(format_socket_addr(sa)))
        }
        NET_CTL_PEER_ADDR => Err(SysError::Enotconn),
        _ => Err(SysError::Einval),
    }
}

fn poll_targets(
    targets: &mut [StdNetPollTarget<'_>],
    entries: &mut [PollEntry],
    timeout_ms: i64,
) -> IoOpOutcome<usize> {
    let mut ready_count = 0_usize;
    for (target, entry) in targets.iter_mut().zip(entries.iter_mut()) {
        let Ok((want_r, want_w, want_e)) = decode_poll_mask(entry.events) else {
            return IoOpOutcome::Ready(Err(SysError::Einval));
        };
        let (r, w, e) = match target {
            StdNetPollTarget::TcpListener(listener) => {
                if !listener.pending_accepted.is_empty() {
                    (true, false, false)
                } else {
                    match listener.listener.accept() {
                        Ok((stream, peer)) => {
                            let _ = stream.set_nonblocking(true);
                            listener.pending_accepted.push_back((stream, peer));
                            (true, false, false)
                        }
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                            (false, false, false)
                        }
                        Err(_) => (false, false, true),
                    }
                }
            }
            StdNetPollTarget::TcpStream(stream) => {
                let mut peek_buf = [0u8; 1];
                let (readable, peek_err) = if stream.shut_read {
                    (true, false)
                } else {
                    match stream.stream.peek(&mut peek_buf) {
                        Ok(0) => {
                            stream.peer_closed = true;
                            (true, false)
                        }
                        Ok(_) => (true, false),
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => (false, false),
                        Err(_) => (true, true),
                    }
                };
                let sock_err = matches!(stream.stream.take_error(), Ok(Some(_)) | Err(_));
                let has_err = peek_err || sock_err;
                let writable = !stream.shut_write && !stream.peer_closed && !has_err;
                (readable, writable, has_err)
            }
            StdNetPollTarget::UdpSocket(sock) => {
                let mut peek_buf = [0u8; 1];
                let (readable, has_err) = match sock.socket.peek(&mut peek_buf) {
                    Ok(_) => (true, false),
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => (false, false),
                    // Windows WSAEMSGSIZE (10040) means a datagram larger than 1 byte is ready.
                    Err(err) if err.raw_os_error() == Some(10040) => (true, false),
                    Err(_) => (false, true),
                };
                (readable, !has_err, has_err)
            }
        };
        let revents = encode_poll_mask(want_r && r, want_w && w, (want_e || e) && e);
        entry.revents = revents;
        if revents != 0 {
            ready_count += 1;
        }
    }
    if ready_count > 0 || timeout_ms == 0 {
        IoOpOutcome::Ready(Ok(ready_count))
    } else {
        IoOpOutcome::WouldBlock {
            timeout_ms: (timeout_ms >= 0).then_some(timeout_ms),
        }
    }
}

impl super::StdHost {
    pub(super) fn net_tcp_listen_impl(&mut self, addr: &str) -> Result<(i64, u16), SysError> {
        let (_, _, canon) = canonical_net_target(addr)?;
        self.authorize_net(PermissionKind::NetListen, &canon)?;
        let (listener, port) = tcp_listen(addr)?;
        let fd = self.alloc_fd();
        self.fds.insert(fd, super::StdFd::TcpListener(listener));
        Ok((fd, port))
    }

    pub(super) fn net_tcp_accept_impl(
        &mut self,
        listener_fd: i64,
        timeout_ms: i64,
    ) -> IoOpOutcome<(i64, String)> {
        let Some(super::StdFd::TcpListener(listener)) = self.fds.get_mut(&listener_fd) else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        match tcp_accept(listener, timeout_ms) {
            IoOpOutcome::WouldBlock { timeout_ms } => IoOpOutcome::WouldBlock { timeout_ms },
            IoOpOutcome::Ready(Err(err)) => IoOpOutcome::Ready(Err(err)),
            IoOpOutcome::Ready(Ok((stream, peer))) => {
                let fd = self.alloc_fd();
                self.fds.insert(fd, super::StdFd::TcpStream(stream));
                self.net.mark_progress();
                IoOpOutcome::Ready(Ok((fd, peer)))
            }
        }
    }

    pub(super) fn net_tcp_connect_impl(
        &mut self,
        controller_idx: usize,
        addr: &str,
        timeout_ms: i64,
    ) -> IoOpOutcome<i64> {
        let (host, _, canon) = match canonical_net_target(addr) {
            Ok(parsed) => parsed,
            Err(err) => return IoOpOutcome::Ready(Err(err)),
        };
        if let Err(err) = self.authorize_net_connect(&host, &canon) {
            return IoOpOutcome::Ready(Err(err));
        }
        match self
            .net
            .start_or_poll_connect(controller_idx, addr, timeout_ms)
        {
            IoOpOutcome::WouldBlock { timeout_ms } => IoOpOutcome::WouldBlock { timeout_ms },
            IoOpOutcome::Ready(Err(err)) => IoOpOutcome::Ready(Err(err)),
            IoOpOutcome::Ready(Ok(stream)) => {
                let fd = self.alloc_fd();
                self.fds.insert(fd, super::StdFd::TcpStream(stream));
                self.net.mark_progress();
                IoOpOutcome::Ready(Ok(fd))
            }
        }
    }

    pub(super) fn net_udp_bind_impl(&mut self, addr: &str) -> Result<(i64, u16), SysError> {
        let (_, _, canon) = canonical_net_target(addr)?;
        self.authorize_net(PermissionKind::NetListen, &canon)?;
        let (sock, port) = udp_bind(addr)?;
        let fd = self.alloc_fd();
        self.fds.insert(fd, super::StdFd::UdpSocket(sock));
        Ok((fd, port))
    }

    pub(super) fn net_udp_sendto_impl(
        &mut self,
        fd: i64,
        addr: &str,
        data: &[u8],
    ) -> Result<usize, SysError> {
        let (host, _, canon) = canonical_net_target(addr)?;
        self.authorize_net_connect(&host, &canon)?;
        let Some(super::StdFd::UdpSocket(sock)) = self.fds.get(&fd) else {
            return Err(SysError::Ebadf);
        };
        let n = udp_sendto(sock, addr, data)?;
        self.net.mark_progress();
        Ok(n)
    }

    pub(super) fn net_udp_recvfrom_impl(
        &mut self,
        fd: i64,
        buf: &mut [u8],
        timeout_ms: i64,
    ) -> IoOpOutcome<(usize, String)> {
        let Some(super::StdFd::UdpSocket(sock)) = self.fds.get(&fd) else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        let outcome = udp_recvfrom(sock, buf, timeout_ms);
        if matches!(outcome, IoOpOutcome::Ready(Ok(_))) {
            self.net.mark_progress();
        }
        outcome
    }

    pub(super) fn net_ctl_impl(
        &mut self,
        fd: i64,
        cmd: i64,
        arg0: i64,
    ) -> Result<NetCtlResult, SysError> {
        let res = match self.fds.get_mut(&fd).ok_or(SysError::Ebadf)? {
            super::StdFd::TcpListener(listener) => ctl_listener(listener, cmd, arg0),
            super::StdFd::TcpStream(stream) => ctl_stream(stream, cmd, arg0),
            super::StdFd::UdpSocket(sock) => ctl_udp(sock, cmd, arg0),
            _ => Err(SysError::Ebadf),
        }?;
        self.net.mark_progress();
        Ok(res)
    }

    pub(super) fn net_poll_impl(
        &mut self,
        entries: &mut [PollEntry],
        timeout_ms: i64,
    ) -> IoOpOutcome<usize> {
        let mut seen = Vec::with_capacity(entries.len());
        for entry in entries.iter() {
            if !self.fds.contains_key(&entry.fd) {
                return IoOpOutcome::Ready(Err(SysError::Ebadf));
            }
            if seen.contains(&entry.fd) {
                return IoOpOutcome::Ready(Err(SysError::Einval));
            }
            seen.push(entry.fd);
        }
        let mut extracted: Vec<(i64, super::StdFd)> = Vec::with_capacity(entries.len());
        for entry in entries.iter() {
            let Some(fd_obj) = self.fds.remove(&entry.fd) else {
                for (k, v) in extracted {
                    self.fds.insert(k, v);
                }
                return IoOpOutcome::Ready(Err(SysError::Ebadf));
            };
            if !matches!(
                fd_obj,
                super::StdFd::TcpListener(_)
                    | super::StdFd::TcpStream(_)
                    | super::StdFd::UdpSocket(_)
            ) {
                self.fds.insert(entry.fd, fd_obj);
                for (k, v) in extracted {
                    self.fds.insert(k, v);
                }
                return IoOpOutcome::Ready(Err(SysError::Ebadf));
            }
            extracted.push((entry.fd, fd_obj));
        }
        let outcome = {
            let mut targets: Vec<StdNetPollTarget<'_>> = extracted
                .iter_mut()
                .map(|(_, fd_obj)| match fd_obj {
                    super::StdFd::TcpListener(l) => StdNetPollTarget::TcpListener(l),
                    super::StdFd::TcpStream(s) => StdNetPollTarget::TcpStream(s),
                    super::StdFd::UdpSocket(u) => StdNetPollTarget::UdpSocket(u),
                    _ => unreachable!(),
                })
                .collect();
            poll_targets(&mut targets, entries, timeout_ms)
        };
        for (k, v) in extracted {
            self.fds.insert(k, v);
        }
        outcome
    }

    pub(super) fn net_resolve_impl(&mut self, host: &str) -> Result<Vec<String>, SysError> {
        let norm = normalize_dns_host(host)?;
        self.authorize_net(PermissionKind::NetDns, &norm)?;
        resolve_host_ips(&norm)
    }
}
