use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use quinn_proto::{
    Connection, ConnectionHandle, Dir, Endpoint, EndpointConfig, FinishError, ReadError,
    ReadableError, SendDatagramError, StreamId, VarInt, WriteError,
};

use crate::config::{QuicClientConfig, build_server_config};
use crate::{QuicError, QuicPoll};

mod drive;

struct EndpointSlot {
    socket: UdpSocket,
    local_addr: SocketAddr,
    is_server: bool,
    endpoint: Endpoint,
    conns_by_handle: HashMap<ConnectionHandle, usize>,
    pending_accepts: VecDeque<usize>,
    closed: bool,
}

struct ConnSlot {
    endpoint_id: usize,
    handle: ConnectionHandle,
    is_client: bool,
    conn: Connection,
    connected: bool,
    enqueued_accept: bool,
    lost: Option<QuicError>,
    alpn: String,
    peer_addr: SocketAddr,
    local_addr: SocketAddr,
    incoming_streams: VecDeque<(usize, bool)>,
    incoming_datagrams: VecDeque<Vec<u8>>,
    stream_ids_to_slot: HashMap<StreamId, usize>,
    closed_by_host: bool,
}

struct StreamSlot {
    conn_id: usize,
    stream_id: StreamId,
    can_read: bool,
    can_write: bool,
    fin_sent: bool,
    read_eof: bool,
    stopped: bool,
    pending_read: Vec<u8>,
    pending_offset: usize,
}

pub struct QuicRuntime {
    next_id: usize,
    endpoints: BTreeMap<usize, EndpointSlot>,
    conns: BTreeMap<usize, ConnSlot>,
    streams: BTreeMap<usize, StreamSlot>,
    rx_scratch: Vec<u8>,
    tx_scratch: Vec<u8>,
    progress: bool,
}

impl Default for QuicRuntime {
    fn default() -> Self {
        Self::new()
    }
}

fn unspecified_for(remote: SocketAddr) -> SocketAddr {
    match remote {
        SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
    }
}

impl QuicRuntime {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            endpoints: BTreeMap::new(),
            conns: BTreeMap::new(),
            streams: BTreeMap::new(),
            rx_scratch: vec![0u8; 65_536],
            tx_scratch: Vec::with_capacity(2048),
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

    pub fn has_active_work(&self) -> bool {
        !self.endpoints.is_empty() || !self.conns.is_empty() || !self.streams.is_empty()
    }

    pub fn bind_server(
        &mut self,
        bind_addr: SocketAddr,
        cert_der: &[u8],
        key_der: &[u8],
        alpns: Vec<Vec<u8>>,
    ) -> Result<(usize, u16), QuicError> {
        let srv_cfg = build_server_config(cert_der, key_der, alpns)?;
        let socket = UdpSocket::bind(bind_addr)?;
        socket.set_nonblocking(true)?;
        let local_addr = socket.local_addr()?;
        let port = local_addr.port();

        let ep_cfg = Arc::new(EndpointConfig::default());
        let endpoint = Endpoint::new(ep_cfg, Some(Arc::new(srv_cfg)), false, None);
        let eid = self.alloc_id();
        self.endpoints.insert(
            eid,
            EndpointSlot {
                socket,
                local_addr,
                is_server: true,
                endpoint,
                conns_by_handle: HashMap::new(),
                pending_accepts: VecDeque::new(),
                closed: false,
            },
        );
        self.progress = true;
        Ok((eid, port))
    }

