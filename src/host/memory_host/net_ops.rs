use crate::host::{IoOpOutcome, SysError};
use crate::net::{
    NET_CTL_LOCAL_ADDR, NET_CTL_PEER_ADDR, NET_CTL_SET_BROADCAST, NET_CTL_SET_NODELAY,
    NET_CTL_SET_NONBLOCK, NET_CTL_SET_READ_TIMEOUT, NET_CTL_SET_WRITE_TIMEOUT, NET_CTL_SHUTDOWN,
    NetCtlResult, NetShutdown, PollEntry, QuicCtlResult, canonical_net_target, decode_poll_mask,
    encode_poll_mask, format_host_port, normalize_dns_host,
};
use crate::perm::PermissionKind;

use super::net::{MemNetPollTarget, MemoryNet};
use super::quic::MemoryQuic;
use super::{MemFd, MemoryHost};

impl MemoryNet {
    pub fn ctl_listener(
        &mut self,
        listener_id: usize,
        cmd: i64,
        arg0: i64,
    ) -> Result<NetCtlResult, SysError> {
        let listener = self
            .listeners
            .get_mut(&listener_id)
            .ok_or(SysError::Ebadf)?;
        match cmd {
            NET_CTL_SET_NONBLOCK => {
                listener.nonblocking = arg0 != 0;
                Ok(NetCtlResult::Unit)
            }
            NET_CTL_SET_READ_TIMEOUT => {
                listener.read_timeout_ms = (arg0 > 0).then_some(arg0);
                Ok(NetCtlResult::Unit)
            }
            NET_CTL_LOCAL_ADDR => Ok(NetCtlResult::Addr(format_host_port(
                &listener.host,
                listener.port,
            ))),
            NET_CTL_PEER_ADDR => Err(SysError::Enotconn),
            _ => Err(SysError::Einval),
        }
    }

    pub fn ctl_stream(
        &mut self,
        end_id: usize,
        cmd: i64,
        arg0: i64,
    ) -> Result<NetCtlResult, SysError> {
        let end = self.ends.get_mut(&end_id).ok_or(SysError::Ebadf)?;
        match cmd {
            NET_CTL_SHUTDOWN => {
                let how = NetShutdown::from_word(arg0)?;
                let conn = self.conns.get_mut(&end.conn_id).ok_or(SysError::Enotconn)?;
                match how {
                    NetShutdown::Read => {
                        if end.is_client {
                            conn.client_shut_read = true;
                        } else {
                            conn.server_shut_read = true;
                        }
                    }
                    NetShutdown::Write => {
                        if end.is_client {
                            conn.client_shut_write = true;
                        } else {
                            conn.server_shut_write = true;
                        }
                    }
                    NetShutdown::Both => {
                        if end.is_client {
                            conn.client_shut_read = true;
                            conn.client_shut_write = true;
                        } else {
                            conn.server_shut_read = true;
                            conn.server_shut_write = true;
                        }
                    }
                }
                self.progress = true;
                Ok(NetCtlResult::Unit)
            }
            NET_CTL_SET_NONBLOCK => {
                end.nonblocking = arg0 != 0;
                Ok(NetCtlResult::Unit)
            }
            NET_CTL_SET_READ_TIMEOUT => {
                end.read_timeout_ms = (arg0 > 0).then_some(arg0);
                Ok(NetCtlResult::Unit)
            }
            NET_CTL_SET_WRITE_TIMEOUT => {
                end.write_timeout_ms = (arg0 > 0).then_some(arg0);
                Ok(NetCtlResult::Unit)
            }
            NET_CTL_SET_NODELAY => {
                end.nodelay = arg0 != 0;
                Ok(NetCtlResult::Unit)
            }
            NET_CTL_LOCAL_ADDR => Ok(NetCtlResult::Addr(end.local_addr.clone())),
            NET_CTL_PEER_ADDR => Ok(NetCtlResult::Addr(end.peer_addr.clone())),
            _ => Err(SysError::Einval),
        }
    }

