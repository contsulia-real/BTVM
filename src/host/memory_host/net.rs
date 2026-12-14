use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::host::{IoOpOutcome, SysError};
use crate::net::{canonical_net_target, format_host_port, is_ip_literal, normalize_dns_host};

const DEFAULT_TCP_BUF_BYTES: usize = 256 * 1024;
pub(super) const EPHEMERAL_PORT_START: u16 = 49_152;

#[derive(Clone, Debug)]
pub(super) struct MemTcpListener {
    pub host: String,
    pub port: u16,
    pub nonblocking: bool,
    pub read_timeout_ms: Option<i64>,
    pub pending_accepts: VecDeque<usize>,
}

#[derive(Clone, Debug)]
pub(super) struct MemTcpConn {
    pub client_to_server: VecDeque<u8>,
    pub server_to_client: VecDeque<u8>,
    pub client_shut_read: bool,
    pub client_shut_write: bool,
    pub server_shut_read: bool,
    pub server_shut_write: bool,
    pub client_closed: bool,
    pub server_closed: bool,
    pub max_buf_bytes: usize,
}

#[derive(Clone, Debug)]
pub(super) struct MemTcpEnd {
    pub conn_id: usize,
    pub is_client: bool,
    pub local_addr: String,
    pub peer_addr: String,
    pub nonblocking: bool,
    pub read_timeout_ms: Option<i64>,
    pub write_timeout_ms: Option<i64>,
    pub nodelay: bool,
    pub tls_sni: Option<String>,
}

#[derive(Clone, Debug)]
pub(super) struct MemUdpSocket {
    pub host: String,
    pub port: u16,
    pub nonblocking: bool,
    pub read_timeout_ms: Option<i64>,
    pub write_timeout_ms: Option<i64>,
    pub broadcast: bool,
    pub connected_peer: Option<String>,
    pub inbox: VecDeque<(Vec<u8>, String)>,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum MemNetPollTarget {
    TcpListener(usize),
    TcpStream(usize),
    UdpSocket(usize),
    QuicStream(usize),
}

#[derive(Clone, Debug)]
pub(super) struct MemoryNet {
    pub(super) listeners: BTreeMap<usize, MemTcpListener>,
    pub(super) conns: BTreeMap<usize, MemTcpConn>,
    pub(super) ends: BTreeMap<usize, MemTcpEnd>,
    pub(super) udp_sockets: BTreeMap<usize, MemUdpSocket>,
    dns_records: BTreeMap<String, Vec<String>>,
    rejected_tls_snis: BTreeSet<String>,
    next_id: usize,
    next_ephemeral_port: u16,
    max_read_chunk: Option<usize>,
    pub(super) progress: bool,
}

impl Default for MemoryNet {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryNet {
    pub fn new() -> Self {
        let mut dns_records = BTreeMap::new();
        dns_records.insert("localhost".to_string(), vec!["127.0.0.1".to_string()]);
        Self {
            listeners: BTreeMap::new(),
            conns: BTreeMap::new(),
            ends: BTreeMap::new(),
            udp_sockets: BTreeMap::new(),
            dns_records,
            rejected_tls_snis: BTreeSet::new(),
            next_id: 1,
            next_ephemeral_port: EPHEMERAL_PORT_START,
            max_read_chunk: None,
            progress: false,
        }
    }

    fn alloc_id(&mut self) -> usize {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn add_dns_record(&mut self, host: &str, ips: Vec<String>) {
        if let Ok(norm) = normalize_dns_host(host) {
            self.dns_records.insert(norm, ips);
        }
    }

    pub fn reject_tls_sni(&mut self, sni: &str) {
        if let Ok(norm) = normalize_dns_host(sni) {
            self.rejected_tls_snis.insert(norm);
        }
    }

    pub fn is_tls_sni_rejected(&self, sni: &str) -> bool {
        normalize_dns_host(sni)
            .map(|norm| self.rejected_tls_snis.contains(&norm))
            .unwrap_or(false)
    }

    pub fn resolve_bind_ip_pub(&self, host: &str) -> Result<String, SysError> {
        self.resolve_bind_ip(host)
    }

    pub fn hosts_conflict_pub(a: &str, b: &str) -> bool {
        Self::hosts_conflict(a, b)
    }

    pub fn host_accepts_target_pub(bind_host: &str, target_ip: &str) -> bool {
        Self::host_accepts_target(bind_host, target_ip)
    }

    pub fn set_tcp_max_read_chunk(&mut self, max_chunk: Option<usize>) {
        self.max_read_chunk = max_chunk.filter(|&n| n > 0);
    }

    pub fn take_progress(&mut self) -> bool {
        let p = self.progress;
        self.progress = false;
        p
    }

    fn is_wildcard(host: &str) -> bool {
        matches!(host, "0.0.0.0" | "::")
    }

    fn hosts_conflict(a: &str, b: &str) -> bool {
        a == b || Self::is_wildcard(a) || Self::is_wildcard(b)
    }

    fn host_accepts_target(bind_host: &str, target_ip: &str) -> bool {
        if bind_host == target_ip {
            return true;
        }
        match bind_host {
            "0.0.0.0" => !target_ip.contains(':'),
            "::" => target_ip.contains(':'),
            _ => false,
        }
    }

    fn alloc_ephemeral_tcp_port(&mut self, bind_host: &str) -> Result<u16, SysError> {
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
                .any(|l| l.port == port && Self::hosts_conflict(&l.host, bind_host));
            if !used {
                return Ok(port);
            }
        }
        Err(SysError::Eaddrinuse)
    }

