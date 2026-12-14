use std::collections::{BTreeMap, VecDeque};

use crate::host::{IoOpOutcome, SysError};
use crate::net::{
    NET_CTL_SET_NONBLOCK, NET_CTL_SET_READ_TIMEOUT, NET_CTL_SET_WRITE_TIMEOUT, NET_CTL_SHUTDOWN,
    NetCtlResult, NetShutdown, QUIC_CTL_ALPN, QUIC_CTL_CLOSE, QUIC_CTL_LOCAL_ADDR,
    QUIC_CTL_MAX_DATAGRAM_SIZE, QUIC_CTL_PEER_ADDR, QUIC_CTL_SET_NONBLOCK,
    QUIC_CTL_SET_READ_TIMEOUT, QUIC_CTL_SET_WRITE_TIMEOUT, QuicCtlResult, canonical_net_target,
    format_host_port, parse_alpn_list,
};

use super::net::{EPHEMERAL_PORT_START, MemoryNet};

const DEFAULT_QUIC_BUF_BYTES: usize = 256 * 1024;
const MEM_QUIC_MAX_DATAGRAM_SIZE: usize = 1200;

#[derive(Clone, Debug)]
struct MemQuicListener {
    host: String,
    port: u16,
    alpns: Vec<Vec<u8>>,
    nonblocking: bool,
    read_timeout_ms: Option<i64>,
    pending_accepts: VecDeque<usize>,
}

#[derive(Clone, Debug)]
struct MemQuicConn {
    alpn: String,
    client_to_server_dgrams: VecDeque<Vec<u8>>,
    server_to_client_dgrams: VecDeque<Vec<u8>>,
    pending_client_streams: VecDeque<(usize, bool)>,
    pending_server_streams: VecDeque<(usize, bool)>,
    client_closed: bool,
    server_closed: bool,
    close_code: Option<i64>,
}

#[derive(Clone, Debug)]
struct MemQuicEnd {
    conn_id: usize,
    is_client: bool,
    local_addr: String,
    peer_addr: String,
    nonblocking: bool,
    read_timeout_ms: Option<i64>,
    write_timeout_ms: Option<i64>,
}

#[derive(Clone, Debug)]
struct MemQuicStreamConn {
    a_to_b: VecDeque<u8>,
    b_to_a: VecDeque<u8>,
    a_shut_read: bool,
    a_shut_write: bool,
    b_shut_read: bool,
    b_shut_write: bool,
    a_closed: bool,
    b_closed: bool,
    max_buf_bytes: usize,
}

#[derive(Clone, Debug)]
pub(super) struct MemQuicStreamEnd {
    pub stream_conn_id: usize,
    pub is_initiator: bool,
    pub can_read: bool,
    pub can_write: bool,
    pub nonblocking: bool,
    pub read_timeout_ms: Option<i64>,
    pub write_timeout_ms: Option<i64>,
}

#[derive(Clone, Debug)]
pub(super) struct MemoryQuic {
    listeners: BTreeMap<usize, MemQuicListener>,
    conns: BTreeMap<usize, MemQuicConn>,
    ends: BTreeMap<usize, MemQuicEnd>,
    stream_conns: BTreeMap<usize, MemQuicStreamConn>,
    stream_ends: BTreeMap<usize, MemQuicStreamEnd>,
    next_id: usize,
    next_ephemeral_port: u16,
    progress: bool,
}

impl Default for MemoryQuic {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryQuic {
    pub fn new() -> Self {
        Self {
            listeners: BTreeMap::new(),
            conns: BTreeMap::new(),
            ends: BTreeMap::new(),
            stream_conns: BTreeMap::new(),
            stream_ends: BTreeMap::new(),
            next_id: 1,
            next_ephemeral_port: EPHEMERAL_PORT_START + 4096,
            progress: false,
        }
    }