    pub fn start_client_connect(
        &mut self,
        client_cfg_builder: &QuicClientConfig,
        remote: SocketAddr,
        server_name: &str,
        alpns: Vec<Vec<u8>>,
        now: Instant,
    ) -> Result<usize, QuicError> {
        let client_cfg = client_cfg_builder.build_client_config(alpns)?;
        let socket = UdpSocket::bind(unspecified_for(remote))?;
        socket.set_nonblocking(true)?;
        let local_addr = socket.local_addr()?;

        let ep_cfg = Arc::new(EndpointConfig::default());
        let mut endpoint = Endpoint::new(ep_cfg, None, false, None);
        let (handle, conn) = endpoint
            .connect(now, client_cfg, remote, server_name)
            .map_err(|err| QuicError::Tls(err.to_string()))?;

        let eid = self.alloc_id();
        let cid = self.alloc_id();

        let mut conns_by_handle = HashMap::new();
        conns_by_handle.insert(handle, cid);

        self.endpoints.insert(
            eid,
            EndpointSlot {
                socket,
                local_addr,
                is_server: false,
                endpoint,
                conns_by_handle,
                pending_accepts: VecDeque::new(),
                closed: false,
            },
        );
        self.conns.insert(
            cid,
            ConnSlot {
                endpoint_id: eid,
                handle,
                is_client: true,
                conn,
                connected: false,
                enqueued_accept: false,
                lost: None,
                alpn: String::new(),
                peer_addr: remote,
                local_addr,
                incoming_streams: VecDeque::new(),
                incoming_datagrams: VecDeque::new(),
                stream_ids_to_slot: HashMap::new(),
                closed_by_host: false,
            },
        );
        self.drive(now);
        Ok(cid)
    }

    pub fn poll_client_connect(&mut self, cid: usize, now: Instant) -> QuicPoll<()> {
        self.drive(now);
        let Some(cslot) = self.conns.get(&cid) else {
            return QuicPoll::Ready(Err(QuicError::ConnReset("unknown connection".into())));
        };
        if cslot.connected {
            return QuicPoll::Ready(Ok(()));
        }
        if let Some(err) = &cslot.lost {
            return QuicPoll::Ready(Err(clone_quic_err(err)));
        }
        QuicPoll::Pending
    }

    pub fn accept_conn(&mut self, eid: usize, now: Instant) -> QuicPoll<(usize, SocketAddr)> {
        self.drive(now);
        let Some(ep) = self.endpoints.get_mut(&eid) else {
            return QuicPoll::Ready(Err(QuicError::InvalidInput("invalid QUIC listener".into())));
        };
        if let Some(cid) = ep.pending_accepts.pop_front() {
            let peer = self
                .conns
                .get(&cid)
                .map(|c| c.peer_addr)
                .unwrap_or(ep.local_addr);
            self.progress = true;
            return QuicPoll::Ready(Ok((cid, peer)));
        }
        QuicPoll::Pending
    }

    pub fn open_stream(
        &mut self,
        cid: usize,
        is_bidi: bool,
        now: Instant,
    ) -> Result<usize, QuicError> {
        self.drive(now);
        let stream_id = {
            let cslot = self
                .conns
                .get_mut(&cid)
                .ok_or_else(|| QuicError::ConnReset("invalid QUIC connection".into()))?;
            if let Some(err) = &cslot.lost {
                return Err(clone_quic_err(err));
            }
            if cslot.closed_by_host {
                return Err(QuicError::ConnReset("connection closed".into()));
            }
            let dir = if is_bidi { Dir::Bi } else { Dir::Uni };
            cslot
                .conn
                .streams()
                .open(dir)
                .ok_or(QuicError::WouldBlock)?
        };
        let sid = self.alloc_id();
        self.streams.insert(
            sid,
            StreamSlot {
                conn_id: cid,
                stream_id,
                can_read: is_bidi,
                can_write: true,
                fin_sent: false,
                read_eof: !is_bidi,
                stopped: false,
                pending_read: Vec::new(),
                pending_offset: 0,
            },
        );
        if let Some(cslot) = self.conns.get_mut(&cid) {
            cslot.stream_ids_to_slot.insert(stream_id, sid);
        }
        self.drive(now);
        Ok(sid)
    }

