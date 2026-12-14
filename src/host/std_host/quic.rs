#[cfg(feature = "quic")]
use std::time::Instant;

use super::fds::StdFd;
use super::net::{format_socket_addr, map_net_io_error, resolve_socket_addrs};
use super::{PermissionKind, StdHost};
use crate::host::{IoOpOutcome, SysError};
use crate::net::{
    NET_CTL_SET_NONBLOCK, NET_CTL_SET_READ_TIMEOUT, NET_CTL_SET_WRITE_TIMEOUT, NET_CTL_SHUTDOWN,
    NetCtlResult, NetShutdown, QUIC_CTL_ALPN, QUIC_CTL_CLOSE, QUIC_CTL_LOCAL_ADDR,
    QUIC_CTL_MAX_DATAGRAM_SIZE, QUIC_CTL_PEER_ADDR, QUIC_CTL_SET_NONBLOCK,
    QUIC_CTL_SET_READ_TIMEOUT, QUIC_CTL_SET_WRITE_TIMEOUT, QuicCtlResult, canonical_net_target,
    parse_alpn_list,
};

#[cfg(feature = "quic")]
fn map_quic_error(err: btvm_quic::QuicError) -> SysError {
    match err {
        btvm_quic::QuicError::Tls(_) | btvm_quic::QuicError::InvalidCertificate(_) => {
            SysError::Etls
        }
        btvm_quic::QuicError::ConnRefused => SysError::Econnrefused,
        btvm_quic::QuicError::ConnReset(_) => SysError::Econnreset,
        btvm_quic::QuicError::TimedOut => SysError::Etimedout,
        btvm_quic::QuicError::WouldBlock => SysError::Eagain,
        btvm_quic::QuicError::InvalidInput(_) => SysError::Einval,
        btvm_quic::QuicError::Io(e) => map_net_io_error(e),
    }
}

impl StdHost {
    #[cfg(feature = "quic")]
    pub(super) fn drive_quic(&mut self) -> bool {
        self.quic.drive(Instant::now()) | self.quic.take_progress()
    }

    #[cfg(not(feature = "quic"))]
    pub(super) fn drive_quic(&mut self) -> bool {
        false
    }

    #[cfg(feature = "quic")]
    pub(super) fn has_quic_active(&self) -> bool {
        self.quic.has_active_work() || !self.pending_quic_connects.is_empty()
    }

    #[cfg(not(feature = "quic"))]
    pub(super) fn has_quic_active(&self) -> bool {
        false
    }

    #[cfg(feature = "quic")]
    pub(super) fn cancel_quic_controller(&mut self, controller_idx: usize) {
        if let Some((_, cid)) = self.pending_quic_connects.remove(&controller_idx) {
            self.quic.close_conn(cid, 0, Instant::now());
        }
    }

    #[cfg(not(feature = "quic"))]
    pub(super) fn cancel_quic_controller(&mut self, _controller_idx: usize) {}

    pub(super) fn quic_close_listener(&mut self, id: usize) {
        #[cfg(feature = "quic")]
        {
            self.quic.close_listener(id);
            self.net.mark_progress();
        }
        #[cfg(not(feature = "quic"))]
        let _ = id;
    }

    pub(super) fn quic_close_conn(&mut self, id: usize, code: i64) {
        #[cfg(feature = "quic")]
        {
            self.quic.close_conn(id, code, Instant::now());
            self.net.mark_progress();
        }
        #[cfg(not(feature = "quic"))]
        let _ = (id, code);
    }

    pub(super) fn quic_close_stream(&mut self, id: usize) {
        #[cfg(feature = "quic")]
        {
            self.quic.close_stream(id, Instant::now());
            self.net.mark_progress();
        }
        #[cfg(not(feature = "quic"))]
        let _ = id;
    }

    pub(super) fn quic_stream_read(
        &mut self,
        stream_id: usize,
        buf: &mut [u8],
        nonblocking: bool,
        read_timeout_ms: Option<i64>,
    ) -> IoOpOutcome<usize> {
        #[cfg(feature = "quic")]
        match self.quic.stream_read(stream_id, buf, Instant::now()) {
            btvm_quic::QuicPoll::Ready(Ok(n)) => {
                if n > 0 {
                    self.net.mark_progress();
                }
                IoOpOutcome::Ready(Ok(n))
            }
            btvm_quic::QuicPoll::Ready(Err(err)) => IoOpOutcome::Ready(Err(map_quic_error(err))),
            btvm_quic::QuicPoll::Pending => {
                if nonblocking {
                    IoOpOutcome::Ready(Err(SysError::Eagain))
                } else {
                    IoOpOutcome::WouldBlock {
                        timeout_ms: read_timeout_ms,
                    }
                }
            }
        }
        #[cfg(not(feature = "quic"))]
        {
            let _ = (stream_id, buf, nonblocking, read_timeout_ms);
            IoOpOutcome::Ready(Err(SysError::Enosys))
        }
    }