    fn alloc_ephemeral_udp_port(&mut self, bind_host: &str) -> Result<u16, SysError> {
        for _ in 0..16_384 {
            let port = self.next_ephemeral_port;
            self.next_ephemeral_port = if self.next_ephemeral_port == u16::MAX {
                EPHEMERAL_PORT_START
            } else {
                self.next_ephemeral_port + 1
            };
            let used = self
                .udp_sockets
                .values()
                .any(|s| s.port == port && Self::hosts_conflict(&s.host, bind_host));
            if !used {
                return Ok(port);
            }
        }
        Err(SysError::Eaddrinuse)
    }

    pub fn resolve_host(&self, host: &str) -> Result<Vec<String>, SysError> {
        let norm = normalize_dns_host(host)?;
        if is_ip_literal(&norm) {
            return Ok(vec![norm]);
        }
        self.dns_records
            .get(&norm)
            .filter(|v| !v.is_empty())
            .cloned()
            .ok_or(SysError::Enoent)
    }

    fn resolve_bind_ip(&self, host: &str) -> Result<String, SysError> {
        let norm = normalize_dns_host(host)?;
        if is_ip_literal(&norm) {
            return Ok(norm);
        }
        self.dns_records
            .get(&norm)
            .and_then(|v| v.first().cloned())
            .ok_or(SysError::Einval)
    }

    pub fn tcp_listen(&mut self, addr: &str) -> Result<(usize, u16), SysError> {
        let (host, req_port, _) = canonical_net_target(addr)?;
        let bind_ip = self.resolve_bind_ip(&host)?;
        let port = if req_port == 0 {
            self.alloc_ephemeral_tcp_port(&bind_ip)?
        } else {
            if self
                .listeners
                .values()
                .any(|l| l.port == req_port && Self::hosts_conflict(&l.host, &bind_ip))
            {
                return Err(SysError::Eaddrinuse);
            }
            req_port
        };
        let id = self.alloc_id();
        self.listeners.insert(
            id,
            MemTcpListener {
                host: bind_ip,
                port,
                nonblocking: false,
                read_timeout_ms: None,
                pending_accepts: VecDeque::new(),
            },
        );
        self.progress = true;
        Ok((id, port))
    }