    pub fn accept_stream(&mut self, cid: usize, now: Instant) -> QuicPoll<(usize, bool)> {
        self.drive(now);
        let Some(cslot) = self.conns.get_mut(&cid) else {
            return QuicPoll::Ready(Err(QuicError::ConnReset("invalid QUIC connection".into())));
        };
        if let Some(item) = cslot.incoming_streams.pop_front() {
            self.progress = true;
            return QuicPoll::Ready(Ok(item));
        }
        if let Some(err) = &cslot.lost {
            return QuicPoll::Ready(Err(clone_quic_err(err)));
        }
        if cslot.closed_by_host {
            return QuicPoll::Ready(Err(QuicError::ConnReset("connection closed".into())));
        }
        QuicPoll::Pending
    }

    pub fn stream_read(&mut self, sid: usize, buf: &mut [u8], now: Instant) -> QuicPoll<usize> {
        self.drive(now);
        let Some(sslot) = self.streams.get_mut(&sid) else {
            return QuicPoll::Ready(Err(QuicError::InvalidInput("invalid QUIC stream".into())));
        };
        if !sslot.can_read {
            return QuicPoll::Ready(Err(QuicError::InvalidInput(
                "cannot read write-only unidirectional stream".into(),
            )));
        }
        if buf.is_empty() {
            return QuicPoll::Ready(Ok(0));
        }
        if sslot.pending_offset < sslot.pending_read.len() {
            let avail = &sslot.pending_read[sslot.pending_offset..];
            let n = avail.len().min(buf.len());
            buf[..n].copy_from_slice(&avail[..n]);
            sslot.pending_offset += n;
            if sslot.pending_offset == sslot.pending_read.len() {
                sslot.pending_read.clear();
                sslot.pending_offset = 0;
            }
            self.progress = true;
            return QuicPoll::Ready(Ok(n));
        }
        if sslot.read_eof || sslot.stopped {
            return QuicPoll::Ready(Ok(0));
        }
        let cid = sslot.conn_id;
        let stream_id = sslot.stream_id;
        let Some(cslot) = self.conns.get_mut(&cid) else {
            return QuicPoll::Ready(Ok(0));
        };
        if let Some(err) = &cslot.lost {
            return QuicPoll::Ready(Err(clone_quic_err(err)));
        }
        let res = {
            let mut recv = cslot.conn.recv_stream(stream_id);
            match recv.read(true) {
                Ok(mut chunks) => {
                    let mut got = 0_usize;
                    let mut eof = false;
                    let mut overflow: Option<Vec<u8>> = None;
                    let mut read_err: Option<ReadError> = None;
                    while got < buf.len() {
                        match chunks.next(buf.len() - got) {
                            Ok(Some(chunk)) => {
                                let bytes = chunk.bytes;
                                let take = bytes.len().min(buf.len() - got);
                                buf[got..got + take].copy_from_slice(&bytes[..take]);
                                got += take;
                                if take < bytes.len() {
                                    overflow = Some(bytes[take..].to_vec());
                                    break;
                                }
                            }
                            Ok(None) => {
                                eof = true;
                                break;
                            }
                            Err(ReadError::Blocked) => break,
                            Err(e) => {
                                read_err = Some(e);
                                break;
                            }
                        }
                    }
                    let should_tx = chunks.finalize().should_transmit();
                    Ok((got, eof, overflow, read_err, should_tx))
                }
                Err(ReadableError::ClosedStream) => Ok((0, true, None, None, false)),
                Err(ReadableError::IllegalOrderedRead) => Err(QuicError::InvalidInput(
                    "illegal ordered QUIC stream read".into(),
                )),
            }
        };
        match res {
            Err(err) => QuicPoll::Ready(Err(err)),
            Ok((got, eof, overflow, read_err, should_tx)) => {
                if let Some(sslot) = self.streams.get_mut(&sid) {
                    if let Some(extra) = overflow {
                        sslot.pending_read = extra;
                        sslot.pending_offset = 0;
                    }
                    if eof {
                        sslot.read_eof = true;
                    }
                }
                if should_tx {
                    self.drive(now);
                }
                if got > 0 {
                    self.progress = true;
                    return QuicPoll::Ready(Ok(got));
                }
                if eof {
                    return QuicPoll::Ready(Ok(0));
                }
                if let Some(err) = read_err {
                    return match err {
                        ReadError::Reset(code) => QuicPoll::Ready(Err(QuicError::ConnReset(
                            format!("stream reset ({code})"),
                        ))),
                        ReadError::Blocked => QuicPoll::Pending,
                    };
                }
                QuicPoll::Pending
            }
        }
    }

