use std::io;

use super::fds::StdFd;
use super::net::{
    StdNetPollTarget, StdTcpListener, StdTcpStream, StdUdpSocket, format_socket_addr,
    map_net_io_error, resolve_host_ips, tcp_accept, tcp_listen, udp_bind, udp_connect,
    udp_recvfrom, udp_sendto,
};
use crate::host::{IoOpOutcome, SysError};
use crate::net::{
    NET_CTL_LOCAL_ADDR, NET_CTL_PEER_ADDR, NET_CTL_SET_BROADCAST, NET_CTL_SET_NODELAY,
    NET_CTL_SET_NONBLOCK, NET_CTL_SET_READ_TIMEOUT, NET_CTL_SET_WRITE_TIMEOUT, NET_CTL_SHUTDOWN,
    NetCtlResult, NetShutdown, PollEntry, canonical_net_target, decode_poll_mask, encode_poll_mask,
    normalize_dns_host,
};
use crate::perm::PermissionKind;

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
            let send_close_notify =
                matches!(how, std::net::Shutdown::Write | std::net::Shutdown::Both);
            #[cfg(feature = "tls")]
            if send_close_notify {
                super::tls::tls_close_notify(stream);
            }
            let _ = send_close_notify;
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
        NET_CTL_SET_BROADCAST => {
            sock.socket
                .set_broadcast(arg0 != 0)
                .map_err(map_net_io_error)?;
            Ok(NetCtlResult::Unit)
        }
        NET_CTL_LOCAL_ADDR => {
            let sa = sock.socket.local_addr().map_err(map_net_io_error)?;
            Ok(NetCtlResult::Addr(format_socket_addr(sa)))
        }
        NET_CTL_PEER_ADDR => sock
            .connected_peer
            .map(|sa| NetCtlResult::Addr(format_socket_addr(sa)))
            .ok_or(SysError::Enotconn),
        _ => Err(SysError::Einval),
    }
}