    pub fn tcp_accept(
        &mut self,
        listener_id: usize,
        timeout_ms: i64,
    ) -> IoOpOutcome<(usize, String)> {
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

    pub fn tcp_connect(&mut self, addr: &str) -> Result<usize, SysError> {
        let (host, port, _) = canonical_net_target(addr)?;
        let candidates = self.resolve_host(&host).map_err(|e| match e {
            SysError::Enoent => SysError::Econnrefused,
            other => other,
        })?;
        let mut matched_listener: Option<(usize, String)> = None;
        for ip in candidates {
            if let Some((&lid, _)) = self
                .listeners
                .iter()
                .find(|(_, l)| l.port == port && Self::host_accepts_target(&l.host, &ip))
            {
                matched_listener = Some((lid, ip));
                break;
            }
        }
        let Some((listener_id, target_ip)) = matched_listener else {
            return Err(SysError::Econnrefused);
        };

        let client_port = self.alloc_ephemeral_tcp_port(&target_ip)?;
        let client_addr = format_host_port(&target_ip, client_port);
        let server_addr = format_host_port(&target_ip, port);

        let conn_id = self.alloc_id();
        let client_end_id = self.alloc_id();
        let server_end_id = self.alloc_id();

        self.conns.insert(
            conn_id,
            MemTcpConn {
                client_to_server: VecDeque::new(),
                server_to_client: VecDeque::new(),
                client_shut_read: false,
                client_shut_write: false,
                server_shut_read: false,
                server_shut_write: false,
                client_closed: false,
                server_closed: false,
                max_buf_bytes: DEFAULT_TCP_BUF_BYTES,
            },
        );
        self.ends.insert(
            client_end_id,
            MemTcpEnd {
                conn_id,
                is_client: true,
                local_addr: client_addr.clone(),
                peer_addr: server_addr.clone(),
                nonblocking: false,
                read_timeout_ms: None,
                write_timeout_ms: None,
                nodelay: false,
                tls_sni: None,
            },
        );
        self.ends.insert(
            server_end_id,
            MemTcpEnd {
                conn_id,
                is_client: false,
                local_addr: server_addr,
                peer_addr: client_addr,
                nonblocking: false,
                read_timeout_ms: None,
                write_timeout_ms: None,
                nodelay: false,
                tls_sni: None,
            },
        );
        if let Some(listener) = self.listeners.get_mut(&listener_id) {
            listener.pending_accepts.push_back(server_end_id);
        }
        self.progress = true;
        Ok(client_end_id)
    }

    pub fn tcp_read(&mut self, end_id: usize, buf: &mut [u8]) -> IoOpOutcome<usize> {
        let Some(end) = self.ends.get(&end_id).cloned() else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        let Some(conn) = self.conns.get_mut(&end.conn_id) else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        let (rx, self_shut_read, peer_shut_write, peer_closed) = if end.is_client {
            (
                &mut conn.server_to_client,
                conn.client_shut_read,
                conn.server_shut_write,
                conn.server_closed,
            )
        } else {
            (
                &mut conn.client_to_server,
                conn.server_shut_read,
                conn.client_shut_write,
                conn.client_closed,
            )
        };
        if self_shut_read || buf.is_empty() {
            return IoOpOutcome::Ready(Ok(0));
        }
        if !rx.is_empty() {
            let cap = self.max_read_chunk.map_or(buf.len(), |c| buf.len().min(c));
            let n = rx.len().min(cap);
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

    pub fn tcp_write(&mut self, end_id: usize, buf: &[u8]) -> IoOpOutcome<usize> {
        let Some(end) = self.ends.get(&end_id).cloned() else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        let Some(conn) = self.conns.get_mut(&end.conn_id) else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        let (tx, self_shut_write, peer_shut_read, peer_closed) = if end.is_client {
            (
                &mut conn.client_to_server,
                conn.client_shut_write,
                conn.server_shut_read,
                conn.server_closed,
            )
        } else {
            (
                &mut conn.server_to_client,
                conn.server_shut_write,
                conn.client_shut_read,
                conn.client_closed,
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

    pub fn close_listener(&mut self, listener_id: usize) {
        if let Some(listener) = self.listeners.remove(&listener_id) {
            for end_id in listener.pending_accepts {
                self.close_stream(end_id);
            }
            self.progress = true;
        }
    }

    pub fn close_stream(&mut self, end_id: usize) {
        let Some(end) = self.ends.remove(&end_id) else {
            return;
        };
        if let Some(conn) = self.conns.get_mut(&end.conn_id) {
            if end.is_client {
                conn.client_closed = true;
                conn.client_shut_read = true;
                conn.client_shut_write = true;
            } else {
                conn.server_closed = true;
                conn.server_shut_read = true;
                conn.server_shut_write = true;
            }
            if conn.client_closed && conn.server_closed {
                self.conns.remove(&end.conn_id);
            }
        }
        self.progress = true;
    }

    pub fn udp_bind(&mut self, addr: &str) -> Result<(usize, u16), SysError> {
        let (host, req_port, _) = canonical_net_target(addr)?;
        let bind_ip = self.resolve_bind_ip(&host)?;
        let port = if req_port == 0 {
            self.alloc_ephemeral_udp_port(&bind_ip)?
        } else {
            if self
                .udp_sockets
                .values()
                .any(|s| s.port == req_port && Self::hosts_conflict(&s.host, &bind_ip))
            {
                return Err(SysError::Eaddrinuse);
            }
            req_port
        };
        let id = self.alloc_id();
        self.udp_sockets.insert(
            id,
            MemUdpSocket {
                host: bind_ip,
                port,
                nonblocking: false,
                read_timeout_ms: None,
                write_timeout_ms: None,
                broadcast: false,
                connected_peer: None,
                inbox: VecDeque::new(),
            },
        );
        self.progress = true;
        Ok((id, port))
    }

    pub fn udp_sendto(
        &mut self,
        udp_id: usize,
        addr: &str,
        data: &[u8],
    ) -> Result<usize, SysError> {
        let src_addr = {
            let sock = self.udp_sockets.get(&udp_id).ok_or(SysError::Ebadf)?;
            format_host_port(&sock.host, sock.port)
        };
        let (host, port, _) = canonical_net_target(addr)?;
        let candidates = self.resolve_host(&host)?;
        for ip in candidates {
            if let Some(target_sock) = self
                .udp_sockets
                .values_mut()
                .find(|s| s.port == port && Self::host_accepts_target(&s.host, &ip))
            {
                target_sock.inbox.push_back((data.to_vec(), src_addr));
                self.progress = true;
                break;
            }
        }
        Ok(data.len())
    }

    pub fn udp_recvfrom(
        &mut self,
        udp_id: usize,
        buf: &mut [u8],
        timeout_ms: i64,
    ) -> IoOpOutcome<(usize, String)> {
        let Some(sock) = self.udp_sockets.get_mut(&udp_id) else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        if let Some((packet, peer_addr)) = sock.inbox.pop_front() {
            let n = packet.len().min(buf.len());
            buf[..n].copy_from_slice(&packet[..n]);
            self.progress = true;
            return IoOpOutcome::Ready(Ok((n, peer_addr)));
        }
        if sock.nonblocking || timeout_ms == 0 {
            return IoOpOutcome::Ready(Err(SysError::Eagain));
        }
        let eff_timeout = if timeout_ms > 0 {
            Some(timeout_ms)
        } else {
            sock.read_timeout_ms
        };
        IoOpOutcome::WouldBlock {
            timeout_ms: eff_timeout,
        }
    }

    pub fn udp_connect(&mut self, udp_id: usize, addr: &str) -> Result<(), SysError> {
        if !self.udp_sockets.contains_key(&udp_id) {
            return Err(SysError::Ebadf);
        }
        let (host, port, _) = canonical_net_target(addr)?;
        let candidates = self.resolve_host(&host)?;
        let canonical_peer = format_host_port(&candidates[0], port);
        if let Some(sock) = self.udp_sockets.get_mut(&udp_id) {
            sock.connected_peer = Some(canonical_peer);
            self.progress = true;
        }
        Ok(())
    }

    pub fn udp_read(&mut self, udp_id: usize, buf: &mut [u8]) -> IoOpOutcome<usize> {
        let Some(sock) = self.udp_sockets.get_mut(&udp_id) else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        let Some(peer) = sock.connected_peer.clone() else {
            return IoOpOutcome::Ready(Err(SysError::Enotconn));
        };
        while let Some((packet, src)) = sock.inbox.pop_front() {
            if src == peer {
                let n = packet.len().min(buf.len());
                buf[..n].copy_from_slice(&packet[..n]);
                self.progress = true;
                return IoOpOutcome::Ready(Ok(n));
            }
        }
        if sock.nonblocking {
            IoOpOutcome::Ready(Err(SysError::Eagain))
        } else {
            IoOpOutcome::WouldBlock {
                timeout_ms: sock.read_timeout_ms,
            }
        }
    }

    pub fn udp_write(&mut self, udp_id: usize, data: &[u8]) -> IoOpOutcome<usize> {
        let peer = match self.udp_sockets.get(&udp_id) {
            Some(sock) => match &sock.connected_peer {
                Some(peer) => peer.clone(),
                None => return IoOpOutcome::Ready(Err(SysError::Enotconn)),
            },
            None => return IoOpOutcome::Ready(Err(SysError::Ebadf)),
        };
        IoOpOutcome::Ready(self.udp_sendto(udp_id, &peer, data))
    }

    pub fn close_udp(&mut self, udp_id: usize) {
        if self.udp_sockets.remove(&udp_id).is_some() {
            self.progress = true;
        }
    }

    pub fn tls_upgrade(&mut self, end_id: usize, sni: &str) -> Result<(), SysError> {
        let norm = normalize_dns_host(sni)?;
        let (conn_id, is_client, already_tls) = {
            let end = self.ends.get(&end_id).ok_or(SysError::Ebadf)?;
            (end.conn_id, end.is_client, end.tls_sni.is_some())
        };
        if already_tls {
            return Err(SysError::Einval);
        }
        let conn = self.conns.get(&conn_id).ok_or(SysError::Enotconn)?;
        let peer_closed = if is_client {
            conn.server_closed
        } else {
            conn.client_closed
        };
        if peer_closed {
            return Err(SysError::Econnreset);
        }
        if self.rejected_tls_snis.contains(&norm) {
            return Err(SysError::Etls);
        }
        let end = self.ends.get_mut(&end_id).ok_or(SysError::Ebadf)?;
        end.tls_sni = Some(norm);
        self.progress = true;
        Ok(())
    }
}