    pub fn stream_write(&mut self, sid: usize, buf: &[u8], now: Instant) -> QuicPoll<usize> {
        self.drive(now);
        let Some(sslot) = self.streams.get(&sid) else {
            return QuicPoll::Ready(Err(QuicError::InvalidInput("invalid QUIC stream".into())));
        };
        if !sslot.can_write {
            return QuicPoll::Ready(Err(QuicError::InvalidInput(
                "cannot write read-only unidirectional stream".into(),
            )));
        }
        if sslot.fin_sent {
            return QuicPoll::Ready(Err(QuicError::ConnReset(
                "cannot write after stream finish".into(),
            )));
        }
        if buf.is_empty() {
            return QuicPoll::Ready(Ok(0));
        }
        let cid = sslot.conn_id;
        let stream_id = sslot.stream_id;
        let Some(cslot) = self.conns.get_mut(&cid) else {
            return QuicPoll::Ready(Err(QuicError::ConnReset("connection closed".into())));
        };
        if let Some(err) = &cslot.lost {
            return QuicPoll::Ready(Err(clone_quic_err(err)));
        }
        let outcome = cslot.conn.send_stream(stream_id).write(buf);
        match outcome {
            Ok(n) => {
                self.drive(now);
                self.progress = true;
                QuicPoll::Ready(Ok(n))
            }
            Err(WriteError::Blocked) => {
                self.drive(now);
                QuicPoll::Pending
            }
            Err(WriteError::Stopped(code)) => QuicPoll::Ready(Err(QuicError::ConnReset(format!(
                "stream stopped by peer ({code})"
            )))),
            Err(WriteError::ClosedStream) => {
                QuicPoll::Ready(Err(QuicError::ConnReset("stream already closed".into())))
            }
        }
    }

    pub fn stream_finish(&mut self, sid: usize, now: Instant) -> Result<(), QuicError> {
        let sslot = self
            .streams
            .get_mut(&sid)
            .ok_or_else(|| QuicError::InvalidInput("invalid QUIC stream".into()))?;
        if !sslot.can_write || sslot.fin_sent {
            return Ok(());
        }
        let cid = sslot.conn_id;
        let stream_id = sslot.stream_id;
        sslot.fin_sent = true;
        if let Some(cslot) = self.conns.get_mut(&cid) {
            match cslot.conn.send_stream(stream_id).finish() {
                Ok(()) | Err(FinishError::ClosedStream) => {}
                Err(FinishError::Stopped(code)) => {
                    return Err(QuicError::ConnReset(format!("stream stopped ({code})")));
                }
            }
        }
        self.drive(now);
        Ok(())
    }

    pub fn stream_stop(&mut self, sid: usize, now: Instant) -> Result<(), QuicError> {
        let sslot = self
            .streams
            .get_mut(&sid)
            .ok_or_else(|| QuicError::InvalidInput("invalid QUIC stream".into()))?;
        if !sslot.can_read {
            return Ok(());
        }
        sslot.stopped = true;
        sslot.read_eof = true;
        sslot.pending_read.clear();
        let cid = sslot.conn_id;
        let stream_id = sslot.stream_id;
        if let Some(cslot) = self.conns.get_mut(&cid) {
            let _ = cslot.conn.recv_stream(stream_id).stop(VarInt::from_u32(0));
        }
        self.drive(now);
        Ok(())
    }