    fn alloc_id(&mut self) -> usize {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn take_progress(&mut self) -> bool {
        let p = self.progress;
        self.progress = false;
        p
    }

    fn alloc_ephemeral_port(&mut self, bind_host: &str) -> Result<u16, SysError> {
        for _ in 0..16_384 {
            let port = self.next_ephemeral_port;
            self.next_ephemeral_port = if self.next_ephemeral_port == u16::MAX {
                EPHEMERAL_PORT_START
            } else {
                self.next_ephemeral_port + 1
            };
            let used = self
                .listeners
                .values()
                .any(|l| l.port == port && MemoryNet::hosts_conflict_pub(&l.host, bind_host));
            if !used {
                return Ok(port);
            }
        }
        Err(SysError::Eaddrinuse)
    }

    pub fn listen(
        &mut self,
        net: &MemoryNet,
        addr: &str,
        alpn: &str,
    ) -> Result<(usize, u16), SysError> {
        let (host, req_port, _) = canonical_net_target(addr)?;
        let bind_ip = net.resolve_bind_ip_pub(&host)?;
        let alpns = parse_alpn_list(alpn)?;
        let port = if req_port == 0 {
            self.alloc_ephemeral_port(&bind_ip)?
        } else {
            if self
                .listeners
                .values()
                .any(|l| l.port == req_port && MemoryNet::hosts_conflict_pub(&l.host, &bind_ip))
            {
                return Err(SysError::Eaddrinuse);
            }
            req_port
        };
        let id = self.alloc_id();
        self.listeners.insert(
            id,
            MemQuicListener {
                host: bind_ip,
                port,
                alpns,
                nonblocking: false,
                read_timeout_ms: None,
                pending_accepts: VecDeque::new(),
            },
        );
        self.progress = true;
        Ok((id, port))
    }

    pub fn accept(&mut self, listener_id: usize, timeout_ms: i64) -> IoOpOutcome<(usize, String)> {
        let Some(listener) = self.listeners.get_mut(&listener_id) else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        if let Some(server_end_id) = listener.pending_accepts.pop_front() {
            let peer = self
                .ends
                .get(&server_end_id)
                .map(|e| e.peer_addr.clone())
                .unwrap_or_default();
            self.progress = true;
            return IoOpOutcome::Ready(Ok((server_end_id, peer)));
        }
        if listener.nonblocking || timeout_ms == 0 {
            return IoOpOutcome::Ready(Err(SysError::Eagain));
        }
        let eff_timeout = if timeout_ms > 0 {
            Some(timeout_ms)
        } else {
            listener.read_timeout_ms
        };
        IoOpOutcome::WouldBlock {
            timeout_ms: eff_timeout,
        }
    }

    pub fn connect(
        &mut self,
        net: &MemoryNet,
        addr: &str,
        sni: &str,
        alpn: &str,
    ) -> Result<usize, SysError> {
        let (host, port, _) = canonical_net_target(addr)?;
        let client_alpns = parse_alpn_list(alpn)?;
        let candidates = net.resolve_host(&host).map_err(|e| match e {
            SysError::Enoent => SysError::Econnrefused,
            other => other,
        })?;
        let mut matched_listener = None;
        for ip in candidates {
            if let Some((&lid, listener)) = self
                .listeners
                .iter()
                .find(|(_, l)| l.port == port && MemoryNet::host_accepts_target_pub(&l.host, &ip))
            {
                matched_listener = Some((lid, ip, listener.alpns.clone()));
                break;
            }
        }
        let Some((listener_id, target_ip, server_alpns)) = matched_listener else {
            return Err(SysError::Econnrefused);
        };

        let check_sni = if sni.is_empty() { host.as_str() } else { sni };
        if net.is_tls_sni_rejected(check_sni) {
            return Err(SysError::Etls);
        }

        let negotiated_alpn = if !server_alpns.is_empty() && !client_alpns.is_empty() {
            let Some(found) = client_alpns.iter().find(|c| server_alpns.contains(c)) else {
                return Err(SysError::Etls);
            };
            String::from_utf8_lossy(found).into_owned()
        } else {
            String::new()
        };

        let client_port = self.alloc_ephemeral_port(&target_ip)?;
        let client_addr = format_host_port(&target_ip, client_port);
        let server_addr = format_host_port(&target_ip, port);

        let conn_id = self.alloc_id();
        let client_end_id = self.alloc_id();
        let server_end_id = self.alloc_id();

        self.conns.insert(
            conn_id,
            MemQuicConn {
                alpn: negotiated_alpn,
                client_to_server_dgrams: VecDeque::new(),
                server_to_client_dgrams: VecDeque::new(),
                pending_client_streams: VecDeque::new(),
                pending_server_streams: VecDeque::new(),
                client_closed: false,
                server_closed: false,
                close_code: None,
            },
        );
        self.ends.insert(
            client_end_id,
            MemQuicEnd {
                conn_id,
                is_client: true,
                local_addr: client_addr.clone(),
                peer_addr: server_addr.clone(),
                nonblocking: false,
                read_timeout_ms: None,
                write_timeout_ms: None,
            },
        );
        self.ends.insert(
            server_end_id,
            MemQuicEnd {
                conn_id,
                is_client: false,
                local_addr: server_addr,
                peer_addr: client_addr,
                nonblocking: false,
                read_timeout_ms: None,
                write_timeout_ms: None,
            },
        );
        if let Some(listener) = self.listeners.get_mut(&listener_id) {
            listener.pending_accepts.push_back(server_end_id);
        }
        self.progress = true;
        Ok(client_end_id)
    }

    pub fn open_stream(&mut self, end_id: usize, is_bidi: bool) -> Result<usize, SysError> {
        let end = self.ends.get(&end_id).cloned().ok_or(SysError::Ebadf)?;
        let conn = self.conns.get(&end.conn_id).ok_or(SysError::Ebadf)?;
        if conn.client_closed || conn.server_closed {
            return Err(SysError::Econnreset);
        }
        let stream_conn_id = self.alloc_id();
        let initiator_end_id = self.alloc_id();
        let peer_end_id = self.alloc_id();

        self.stream_conns.insert(
            stream_conn_id,
            MemQuicStreamConn {
                a_to_b: VecDeque::new(),
                b_to_a: VecDeque::new(),
                a_shut_read: !is_bidi,
                a_shut_write: false,
                b_shut_read: false,
                b_shut_write: !is_bidi,
                a_closed: false,
                b_closed: false,
                max_buf_bytes: DEFAULT_QUIC_BUF_BYTES,
            },
        );
        self.stream_ends.insert(
            initiator_end_id,
            MemQuicStreamEnd {
                stream_conn_id,
                is_initiator: true,
                can_read: is_bidi,
                can_write: true,
                nonblocking: false,
                read_timeout_ms: None,
                write_timeout_ms: None,
            },
        );
        self.stream_ends.insert(
            peer_end_id,
            MemQuicStreamEnd {
                stream_conn_id,
                is_initiator: false,
                can_read: true,
                can_write: is_bidi,
                nonblocking: false,
                read_timeout_ms: None,
                write_timeout_ms: None,
            },
        );
        if let Some(conn) = self.conns.get_mut(&end.conn_id) {
            if end.is_client {
                conn.pending_server_streams
                    .push_back((peer_end_id, is_bidi));
            } else {
                conn.pending_client_streams
                    .push_back((peer_end_id, is_bidi));
            }
        }
        self.progress = true;
        Ok(initiator_end_id)
    }

    pub fn accept_stream(&mut self, end_id: usize, timeout_ms: i64) -> IoOpOutcome<(usize, bool)> {
        let Some(end) = self.ends.get(&end_id).cloned() else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        let Some(conn) = self.conns.get_mut(&end.conn_id) else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        let queue = if end.is_client {
            &mut conn.pending_client_streams
        } else {
            &mut conn.pending_server_streams
        };
        if let Some(item) = queue.pop_front() {
            self.progress = true;
            return IoOpOutcome::Ready(Ok(item));
        }
        let peer_closed = if end.is_client {
            conn.server_closed
        } else {
            conn.client_closed
        };
        if peer_closed {
            return IoOpOutcome::Ready(Err(SysError::Econnreset));
        }
        if end.nonblocking || timeout_ms == 0 {
            return IoOpOutcome::Ready(Err(SysError::Eagain));
        }
        let eff_timeout = if timeout_ms > 0 {
            Some(timeout_ms)
        } else {
            end.read_timeout_ms
        };
        IoOpOutcome::WouldBlock {
            timeout_ms: eff_timeout,
        }
    }

    pub fn stream_read(&mut self, stream_end_id: usize, buf: &mut [u8]) -> IoOpOutcome<usize> {
        let Some(end) = self.stream_ends.get(&stream_end_id).cloned() else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        if !end.can_read {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        }
        let Some(conn) = self.stream_conns.get_mut(&end.stream_conn_id) else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        let (rx, self_shut_read, peer_shut_write, peer_closed) = if end.is_initiator {
            (
                &mut conn.b_to_a,
                conn.a_shut_read,
                conn.b_shut_write,
                conn.b_closed,
            )
        } else {
            (
                &mut conn.a_to_b,
                conn.b_shut_read,
                conn.a_shut_write,
                conn.a_closed,
            )
        };
        if self_shut_read || buf.is_empty() {
            return IoOpOutcome::Ready(Ok(0));
        }
        if !rx.is_empty() {
            let n = rx.len().min(buf.len());
            for slot in &mut buf[..n] {
                *slot = rx.pop_front().unwrap();
            }
            self.progress = true;
            return IoOpOutcome::Ready(Ok(n));
        }
        if peer_shut_write || peer_closed {
            return IoOpOutcome::Ready(Ok(0));
        }
        if end.nonblocking {
            return IoOpOutcome::Ready(Err(SysError::Eagain));
        }
        IoOpOutcome::WouldBlock {
            timeout_ms: end.read_timeout_ms,
        }
    }

    pub fn stream_write(&mut self, stream_end_id: usize, buf: &[u8]) -> IoOpOutcome<usize> {
        let Some(end) = self.stream_ends.get(&stream_end_id).cloned() else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        if !end.can_write {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        }
        let Some(conn) = self.stream_conns.get_mut(&end.stream_conn_id) else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        let (tx, self_shut_write, peer_shut_read, peer_closed) = if end.is_initiator {
            (
                &mut conn.a_to_b,
                conn.a_shut_write,
                conn.b_shut_read,
                conn.b_closed,
            )
        } else {
            (
                &mut conn.b_to_a,
                conn.b_shut_write,
                conn.a_shut_read,
                conn.a_closed,
            )
        };
        if self_shut_write || peer_shut_read || peer_closed {
            return IoOpOutcome::Ready(Err(SysError::Econnreset));
        }
        if buf.is_empty() {
            return IoOpOutcome::Ready(Ok(0));
        }
        let avail = conn.max_buf_bytes.saturating_sub(tx.len());
        if avail == 0 {
            if end.nonblocking {
                return IoOpOutcome::Ready(Err(SysError::Eagain));
            }
            return IoOpOutcome::WouldBlock {
                timeout_ms: end.write_timeout_ms,
            };
        }
        let n = avail.min(buf.len());
        tx.extend(&buf[..n]);
        self.progress = true;
        IoOpOutcome::Ready(Ok(n))
    }

    pub fn send_datagram(&mut self, end_id: usize, data: &[u8]) -> Result<usize, SysError> {
        if data.len() > MEM_QUIC_MAX_DATAGRAM_SIZE {
            return Err(SysError::Einval);
        }
        let end = self.ends.get(&end_id).ok_or(SysError::Ebadf)?;
        let conn = self.conns.get_mut(&end.conn_id).ok_or(SysError::Ebadf)?;
        if conn.client_closed || conn.server_closed {
            return Err(SysError::Econnreset);
        }
        if end.is_client {
            conn.client_to_server_dgrams.push_back(data.to_vec());
        } else {
            conn.server_to_client_dgrams.push_back(data.to_vec());
        }
        self.progress = true;
        Ok(data.len())
    }

    pub fn recv_datagram(
        &mut self,
        end_id: usize,
        buf: &mut [u8],
        timeout_ms: i64,
    ) -> IoOpOutcome<usize> {
        let Some(end) = self.ends.get(&end_id).cloned() else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        let Some(conn) = self.conns.get_mut(&end.conn_id) else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        let rx = if end.is_client {
            &mut conn.server_to_client_dgrams
        } else {
            &mut conn.client_to_server_dgrams
        };
        if let Some(dgram) = rx.pop_front() {
            let n = dgram.len().min(buf.len());
            buf[..n].copy_from_slice(&dgram[..n]);
            self.progress = true;
            return IoOpOutcome::Ready(Ok(n));
        }
        let peer_closed = if end.is_client {
            conn.server_closed
        } else {
            conn.client_closed
        };
        if peer_closed {
            return IoOpOutcome::Ready(Err(SysError::Econnreset));
        }
        if end.nonblocking || timeout_ms == 0 {
            return IoOpOutcome::Ready(Err(SysError::Eagain));
        }
        let eff_timeout = if timeout_ms > 0 {
            Some(timeout_ms)
        } else {
            end.read_timeout_ms
        };
        IoOpOutcome::WouldBlock {
            timeout_ms: eff_timeout,
        }
    }

    pub fn close_listener(&mut self, listener_id: usize) {
        if let Some(listener) = self.listeners.remove(&listener_id) {
            for end_id in listener.pending_accepts {
                self.close_conn(end_id, 0);
            }
            self.progress = true;
        }
    }

    pub fn close_conn(&mut self, end_id: usize, code: i64) {
        let Some(end) = self.ends.remove(&end_id) else {
            return;
        };
        let mut to_close = Vec::new();
        if let Some(conn) = self.conns.get_mut(&end.conn_id) {
            conn.close_code.get_or_insert(code);
            if end.is_client {
                conn.client_closed = true;
            } else {
                conn.server_closed = true;
            }
            let pending = if end.is_client {
                &mut conn.pending_client_streams
            } else {
                &mut conn.pending_server_streams
            };
            while let Some((sid, _)) = pending.pop_front() {
                to_close.push(sid);
            }
            if conn.client_closed && conn.server_closed {
                self.conns.remove(&end.conn_id);
            }
        }
        for sid in to_close {
            self.close_stream(sid);
        }
        self.progress = true;
    }

    pub fn close_stream(&mut self, stream_end_id: usize) {
        let Some(end) = self.stream_ends.remove(&stream_end_id) else {
            return;
        };
        if let Some(conn) = self.stream_conns.get_mut(&end.stream_conn_id) {
            if end.is_initiator {
                conn.a_closed = true;
                conn.a_shut_read = true;
                conn.a_shut_write = true;
            } else {
                conn.b_closed = true;
                conn.b_shut_read = true;
                conn.b_shut_write = true;
            }
            if conn.a_closed && conn.b_closed {
                self.stream_conns.remove(&end.stream_conn_id);
            }
        }
        self.progress = true;
    }

    pub fn ctl_stream(
        &mut self,
        stream_end_id: usize,
        cmd: i64,
        arg0: i64,
    ) -> Result<NetCtlResult, SysError> {
        let end = self
            .stream_ends
            .get_mut(&stream_end_id)
            .ok_or(SysError::Ebadf)?;
        match cmd {
            NET_CTL_SHUTDOWN => {
                let how = NetShutdown::from_word(arg0)?;
                let conn = self
                    .stream_conns
                    .get_mut(&end.stream_conn_id)
                    .ok_or(SysError::Enotconn)?;
                match how {
                    NetShutdown::Read => {
                        if end.is_initiator {
                            conn.a_shut_read = true;
                        } else {
                            conn.b_shut_read = true;
                        }
                    }
                    NetShutdown::Write => {
                        if end.is_initiator {
                            conn.a_shut_write = true;
                        } else {
                            conn.b_shut_write = true;
                        }
                    }
                    NetShutdown::Both => {
                        if end.is_initiator {
                            conn.a_shut_read = true;
                            conn.a_shut_write = true;
                        } else {
                            conn.b_shut_read = true;
                            conn.b_shut_write = true;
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
            _ => Err(SysError::Einval),
        }
    }

    pub fn ctl_listener(
        &mut self,
        listener_id: usize,
        cmd: i64,
        arg0: i64,
    ) -> Result<QuicCtlResult, SysError> {
        let listener = self
            .listeners
            .get_mut(&listener_id)
            .ok_or(SysError::Ebadf)?;
        match cmd {
            QUIC_CTL_LOCAL_ADDR => Ok(QuicCtlResult::Text(format_host_port(
                &listener.host,
                listener.port,
            ))),
            QUIC_CTL_SET_NONBLOCK => {
                listener.nonblocking = arg0 != 0;
                Ok(QuicCtlResult::Unit)
            }
            QUIC_CTL_SET_READ_TIMEOUT => {
                listener.read_timeout_ms = (arg0 > 0).then_some(arg0);
                Ok(QuicCtlResult::Unit)
            }
            _ => Err(SysError::Einval),
        }
    }

    pub fn ctl_conn(
        &mut self,
        end_id: usize,
        cmd: i64,
        arg0: i64,
    ) -> Result<QuicCtlResult, SysError> {
        match cmd {
            QUIC_CTL_CLOSE => {
                let Some(end) = self.ends.get(&end_id) else {
                    return Err(SysError::Ebadf);
                };
                if let Some(conn) = self.conns.get_mut(&end.conn_id) {
                    conn.close_code.get_or_insert(arg0);
                    if end.is_client {
                        conn.client_closed = true;
                    } else {
                        conn.server_closed = true;
                    }
                    self.progress = true;
                }
                Ok(QuicCtlResult::Unit)
            }
            QUIC_CTL_LOCAL_ADDR => {
                let end = self.ends.get(&end_id).ok_or(SysError::Ebadf)?;
                Ok(QuicCtlResult::Text(end.local_addr.clone()))
            }
            QUIC_CTL_PEER_ADDR => {
                let end = self.ends.get(&end_id).ok_or(SysError::Ebadf)?;
                Ok(QuicCtlResult::Text(end.peer_addr.clone()))
            }
            QUIC_CTL_ALPN => {
                let end = self.ends.get(&end_id).ok_or(SysError::Ebadf)?;
                let conn = self.conns.get(&end.conn_id).ok_or(SysError::Enotconn)?;
                Ok(QuicCtlResult::Text(conn.alpn.clone()))
            }
            QUIC_CTL_SET_NONBLOCK => {
                let end = self.ends.get_mut(&end_id).ok_or(SysError::Ebadf)?;
                end.nonblocking = arg0 != 0;
                Ok(QuicCtlResult::Unit)
            }
            QUIC_CTL_SET_READ_TIMEOUT => {
                let end = self.ends.get_mut(&end_id).ok_or(SysError::Ebadf)?;
                end.read_timeout_ms = (arg0 > 0).then_some(arg0);
                Ok(QuicCtlResult::Unit)
            }
            QUIC_CTL_SET_WRITE_TIMEOUT => {
                let end = self.ends.get_mut(&end_id).ok_or(SysError::Ebadf)?;
                end.write_timeout_ms = (arg0 > 0).then_some(arg0);
                Ok(QuicCtlResult::Unit)
            }
            QUIC_CTL_MAX_DATAGRAM_SIZE => {
                let _ = self.ends.get(&end_id).ok_or(SysError::Ebadf)?;
                Ok(QuicCtlResult::Value(MEM_QUIC_MAX_DATAGRAM_SIZE as i64))
            }
            _ => Err(SysError::Einval),
        }
    }

    pub fn poll_stream_state(&self, stream_end_id: usize) -> Result<(bool, bool, bool), SysError> {
        let end = self
            .stream_ends
            .get(&stream_end_id)
            .ok_or(SysError::Ebadf)?;
        let conn = self
            .stream_conns
            .get(&end.stream_conn_id)
            .ok_or(SysError::Ebadf)?;
        let (rx, tx, self_sr, self_sw, peer_sw, peer_sr, peer_closed) = if end.is_initiator {
            (
                &conn.b_to_a,
                &conn.a_to_b,
                conn.a_shut_read,
                conn.a_shut_write,
                conn.b_shut_write,
                conn.b_shut_read,
                conn.b_closed,
            )
        } else {
            (
                &conn.a_to_b,
                &conn.b_to_a,
                conn.b_shut_read,
                conn.b_shut_write,
                conn.a_shut_write,
                conn.a_shut_read,
                conn.a_closed,
            )
        };
        let readable = end.can_read && (!rx.is_empty() || peer_sw || peer_closed || self_sr);
        let writable =
            end.can_write && !self_sw && !peer_sr && !peer_closed && tx.len() < conn.max_buf_bytes;
        let err = peer_closed;
        Ok((readable, writable, err))
    }
}