    pub(super) fn quic_stream_write(
        &mut self,
        stream_id: usize,
        buf: &[u8],
        nonblocking: bool,
        write_timeout_ms: Option<i64>,
    ) -> IoOpOutcome<usize> {
        #[cfg(feature = "quic")]
        match self.quic.stream_write(stream_id, buf, Instant::now()) {
            btvm_quic::QuicPoll::Ready(Ok(n)) => {
                if n > 0 {
                    self.net.mark_progress();
                }
                IoOpOutcome::Ready(Ok(n))
            }
            btvm_quic::QuicPoll::Ready(Err(err)) => IoOpOutcome::Ready(Err(map_quic_error(err))),
            btvm_quic::QuicPoll::Pending => {
                if nonblocking {
                    IoOpOutcome::Ready(Err(SysError::Eagain))
                } else {
                    IoOpOutcome::WouldBlock {
                        timeout_ms: write_timeout_ms,
                    }
                }
            }
        }
        #[cfg(not(feature = "quic"))]
        {
            let _ = (stream_id, buf, nonblocking, write_timeout_ms);
            IoOpOutcome::Ready(Err(SysError::Enosys))
        }
    }

    pub(super) fn quic_stream_poll_state(
        &mut self,
        id: usize,
    ) -> Result<(bool, bool, bool), SysError> {
        #[cfg(feature = "quic")]
        {
            self.quic
                .stream_poll_state(id, Instant::now())
                .map_err(map_quic_error)
        }
        #[cfg(not(feature = "quic"))]
        {
            let _ = id;
            Err(SysError::Enosys)
        }
    }

    pub(super) fn ctl_quic_stream_impl(
        &mut self,
        fd: i64,
        cmd: i64,
        arg0: i64,
    ) -> Result<NetCtlResult, SysError> {
        let stream_id = match self.fds.get_mut(&fd).ok_or(SysError::Ebadf)? {
            StdFd::QuicStream {
                id,
                nonblocking,
                read_timeout_ms,
                write_timeout_ms,
            } => match cmd {
                NET_CTL_SHUTDOWN => {
                    let how = NetShutdown::from_word(arg0)?;
                    #[cfg(feature = "quic")]
                    {
                        let now = Instant::now();
                        match how {
                            NetShutdown::Read => {
                                self.quic.stream_stop(*id, now).map_err(map_quic_error)?
                            }
                            NetShutdown::Write => {
                                self.quic.stream_finish(*id, now).map_err(map_quic_error)?
                            }
                            NetShutdown::Both => {
                                self.quic.stream_stop(*id, now).map_err(map_quic_error)?;
                                self.quic.stream_finish(*id, now).map_err(map_quic_error)?;
                            }
                        }
                        self.net.mark_progress();
                        return Ok(NetCtlResult::Unit);
                    }
                    #[cfg(not(feature = "quic"))]
                    {
                        let _ = (how, id);
                        return Err(SysError::Enosys);
                    }
                }
                NET_CTL_SET_NONBLOCK => {
                    *nonblocking = arg0 != 0;
                    return Ok(NetCtlResult::Unit);
                }
                NET_CTL_SET_READ_TIMEOUT => {
                    *read_timeout_ms = (arg0 > 0).then_some(arg0);
                    return Ok(NetCtlResult::Unit);
                }
                NET_CTL_SET_WRITE_TIMEOUT => {
                    *write_timeout_ms = (arg0 > 0).then_some(arg0);
                    return Ok(NetCtlResult::Unit);
                }
                _ => return Err(SysError::Einval),
            },
            _ => return Err(SysError::Ebadf),
        };
        #[allow(unreachable_code)]
        let _ = stream_id;
    }