    pub fn stream_poll_state(
        &mut self,
        sid: usize,
        now: Instant,
    ) -> Result<(bool, bool, bool), QuicError> {
        self.drive(now);
        let (cid, stream_id, can_read, mut readable, writable, mut need_drive) = {
            let sslot = self
                .streams
                .get(&sid)
                .ok_or_else(|| QuicError::InvalidInput("invalid QUIC stream".into()))?;
            let has_buffered = sslot.pending_offset < sslot.pending_read.len();
            let read_eof = sslot.read_eof || sslot.stopped;
            let writable = sslot.can_write && !sslot.fin_sent;
            (
                sslot.conn_id,
                sslot.stream_id,
                sslot.can_read,
                has_buffered || read_eof,
                writable,
                false,
            )
        };
        let Some(cslot) = self.conns.get_mut(&cid) else {
            return Ok((can_read, false, true));
        };
        let err = cslot.lost.is_some();
        if can_read
            && !readable
            && !err
            && let Ok(mut chunks) = cslot.conn.recv_stream(stream_id).read(true)
        {
            match chunks.next(usize::MAX) {
                Ok(Some(chunk)) => {
                    if let Some(sslot) = self.streams.get_mut(&sid) {
                        sslot.pending_read.extend_from_slice(&chunk.bytes);
                        readable = true;
                    }
                }
                Ok(None) => {
                    if let Some(sslot) = self.streams.get_mut(&sid) {
                        sslot.read_eof = true;
                        readable = true;
                    }
                }
                Err(_) => {}
            }
            need_drive = chunks.finalize().should_transmit();
        }
        if need_drive {
            self.drive(now);
        }
        Ok((can_read && (readable || err), writable && !err, err))
    }

    pub fn send_datagram(
        &mut self,
        cid: usize,
        data: &[u8],
        now: Instant,
    ) -> Result<usize, QuicError> {
        self.drive(now);
        let cslot = self
            .conns
            .get_mut(&cid)
            .ok_or_else(|| QuicError::ConnReset("invalid QUIC connection".into()))?;
        if let Some(err) = &cslot.lost {
            return Err(clone_quic_err(err));
        }
        let n = data.len();
        match cslot
            .conn
            .datagrams()
            .send(Bytes::copy_from_slice(data), true)
        {
            Ok(()) => {
                self.drive(now);
                Ok(n)
            }
            Err(SendDatagramError::TooLarge) => Err(QuicError::InvalidInput(
                "QUIC datagram exceeds peer/MTU limit".into(),
            )),
            Err(SendDatagramError::Blocked(_)) => Err(QuicError::WouldBlock),
            Err(SendDatagramError::Disabled | SendDatagramError::UnsupportedByPeer) => {
                Err(QuicError::InvalidInput("QUIC datagrams unsupported".into()))
            }
        }
    }

    pub fn recv_datagram(&mut self, cid: usize, buf: &mut [u8], now: Instant) -> QuicPoll<usize> {
        self.drive(now);
        let Some(cslot) = self.conns.get_mut(&cid) else {
            return QuicPoll::Ready(Err(QuicError::ConnReset("invalid QUIC connection".into())));
        };
        if let Some(dgram) = cslot.incoming_datagrams.pop_front() {
            let n = dgram.len().min(buf.len());
            buf[..n].copy_from_slice(&dgram[..n]);
            self.progress = true;
            return QuicPoll::Ready(Ok(n));
        }
        if let Some(err) = &cslot.lost {
            return QuicPoll::Ready(Err(clone_quic_err(err)));
        }
        if cslot.closed_by_host {
            return QuicPoll::Ready(Err(QuicError::ConnReset("connection closed".into())));
        }
        QuicPoll::Pending
    }