    pub fn ctl_udp(
        &mut self,
        udp_id: usize,
        cmd: i64,
        arg0: i64,
    ) -> Result<NetCtlResult, SysError> {
        let sock = self.udp_sockets.get_mut(&udp_id).ok_or(SysError::Ebadf)?;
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
                sock.broadcast = arg0 != 0;
                Ok(NetCtlResult::Unit)
            }
            NET_CTL_LOCAL_ADDR => Ok(NetCtlResult::Addr(format_host_port(&sock.host, sock.port))),
            NET_CTL_PEER_ADDR => sock
                .connected_peer
                .clone()
                .map(NetCtlResult::Addr)
                .ok_or(SysError::Enotconn),
            _ => Err(SysError::Einval),
        }
    }

    #[cfg(test)]
    pub fn poll(
        &self,
        targets: &[MemNetPollTarget],
        entries: &mut [PollEntry],
        timeout_ms: i64,
    ) -> IoOpOutcome<usize> {
        self.poll_with_quic(targets, None, entries, timeout_ms)
    }

    pub(super) fn poll_with_quic(
        &self,
        targets: &[MemNetPollTarget],
        quic: Option<&MemoryQuic>,
        entries: &mut [PollEntry],
        timeout_ms: i64,
    ) -> IoOpOutcome<usize> {
        let mut ready_count = 0_usize;
        for (target, entry) in targets.iter().zip(entries.iter_mut()) {
            let Ok((want_r, want_w, want_e)) = decode_poll_mask(entry.events) else {
                return IoOpOutcome::Ready(Err(SysError::Einval));
            };
            let (r, w, e) = match *target {
                MemNetPollTarget::TcpListener(lid) => {
                    let Some(l) = self.listeners.get(&lid) else {
                        return IoOpOutcome::Ready(Err(SysError::Ebadf));
                    };
                    (!l.pending_accepts.is_empty(), false, false)
                }
                MemNetPollTarget::TcpStream(end_id) => {
                    let Some(end) = self.ends.get(&end_id) else {
                        return IoOpOutcome::Ready(Err(SysError::Ebadf));
                    };
                    let Some(conn) = self.conns.get(&end.conn_id) else {
                        return IoOpOutcome::Ready(Err(SysError::Ebadf));
                    };
                    let (rx, tx, self_sr, self_sw, peer_sw, peer_sr, peer_closed) = if end.is_client
                    {
                        (
                            &conn.server_to_client,
                            &conn.client_to_server,
                            conn.client_shut_read,
                            conn.client_shut_write,
                            conn.server_shut_write,
                            conn.server_shut_read,
                            conn.server_closed,
                        )
                    } else {
                        (
                            &conn.client_to_server,
                            &conn.server_to_client,
                            conn.server_shut_read,
                            conn.server_shut_write,
                            conn.client_shut_write,
                            conn.client_shut_read,
                            conn.client_closed,
                        )
                    };
                    let readable = !rx.is_empty() || peer_sw || peer_closed || self_sr;
                    let writable =
                        !self_sw && !peer_sr && !peer_closed && tx.len() < conn.max_buf_bytes;
                    let err = peer_closed;
                    (readable, writable, err)
                }
                MemNetPollTarget::UdpSocket(uid) => {
                    let Some(s) = self.udp_sockets.get(&uid) else {
                        return IoOpOutcome::Ready(Err(SysError::Ebadf));
                    };
                    (!s.inbox.is_empty(), true, false)
                }
                MemNetPollTarget::QuicStream(sid) => {
                    let Some(q) = quic else {
                        return IoOpOutcome::Ready(Err(SysError::Ebadf));
                    };
                    match q.poll_stream_state(sid) {
                        Ok(state) => state,
                        Err(err) => return IoOpOutcome::Ready(Err(err)),
                    }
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
}

impl MemoryHost {
    pub(super) fn net_tcp_listen_impl(&mut self, addr: &str) -> Result<(i64, u16), SysError> {
        let (_, _, canon) = canonical_net_target(addr)?;
        self.authorize_net(PermissionKind::NetListen, &canon)?;
        let (id, port) = self.net.tcp_listen(addr)?;
        let fd = self.alloc_fd();
        self.fds.insert(fd, MemFd::TcpListener { id });
        Ok((fd, port))
    }

    pub(super) fn net_tcp_accept_impl(
        &mut self,
        listener_fd: i64,
        timeout_ms: i64,
    ) -> IoOpOutcome<(i64, String)> {
        let Some(&MemFd::TcpListener { id }) = self.fds.get(&listener_fd) else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        match self.net.tcp_accept(id, timeout_ms) {
            IoOpOutcome::WouldBlock { timeout_ms } => IoOpOutcome::WouldBlock { timeout_ms },
            IoOpOutcome::Ready(Err(err)) => IoOpOutcome::Ready(Err(err)),
            IoOpOutcome::Ready(Ok((end_id, peer))) => {
                let fd = self.alloc_fd();
                self.fds.insert(fd, MemFd::TcpStream { end_id });
                IoOpOutcome::Ready(Ok((fd, peer)))
            }
        }
    }

    pub(super) fn net_tcp_connect_impl(&mut self, addr: &str) -> IoOpOutcome<i64> {
        let (host, _, canon) = match canonical_net_target(addr) {
            Ok(parsed) => parsed,
            Err(err) => return IoOpOutcome::Ready(Err(err)),
        };
        if let Err(err) = self.authorize_net_connect(&host, &canon) {
            return IoOpOutcome::Ready(Err(err));
        }
        match self.net.tcp_connect(addr) {
            Ok(end_id) => {
                let fd = self.alloc_fd();
                self.fds.insert(fd, MemFd::TcpStream { end_id });
                IoOpOutcome::Ready(Ok(fd))
            }
            Err(err) => IoOpOutcome::Ready(Err(err)),
        }
    }

    pub(super) fn net_udp_bind_impl(&mut self, addr: &str) -> Result<(i64, u16), SysError> {
        let (_, _, canon) = canonical_net_target(addr)?;
        self.authorize_net(PermissionKind::NetListen, &canon)?;
        let (id, port) = self.net.udp_bind(addr)?;
        let fd = self.alloc_fd();
        self.fds.insert(fd, MemFd::UdpSocket { id });
        Ok((fd, port))
    }

    pub(super) fn net_udp_sendto_impl(
        &mut self,
        fd: i64,
        addr: &str,
        data: &[u8],
    ) -> Result<usize, SysError> {
        let Some(&MemFd::UdpSocket { id }) = self.fds.get(&fd) else {
            return Err(SysError::Ebadf);
        };
        let (host, _, canon) = canonical_net_target(addr)?;
        self.authorize_net_connect(&host, &canon)?;
        self.net.udp_sendto(id, addr, data)
    }

    pub(super) fn net_udp_recvfrom_impl(
        &mut self,
        fd: i64,
        buf: &mut [u8],
        timeout_ms: i64,
    ) -> IoOpOutcome<(usize, String)> {
        let Some(&MemFd::UdpSocket { id }) = self.fds.get(&fd) else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        self.net.udp_recvfrom(id, buf, timeout_ms)
    }

    pub(super) fn net_udp_connect_impl(&mut self, fd: i64, addr: &str) -> Result<(), SysError> {
        let Some(&MemFd::UdpSocket { id }) = self.fds.get(&fd) else {
            return Err(SysError::Ebadf);
        };
        let (host, _, canon) = canonical_net_target(addr)?;
        self.authorize_net_connect(&host, &canon)?;
        self.net.udp_connect(id, addr)
    }

    pub(super) fn net_ctl_impl(
        &mut self,
        fd: i64,
        cmd: i64,
        arg0: i64,
    ) -> Result<NetCtlResult, SysError> {
        match *self.fds.get(&fd).ok_or(SysError::Ebadf)? {
            MemFd::TcpListener { id } => self.net.ctl_listener(id, cmd, arg0),
            MemFd::TcpStream { end_id } => self.net.ctl_stream(end_id, cmd, arg0),
            MemFd::UdpSocket { id } => self.net.ctl_udp(id, cmd, arg0),
            MemFd::QuicStream { end_id } => self.quic.ctl_stream(end_id, cmd, arg0),
            _ => Err(SysError::Ebadf),
        }
    }

    pub(super) fn net_poll_impl(
        &mut self,
        entries: &mut [PollEntry],
        timeout_ms: i64,
    ) -> IoOpOutcome<usize> {
        let mut targets = Vec::with_capacity(entries.len());
        for entry in entries.iter() {
            let target = match self.fds.get(&entry.fd) {
                Some(&MemFd::TcpListener { id }) => MemNetPollTarget::TcpListener(id),
                Some(&MemFd::TcpStream { end_id }) => MemNetPollTarget::TcpStream(end_id),
                Some(&MemFd::UdpSocket { id }) => MemNetPollTarget::UdpSocket(id),
                Some(&MemFd::QuicStream { end_id }) => MemNetPollTarget::QuicStream(end_id),
                _ => return IoOpOutcome::Ready(Err(SysError::Ebadf)),
            };
            targets.push(target);
        }
        self.net
            .poll_with_quic(&targets, Some(&self.quic), entries, timeout_ms)
    }

    pub(super) fn net_resolve_impl(&mut self, host: &str) -> Result<Vec<String>, SysError> {
        let norm = normalize_dns_host(host)?;
        self.authorize_net(PermissionKind::NetDns, &norm)?;
        self.net.resolve_host(&norm)
    }

    pub(super) fn net_tls_upgrade_impl(&mut self, fd: i64, server_name: &str) -> IoOpOutcome<()> {
        let Some(&MemFd::TcpStream { end_id }) = self.fds.get(&fd) else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        IoOpOutcome::Ready(self.net.tls_upgrade(end_id, server_name))
    }

    pub(super) fn net_quic_connect_impl(
        &mut self,
        addr: &str,
        sni: &str,
        alpn: &str,
    ) -> IoOpOutcome<i64> {
        let (host, _, canon) = match canonical_net_target(addr) {
            Ok(parsed) => parsed,
            Err(err) => return IoOpOutcome::Ready(Err(err)),
        };
        if let Err(err) = self.authorize_net_connect(&host, &canon) {
            return IoOpOutcome::Ready(Err(err));
        }
        match self.quic.connect(&self.net, addr, sni, alpn) {
            Ok(end_id) => {
                let fd = self.alloc_fd();
                self.fds.insert(fd, MemFd::QuicConn { end_id });
                IoOpOutcome::Ready(Ok(fd))
            }
            Err(err) => IoOpOutcome::Ready(Err(err)),
        }
    }

    pub(super) fn net_quic_listen_impl(
        &mut self,
        addr: &str,
        alpn: &str,
    ) -> Result<(i64, u16), SysError> {
        let (_, _, canon) = canonical_net_target(addr)?;
        self.authorize_net(PermissionKind::NetListen, &canon)?;
        let (id, port) = self.quic.listen(&self.net, addr, alpn)?;
        let fd = self.alloc_fd();
        self.fds.insert(fd, MemFd::QuicListener { id });
        Ok((fd, port))
    }

    pub(super) fn net_quic_accept_impl(
        &mut self,
        listener_fd: i64,
        timeout_ms: i64,
    ) -> IoOpOutcome<(i64, String)> {
        let Some(&MemFd::QuicListener { id }) = self.fds.get(&listener_fd) else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        match self.quic.accept(id, timeout_ms) {
            IoOpOutcome::WouldBlock { timeout_ms } => IoOpOutcome::WouldBlock { timeout_ms },
            IoOpOutcome::Ready(Err(err)) => IoOpOutcome::Ready(Err(err)),
            IoOpOutcome::Ready(Ok((end_id, peer))) => {
                let fd = self.alloc_fd();
                self.fds.insert(fd, MemFd::QuicConn { end_id });
                IoOpOutcome::Ready(Ok((fd, peer)))
            }
        }
    }

    pub(super) fn net_quic_open_stream_impl(
        &mut self,
        conn_fd: i64,
        is_bidi: bool,
    ) -> Result<i64, SysError> {
        let Some(&MemFd::QuicConn { end_id }) = self.fds.get(&conn_fd) else {
            return Err(SysError::Ebadf);
        };
        let stream_end_id = self.quic.open_stream(end_id, is_bidi)?;
        let fd = self.alloc_fd();
        self.fds.insert(
            fd,
            MemFd::QuicStream {
                end_id: stream_end_id,
            },
        );
        Ok(fd)
    }

    pub(super) fn net_quic_accept_stream_impl(
        &mut self,
        conn_fd: i64,
        timeout_ms: i64,
    ) -> IoOpOutcome<(i64, bool)> {
        let Some(&MemFd::QuicConn { end_id }) = self.fds.get(&conn_fd) else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        match self.quic.accept_stream(end_id, timeout_ms) {
            IoOpOutcome::WouldBlock { timeout_ms } => IoOpOutcome::WouldBlock { timeout_ms },
            IoOpOutcome::Ready(Err(err)) => IoOpOutcome::Ready(Err(err)),
            IoOpOutcome::Ready(Ok((stream_end_id, is_bidi))) => {
                let fd = self.alloc_fd();
                self.fds.insert(
                    fd,
                    MemFd::QuicStream {
                        end_id: stream_end_id,
                    },
                );
                IoOpOutcome::Ready(Ok((fd, is_bidi)))
            }
        }
    }

    pub(super) fn net_quic_send_datagram_impl(
        &mut self,
        conn_fd: i64,
        data: &[u8],
    ) -> Result<usize, SysError> {
        let Some(&MemFd::QuicConn { end_id }) = self.fds.get(&conn_fd) else {
            return Err(SysError::Ebadf);
        };
        self.quic.send_datagram(end_id, data)
    }

    pub(super) fn net_quic_recv_datagram_impl(
        &mut self,
        conn_fd: i64,
        buf: &mut [u8],
        timeout_ms: i64,
    ) -> IoOpOutcome<usize> {
        let Some(&MemFd::QuicConn { end_id }) = self.fds.get(&conn_fd) else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        self.quic.recv_datagram(end_id, buf, timeout_ms)
    }

    pub(super) fn net_quic_ctl_impl(
        &mut self,
        fd: i64,
        cmd: i64,
        arg0: i64,
    ) -> Result<QuicCtlResult, SysError> {
        match *self.fds.get(&fd).ok_or(SysError::Ebadf)? {
            MemFd::QuicListener { id } => self.quic.ctl_listener(id, cmd, arg0),
            MemFd::QuicConn { end_id } => self.quic.ctl_conn(end_id, cmd, arg0),
            _ => Err(SysError::Ebadf),
        }
    }
}