    pub(super) fn net_quic_connect_impl(
        &mut self,
        controller_idx: usize,
        addr: &str,
        sni: &str,
        alpn: &str,
        timeout_ms: i64,
    ) -> IoOpOutcome<i64> {
        #[cfg(feature = "quic")]
        {
            let (host, _, canon) = match canonical_net_target(addr) {
                Ok(parsed) => parsed,
                Err(err) => return IoOpOutcome::Ready(Err(err)),
            };
            if let Err(err) = self.authorize_net_connect(&host, &canon) {
                return IoOpOutcome::Ready(Err(err));
            }
            let eff_sni = if sni.is_empty() { host.as_str() } else { sni };
            let alpns = match parse_alpn_list(alpn) {
                Ok(list) => list,
                Err(err) => return IoOpOutcome::Ready(Err(err)),
            };
            let key = format!("{addr}\0{eff_sni}\0{alpn}");
            let now = Instant::now();
            if let Some((existing_key, old_cid)) = self.pending_quic_connects.get(&controller_idx)
                && *existing_key != key
            {
                let old = *old_cid;
                self.pending_quic_connects.remove(&controller_idx);
                self.quic.close_conn(old, 0, now);
            }
            let cid = if let Some((_, cid)) = self.pending_quic_connects.get(&controller_idx) {
                *cid
            } else {
                let addrs = match resolve_socket_addrs(addr) {
                    Ok(a) => a,
                    Err(err) => return IoOpOutcome::Ready(Err(err)),
                };
                let cid = match self.quic.start_client_connect(
                    &self.quic_config,
                    addrs[0],
                    eff_sni,
                    alpns,
                    now,
                ) {
                    Ok(cid) => cid,
                    Err(err) => return IoOpOutcome::Ready(Err(map_quic_error(err))),
                };
                self.pending_quic_connects
                    .insert(controller_idx, (key, cid));
                cid
            };
            match self.quic.poll_client_connect(cid, now) {
                btvm_quic::QuicPoll::Ready(Ok(())) => {
                    self.pending_quic_connects.remove(&controller_idx);
                    let fd = self.alloc_fd();
                    self.fds.insert(
                        fd,
                        StdFd::QuicConn {
                            id: cid,
                            nonblocking: false,
                            read_timeout_ms: None,
                            write_timeout_ms: None,
                        },
                    );
                    self.net.mark_progress();
                    IoOpOutcome::Ready(Ok(fd))
                }
                btvm_quic::QuicPoll::Ready(Err(err)) => {
                    self.pending_quic_connects.remove(&controller_idx);
                    self.quic.close_conn(cid, 0, now);
                    IoOpOutcome::Ready(Err(map_quic_error(err)))
                }
                btvm_quic::QuicPoll::Pending => {
                    if timeout_ms == 0 {
                        self.pending_quic_connects.remove(&controller_idx);
                        self.quic.close_conn(cid, 0, now);
                        IoOpOutcome::Ready(Err(SysError::Eagain))
                    } else {
                        IoOpOutcome::WouldBlock {
                            timeout_ms: (timeout_ms > 0).then_some(timeout_ms),
                        }
                    }
                }
            }
        }
        #[cfg(not(feature = "quic"))]
        {
            let _ = (controller_idx, addr, sni, alpn, timeout_ms);
            IoOpOutcome::Ready(Err(SysError::Enosys))
        }
    }

    pub(super) fn net_quic_listen_impl(
        &mut self,
        addr: &str,
        cert_der: &[u8],
        key_der: &[u8],
        alpn: &str,
    ) -> Result<(i64, u16), SysError> {
        #[cfg(feature = "quic")]
        {
            let (_, _, canon) = canonical_net_target(addr)?;
            self.authorize_net(PermissionKind::NetListen, &canon)?;
            let alpns = parse_alpn_list(alpn)?;
            let addrs = resolve_socket_addrs(addr)?;
            let (id, port) = self
                .quic
                .bind_server(addrs[0], cert_der, key_der, alpns)
                .map_err(map_quic_error)?;
            let fd = self.alloc_fd();
            self.fds.insert(
                fd,
                StdFd::QuicListener {
                    id,
                    nonblocking: false,
                    read_timeout_ms: None,
                },
            );
            Ok((fd, port))
        }
        #[cfg(not(feature = "quic"))]
        {
            let _ = (addr, cert_der, key_der, alpn);
            Err(SysError::Enosys)
        }
    }