    pub fn max_datagram_size(&mut self, cid: usize, now: Instant) -> Result<usize, QuicError> {
        self.drive(now);
        let cslot = self
            .conns
            .get_mut(&cid)
            .ok_or_else(|| QuicError::ConnReset("invalid QUIC connection".into()))?;
        Ok(cslot.conn.datagrams().max_size().unwrap_or(0))
    }

    pub fn conn_alpn(&self, cid: usize) -> Result<String, QuicError> {
        self.conns
            .get(&cid)
            .map(|c| c.alpn.clone())
            .ok_or_else(|| QuicError::ConnReset("invalid QUIC connection".into()))
    }

    pub fn conn_peer_addr(&self, cid: usize) -> Result<SocketAddr, QuicError> {
        self.conns
            .get(&cid)
            .map(|c| c.peer_addr)
            .ok_or_else(|| QuicError::ConnReset("invalid QUIC connection".into()))
    }

    pub fn conn_local_addr(&self, cid: usize) -> Result<SocketAddr, QuicError> {
        self.conns
            .get(&cid)
            .map(|c| c.local_addr)
            .ok_or_else(|| QuicError::ConnReset("invalid QUIC connection".into()))
    }

    pub fn listener_local_addr(&self, eid: usize) -> Result<SocketAddr, QuicError> {
        self.endpoints
            .get(&eid)
            .map(|e| e.local_addr)
            .ok_or_else(|| QuicError::InvalidInput("invalid QUIC listener".into()))
    }

    pub fn close_conn(&mut self, cid: usize, error_code: i64, now: Instant) {
        if let Some(cslot) = self.conns.get_mut(&cid)
            && !cslot.closed_by_host
        {
            cslot.closed_by_host = true;
            let code_u32 = u32::try_from(error_code.max(0)).unwrap_or(0);
            cslot
                .conn
                .close(now, VarInt::from_u32(code_u32), Bytes::new());
        }
        self.drive(now);
    }

    pub fn close_stream(&mut self, sid: usize, now: Instant) {
        if let Some(sslot) = self.streams.remove(&sid) {
            if sslot.can_write
                && !sslot.fin_sent
                && let Some(cslot) = self.conns.get_mut(&sslot.conn_id)
            {
                let _ = cslot.conn.send_stream(sslot.stream_id).finish();
            }
            if sslot.can_read
                && !sslot.stopped
                && let Some(cslot) = self.conns.get_mut(&sslot.conn_id)
            {
                let _ = cslot
                    .conn
                    .recv_stream(sslot.stream_id)
                    .stop(VarInt::from_u32(0));
            }
            if let Some(cslot) = self.conns.get_mut(&sslot.conn_id) {
                cslot.stream_ids_to_slot.remove(&sslot.stream_id);
            }
        }
        self.drive(now);
    }

    pub fn close_listener(&mut self, eid: usize) {
        if let Some(ep) = self.endpoints.get_mut(&eid) {
            ep.closed = true;
            ep.pending_accepts.clear();
            if ep.conns_by_handle.is_empty() {
                self.endpoints.remove(&eid);
            }
        }
    }
}

fn clone_quic_err(err: &QuicError) -> QuicError {
    match err {
        QuicError::InvalidInput(s) => QuicError::InvalidInput(s.clone()),
        QuicError::InvalidCertificate(s) => QuicError::InvalidCertificate(s.clone()),
        QuicError::Tls(s) => QuicError::Tls(s.clone()),
        QuicError::ConnRefused => QuicError::ConnRefused,
        QuicError::ConnReset(s) => QuicError::ConnReset(s.clone()),
        QuicError::TimedOut => QuicError::TimedOut,
        QuicError::WouldBlock => QuicError::WouldBlock,
        QuicError::Io(e) => QuicError::Io(io::Error::new(e.kind(), e.to_string())),
    }
}