fn target_poll_state(target: &mut StdNetPollTarget<'_>) -> (bool, bool, bool) {
    match target {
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
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => (false, false, false),
                    Err(_) => (false, false, true),
                }
            }
        }
        StdNetPollTarget::TcpStream(stream) => {
            let mut peek_buf = [0u8; 1];
            let (readable, peek_err) = if stream.shut_read {
                (true, false)
            } else {
                #[cfg(feature = "tls")]
                let buffered_plain = super::tls::tls_poll_readable(stream);
                #[cfg(not(feature = "tls"))]
                let buffered_plain = false;
                if buffered_plain {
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
    }
}

fn apply_poll_entry(entry: &mut PollEntry, state: (bool, bool, bool)) -> Result<bool, SysError> {
    let (want_r, want_w, want_e) = decode_poll_mask(entry.events)?;
    let (r, w, e) = state;
    let revents = encode_poll_mask(want_r && r, want_w && w, (want_e || e) && e);
    entry.revents = revents;
    Ok(revents != 0)
}

impl super::StdHost {
    pub(super) fn net_tcp_listen_impl(&mut self, addr: &str) -> Result<(i64, u16), SysError> {
        let (_, _, canon) = canonical_net_target(addr)?;
        self.authorize_net(PermissionKind::NetListen, &canon)?;
        let (listener, port) = tcp_listen(addr)?;
        let fd = self.alloc_fd();
        self.fds.insert(fd, StdFd::TcpListener(listener));
        Ok((fd, port))
    }

    pub(super) fn net_tcp_accept_impl(
        &mut self,
        listener_fd: i64,
        timeout_ms: i64,
    ) -> IoOpOutcome<(i64, String)> {
        let Some(StdFd::TcpListener(listener)) = self.fds.get_mut(&listener_fd) else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        match tcp_accept(listener, timeout_ms) {
            IoOpOutcome::WouldBlock { timeout_ms } => IoOpOutcome::WouldBlock { timeout_ms },
            IoOpOutcome::Ready(Err(err)) => IoOpOutcome::Ready(Err(err)),
            IoOpOutcome::Ready(Ok((stream, peer))) => {
                let fd = self.alloc_fd();
                self.fds.insert(fd, StdFd::TcpStream(stream));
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
                self.fds.insert(fd, StdFd::TcpStream(stream));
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
        self.fds.insert(fd, StdFd::UdpSocket(sock));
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
        let Some(StdFd::UdpSocket(sock)) = self.fds.get(&fd) else {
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
        let Some(StdFd::UdpSocket(sock)) = self.fds.get(&fd) else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        let outcome = udp_recvfrom(sock, buf, timeout_ms);
        if matches!(outcome, IoOpOutcome::Ready(Ok(_))) {
            self.net.mark_progress();
        }
        outcome
    }

    pub(super) fn net_udp_connect_impl(&mut self, fd: i64, addr: &str) -> Result<(), SysError> {
        let (host, _, canon) = canonical_net_target(addr)?;
        self.authorize_net_connect(&host, &canon)?;
        let Some(StdFd::UdpSocket(sock)) = self.fds.get_mut(&fd) else {
            return Err(SysError::Ebadf);
        };
        udp_connect(sock, addr)?;
        self.net.mark_progress();
        Ok(())
    }

    pub(super) fn net_ctl_impl(
        &mut self,
        fd: i64,
        cmd: i64,
        arg0: i64,
    ) -> Result<NetCtlResult, SysError> {
        if matches!(self.fds.get(&fd), Some(StdFd::QuicStream { .. })) {
            return self.ctl_quic_stream_impl(fd, cmd, arg0);
        }
        let res = match self.fds.get_mut(&fd).ok_or(SysError::Ebadf)? {
            StdFd::TcpListener(listener) => ctl_listener(listener, cmd, arg0),
            StdFd::TcpStream(stream) => ctl_stream(stream, cmd, arg0),
            StdFd::UdpSocket(sock) => ctl_udp(sock, cmd, arg0),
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
        let mut quic_indices = Vec::new();
        for (idx, entry) in entries.iter().enumerate() {
            if seen.contains(&entry.fd) {
                return IoOpOutcome::Ready(Err(SysError::Einval));
            }
            seen.push(entry.fd);
            match self.fds.get(&entry.fd) {
                Some(StdFd::TcpListener(_) | StdFd::TcpStream(_) | StdFd::UdpSocket(_)) => {}
                Some(&StdFd::QuicStream { id, .. }) => quic_indices.push((idx, id)),
                _ => return IoOpOutcome::Ready(Err(SysError::Ebadf)),
            }
        }
        let mut ready_count = 0_usize;
        for &(idx, id) in &quic_indices {
            let state = match self.quic_stream_poll_state(id) {
                Ok(s) => s,
                Err(err) => return IoOpOutcome::Ready(Err(err)),
            };
            match apply_poll_entry(&mut entries[idx], state) {
                Ok(true) => ready_count += 1,
                Ok(false) => {}
                Err(err) => return IoOpOutcome::Ready(Err(err)),
            }
        }
        let mut extracted: Vec<(usize, i64, StdFd)> = Vec::with_capacity(entries.len());
        for (idx, entry) in entries.iter().enumerate() {
            if matches!(self.fds.get(&entry.fd), Some(StdFd::QuicStream { .. })) {
                continue;
            }
            if let Some(fd_obj) = self.fds.remove(&entry.fd) {
                extracted.push((idx, entry.fd, fd_obj));
            }
        }
        let res = (|| -> Result<(), SysError> {
            for (idx, _, fd_obj) in &mut extracted {
                let mut target = match fd_obj {
                    StdFd::TcpListener(l) => StdNetPollTarget::TcpListener(l),
                    StdFd::TcpStream(s) => StdNetPollTarget::TcpStream(s),
                    StdFd::UdpSocket(u) => StdNetPollTarget::UdpSocket(u),
                    _ => unreachable!(),
                };
                let state = target_poll_state(&mut target);
                if apply_poll_entry(&mut entries[*idx], state)? {
                    ready_count += 1;
                }
            }
            Ok(())
        })();
        for (_, fd, fd_obj) in extracted {
            self.fds.insert(fd, fd_obj);
        }
        if let Err(err) = res {
            return IoOpOutcome::Ready(Err(err));
        }
        if ready_count > 0 || timeout_ms == 0 {
            IoOpOutcome::Ready(Ok(ready_count))
        } else {
            IoOpOutcome::WouldBlock {
                timeout_ms: (timeout_ms >= 0).then_some(timeout_ms),
            }
        }
    }

    pub(super) fn net_resolve_impl(&mut self, host: &str) -> Result<Vec<String>, SysError> {
        let norm = normalize_dns_host(host)?;
        self.authorize_net(PermissionKind::NetDns, &norm)?;
        resolve_host_ips(&norm)
    }

    pub(super) fn net_tls_upgrade_impl(&mut self, fd: i64, server_name: &str) -> IoOpOutcome<()> {
        #[cfg(feature = "tls")]
        {
            let config = self.tls_config.clone();
            let Some(StdFd::TcpStream(stream)) = self.fds.get_mut(&fd) else {
                return IoOpOutcome::Ready(Err(SysError::Ebadf));
            };
            let outcome = super::tls::tls_upgrade_stream(&config, stream, server_name);
            if matches!(outcome, IoOpOutcome::Ready(Ok(()))) {
                self.net.mark_progress();
            }
            outcome
        }
        #[cfg(not(feature = "tls"))]
        {
            let _ = (fd, server_name);
            IoOpOutcome::Ready(Err(SysError::Enosys))
        }
    }
}