    pub(super) fn net_quic_accept_impl(
        &mut self,
        listener_fd: i64,
        timeout_ms: i64,
    ) -> IoOpOutcome<(i64, String)> {
        #[cfg(feature = "quic")]
        {
            let Some(&StdFd::QuicListener {
                id,
                nonblocking,
                read_timeout_ms,
            }) = self.fds.get(&listener_fd)
            else {
                return IoOpOutcome::Ready(Err(SysError::Ebadf));
            };
            match self.quic.accept_conn(id, Instant::now()) {
                btvm_quic::QuicPoll::Ready(Ok((cid, peer))) => {
                    let fd = self.alloc_fd();
                    self.fds.insert(
                        fd,
                        StdFd::QuicConn {
                            id: cid,
                            nonblocking: false,
                            read_timeout_ms: None,
                            write_timeout_ms: None,
                        },
                    );
                    self.net.mark_progress();
                    IoOpOutcome::Ready(Ok((fd, format_socket_addr(peer))))
                }
                btvm_quic::QuicPoll::Ready(Err(err)) => {
                    IoOpOutcome::Ready(Err(map_quic_error(err)))
                }
                btvm_quic::QuicPoll::Pending => {
                    if nonblocking || timeout_ms == 0 {
                        IoOpOutcome::Ready(Err(SysError::Eagain))
                    } else {
                        let eff_timeout = if timeout_ms > 0 {
                            Some(timeout_ms)
                        } else {
                            read_timeout_ms
                        };
                        IoOpOutcome::WouldBlock {
                            timeout_ms: eff_timeout,
                        }
                    }
                }
            }
        }
        #[cfg(not(feature = "quic"))]
        {
            let _ = (listener_fd, timeout_ms);
            IoOpOutcome::Ready(Err(SysError::Enosys))
        }
    }

    pub(super) fn net_quic_open_stream_impl(
        &mut self,
        conn_fd: i64,
        is_bidi: bool,
    ) -> Result<i64, SysError> {
        #[cfg(feature = "quic")]
        {
            let Some(&StdFd::QuicConn { id, .. }) = self.fds.get(&conn_fd) else {
                return Err(SysError::Ebadf);
            };
            let sid = self
                .quic
                .open_stream(id, is_bidi, Instant::now())
                .map_err(map_quic_error)?;
            let fd = self.alloc_fd();
            self.fds.insert(
                fd,
                StdFd::QuicStream {
                    id: sid,
                    nonblocking: false,
                    read_timeout_ms: None,
                    write_timeout_ms: None,
                },
            );
            self.net.mark_progress();
            Ok(fd)
        }
        #[cfg(not(feature = "quic"))]
        {
            let _ = (conn_fd, is_bidi);
            Err(SysError::Enosys)
        }
    }

    pub(super) fn net_quic_accept_stream_impl(
        &mut self,
        conn_fd: i64,
        timeout_ms: i64,
    ) -> IoOpOutcome<(i64, bool)> {
        #[cfg(feature = "quic")]
        {
            let Some(&StdFd::QuicConn {
                id,
                nonblocking,
                read_timeout_ms,
                ..
            }) = self.fds.get(&conn_fd)
            else {
                return IoOpOutcome::Ready(Err(SysError::Ebadf));
            };
            match self.quic.accept_stream(id, Instant::now()) {
                btvm_quic::QuicPoll::Ready(Ok((sid, is_bidi))) => {
                    let fd = self.alloc_fd();
                    self.fds.insert(
                        fd,
                        StdFd::QuicStream {
                            id: sid,
                            nonblocking: false,
                            read_timeout_ms: None,
                            write_timeout_ms: None,
                        },
                    );
                    self.net.mark_progress();
                    IoOpOutcome::Ready(Ok((fd, is_bidi)))
                }
                btvm_quic::QuicPoll::Ready(Err(err)) => {
                    IoOpOutcome::Ready(Err(map_quic_error(err)))
                }
                btvm_quic::QuicPoll::Pending => {
                    if nonblocking || timeout_ms == 0 {
                        IoOpOutcome::Ready(Err(SysError::Eagain))
                    } else {
                        let eff_timeout = if timeout_ms > 0 {
                            Some(timeout_ms)
                        } else {
                            read_timeout_ms
                        };
                        IoOpOutcome::WouldBlock {
                            timeout_ms: eff_timeout,
                        }
                    }
                }
            }
        }
        #[cfg(not(feature = "quic"))]
        {
            let _ = (conn_fd, timeout_ms);
            IoOpOutcome::Ready(Err(SysError::Enosys))
        }
    }

    pub(super) fn net_quic_send_datagram_impl(
        &mut self,
        conn_fd: i64,
        data: &[u8],
    ) -> Result<usize, SysError> {
        #[cfg(feature = "quic")]
        {
            let Some(&StdFd::QuicConn { id, .. }) = self.fds.get(&conn_fd) else {
                return Err(SysError::Ebadf);
            };
            let n = self
                .quic
                .send_datagram(id, data, Instant::now())
                .map_err(map_quic_error)?;
            self.net.mark_progress();
            Ok(n)
        }
        #[cfg(not(feature = "quic"))]
        {
            let _ = (conn_fd, data);
            Err(SysError::Enosys)
        }
    }

    pub(super) fn net_quic_recv_datagram_impl(
        &mut self,
        conn_fd: i64,
        buf: &mut [u8],
        timeout_ms: i64,
    ) -> IoOpOutcome<usize> {
        #[cfg(feature = "quic")]
        {
            let Some(&StdFd::QuicConn {
                id,
                nonblocking,
                read_timeout_ms,
                ..
            }) = self.fds.get(&conn_fd)
            else {
                return IoOpOutcome::Ready(Err(SysError::Ebadf));
            };
            match self.quic.recv_datagram(id, buf, Instant::now()) {
                btvm_quic::QuicPoll::Ready(Ok(n)) => {
                    self.net.mark_progress();
                    IoOpOutcome::Ready(Ok(n))
                }
                btvm_quic::QuicPoll::Ready(Err(err)) => {
                    IoOpOutcome::Ready(Err(map_quic_error(err)))
                }
                btvm_quic::QuicPoll::Pending => {
                    if nonblocking || timeout_ms == 0 {
                        IoOpOutcome::Ready(Err(SysError::Eagain))
                    } else {
                        let eff_timeout = if timeout_ms > 0 {
                            Some(timeout_ms)
                        } else {
                            read_timeout_ms
                        };
                        IoOpOutcome::WouldBlock {
                            timeout_ms: eff_timeout,
                        }
                    }
                }
            }
        }
        #[cfg(not(feature = "quic"))]
        {
            let _ = (conn_fd, buf, timeout_ms);
            IoOpOutcome::Ready(Err(SysError::Enosys))
        }
    }

    pub(super) fn net_quic_ctl_impl(
        &mut self,
        fd: i64,
        cmd: i64,
        arg0: i64,
    ) -> Result<QuicCtlResult, SysError> {
        #[cfg(feature = "quic")]
        {
            let now = Instant::now();
            match self.fds.get_mut(&fd).ok_or(SysError::Ebadf)? {
                StdFd::QuicListener {
                    id,
                    nonblocking,
                    read_timeout_ms,
                } => match cmd {
                    QUIC_CTL_LOCAL_ADDR => {
                        let sa = self.quic.listener_local_addr(*id).map_err(map_quic_error)?;
                        Ok(QuicCtlResult::Text(format_socket_addr(sa)))
                    }
                    QUIC_CTL_SET_NONBLOCK => {
                        *nonblocking = arg0 != 0;
                        Ok(QuicCtlResult::Unit)
                    }
                    QUIC_CTL_SET_READ_TIMEOUT => {
                        *read_timeout_ms = (arg0 > 0).then_some(arg0);
                        Ok(QuicCtlResult::Unit)
                    }
                    _ => Err(SysError::Einval),
                },
                StdFd::QuicConn {
                    id,
                    nonblocking,
                    read_timeout_ms,
                    write_timeout_ms,
                } => match cmd {
                    QUIC_CTL_CLOSE => {
                        self.quic.close_conn(*id, arg0, now);
                        self.net.mark_progress();
                        Ok(QuicCtlResult::Unit)
                    }
                    QUIC_CTL_LOCAL_ADDR => {
                        let sa = self.quic.conn_local_addr(*id).map_err(map_quic_error)?;
                        Ok(QuicCtlResult::Text(format_socket_addr(sa)))
                    }
                    QUIC_CTL_PEER_ADDR => {
                        let sa = self.quic.conn_peer_addr(*id).map_err(map_quic_error)?;
                        Ok(QuicCtlResult::Text(format_socket_addr(sa)))
                    }
                    QUIC_CTL_ALPN => {
                        let alpn = self.quic.conn_alpn(*id).map_err(map_quic_error)?;
                        Ok(QuicCtlResult::Text(alpn))
                    }
                    QUIC_CTL_SET_NONBLOCK => {
                        *nonblocking = arg0 != 0;
                        Ok(QuicCtlResult::Unit)
                    }
                    QUIC_CTL_SET_READ_TIMEOUT => {
                        *read_timeout_ms = (arg0 > 0).then_some(arg0);
                        Ok(QuicCtlResult::Unit)
                    }
                    QUIC_CTL_SET_WRITE_TIMEOUT => {
                        *write_timeout_ms = (arg0 > 0).then_some(arg0);
                        Ok(QuicCtlResult::Unit)
                    }
                    QUIC_CTL_MAX_DATAGRAM_SIZE => {
                        let max = self
                            .quic
                            .max_datagram_size(*id, now)
                            .map_err(map_quic_error)?;
                        Ok(QuicCtlResult::Value(max as i64))
                    }
                    _ => Err(SysError::Einval),
                },
                _ => Err(SysError::Ebadf),
            }
        }
        #[cfg(not(feature = "quic"))]
        {
            let _ = (fd, cmd, arg0);
            Err(SysError::Enosys)
        }
    }
}
