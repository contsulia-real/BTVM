use std::collections::{HashMap, VecDeque};
use std::io;
use std::time::Instant;

use quinn_proto::crypto::rustls::HandshakeData;
use quinn_proto::{ConnectionError, DatagramEvent, Dir, Event, StreamEvent};

use crate::QuicError;

use super::{ConnSlot, QuicRuntime, StreamSlot};

pub(super) fn map_conn_error(err: &ConnectionError) -> QuicError {
    match err {
        ConnectionError::TimedOut => QuicError::TimedOut,
        ConnectionError::TransportError(te) => {
            let code = u64::from(te.code);
            if (0x100..=0x1ff).contains(&code) || te.reason.contains("TLS") {
                QuicError::Tls(te.to_string())
            } else {
                QuicError::ConnReset(te.to_string())
            }
        }
        ConnectionError::ConnectionClosed(cc) => {
            let code = u64::from(cc.error_code);
            if (0x100..=0x1ff).contains(&code) {
                QuicError::Tls(cc.to_string())
            } else {
                QuicError::ConnReset(cc.to_string())
            }
        }
        other => QuicError::ConnReset(other.to_string()),
    }
}

impl QuicRuntime {
    pub fn drive(&mut self, now: Instant) -> bool {
        let mut any_work = false;
        for _ in 0..16 {
            let mut round_work = false;
            round_work |= self.flush_all_connections(now);
            round_work |= self.recv_all_endpoints(now);
            round_work |= self.drain_connection_events();
            self.gc_drained_connections();
            if round_work {
                any_work = true;
            } else {
                break;
            }
        }
        if any_work {
            self.progress = true;
        }
        any_work
    }

    fn flush_all_connections(&mut self, now: Instant) -> bool {
        let mut round_work = false;
        let conn_ids: Vec<usize> = self.conns.keys().copied().collect();
        for cid in conn_ids {
            let Some(cslot) = self.conns.get_mut(&cid) else {
                continue;
            };
            if cslot.conn.poll_timeout().is_some_and(|t| t <= now) {
                cslot.conn.handle_timeout(now);
                round_work = true;
            }
            while let Some(ev) = cslot.conn.poll_endpoint_events() {
                if let Some(ep) = self.endpoints.get_mut(&cslot.endpoint_id)
                    && let Some(back) = ep.endpoint.handle_event(cslot.handle, ev)
                {
                    cslot.conn.handle_event(back);
                }
                round_work = true;
            }
            if let Some(ep) = self.endpoints.get(&cslot.endpoint_id) {
                loop {
                    self.tx_scratch.clear();
                    let Some(tr) = cslot.conn.poll_transmit(now, 1, &mut self.tx_scratch) else {
                        break;
                    };
                    let pkt_len = tr.size.min(self.tx_scratch.len());
                    let _ = ep
                        .socket
                        .send_to(&self.tx_scratch[..pkt_len], tr.destination);
                    round_work = true;
                }
            }
        }
        round_work
    }

    fn recv_all_endpoints(&mut self, now: Instant) -> bool {
        let mut round_work = false;
        let ep_ids: Vec<usize> = self.endpoints.keys().copied().collect();
        for eid in ep_ids {
            loop {
                let recv = {
                    let Some(ep) = self.endpoints.get(&eid) else {
                        break;
                    };
                    ep.socket.recv_from(&mut self.rx_scratch)
                };
                match recv {
                    Ok((n, remote)) => {
                        round_work = true;
                        let mut data = bytes::BytesMut::from(&self.rx_scratch[..n]);
                        let event = {
                            let Some(ep) = self.endpoints.get_mut(&eid) else {
                                break;
                            };
                            self.tx_scratch.clear();
                            let ev = ep.endpoint.handle(
                                now,
                                remote,
                                Some(ep.local_addr.ip()),
                                None,
                                data.split(),
                                &mut self.tx_scratch,
                            );
                            if let Some(DatagramEvent::Response(tr)) = &ev {
                                let pkt_len = tr.size.min(self.tx_scratch.len());
                                let _ = ep
                                    .socket
                                    .send_to(&self.tx_scratch[..pkt_len], tr.destination);
                            }
                            ev
                        };
                        self.handle_datagram_event(eid, remote, now, event);
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }
        round_work
    }

    fn handle_datagram_event(
        &mut self,
        eid: usize,
        remote: std::net::SocketAddr,
        now: Instant,
        event: Option<DatagramEvent>,
    ) {
        match event {
            Some(DatagramEvent::ConnectionEvent(ch, cev)) => {
                if let Some(ep) = self.endpoints.get(&eid)
                    && let Some(&cid) = ep.conns_by_handle.get(&ch)
                    && let Some(cslot) = self.conns.get_mut(&cid)
                {
                    cslot.conn.handle_event(cev);
                }
            }
            Some(DatagramEvent::NewConnection(incoming)) => {
                self.tx_scratch.clear();
                let accepted = if let Some(ep) = self.endpoints.get_mut(&eid) {
                    if ep.is_server && !ep.closed {
                        Some(
                            ep.endpoint
                                .accept(incoming, now, &mut self.tx_scratch, None),
                        )
                    } else {
                        let tr = ep.endpoint.refuse(incoming, &mut self.tx_scratch);
                        let pkt_len = tr.size.min(self.tx_scratch.len());
                        let _ = ep
                            .socket
                            .send_to(&self.tx_scratch[..pkt_len], tr.destination);
                        None
                    }
                } else {
                    None
                };
                if let Some(res) = accepted {
                    match res {
                        Ok((handle, conn)) => {
                            let cid = self.alloc_id();
                            let local_addr =
                                self.endpoints.get(&eid).map_or(remote, |ep| ep.local_addr);
                            if let Some(ep) = self.endpoints.get_mut(&eid) {
                                ep.conns_by_handle.insert(handle, cid);
                            }
                            self.conns.insert(
                                cid,
                                ConnSlot {
                                    endpoint_id: eid,
                                    handle,
                                    is_client: false,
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
                        }
                        Err(accept_err) => {
                            if let Some(tr) = accept_err.response
                                && let Some(ep) = self.endpoints.get(&eid)
                            {
                                let pkt_len = tr.size.min(self.tx_scratch.len());
                                let _ = ep
                                    .socket
                                    .send_to(&self.tx_scratch[..pkt_len], tr.destination);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn drain_connection_events(&mut self) -> bool {
        let mut round_work = false;
        let conn_ids: Vec<usize> = self.conns.keys().copied().collect();
        for cid in conn_ids {
            loop {
                let ev = {
                    let Some(cslot) = self.conns.get_mut(&cid) else {
                        break;
                    };
                    cslot.conn.poll()
                };
                let Some(ev) = ev else {
                    break;
                };
                round_work = true;
                match ev {
                    Event::HandshakeDataReady => {
                        if let Some(cslot) = self.conns.get_mut(&cid)
                            && let Some(hs) = cslot.conn.crypto_session().handshake_data()
                            && let Ok(data) = hs.downcast::<HandshakeData>()
                            && let Some(proto) = data.protocol
                        {
                            cslot.alpn = String::from_utf8_lossy(&proto).into_owned();
                        }
                    }
                    Event::Connected => {
                        let enqueue_to_ep = if let Some(cslot) = self.conns.get_mut(&cid) {
                            cslot.connected = true;
                            if cslot.alpn.is_empty()
                                && let Some(hs) = cslot.conn.crypto_session().handshake_data()
                                && let Ok(data) = hs.downcast::<HandshakeData>()
                                && let Some(proto) = data.protocol
                            {
                                cslot.alpn = String::from_utf8_lossy(&proto).into_owned();
                            }
                            if !cslot.is_client && !cslot.enqueued_accept {
                                cslot.enqueued_accept = true;
                                Some(cslot.endpoint_id)
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        if let Some(eid) = enqueue_to_ep
                            && let Some(ep) = self.endpoints.get_mut(&eid)
                            && !ep.closed
                        {
                            ep.pending_accepts.push_back(cid);
                        }
                    }
                    Event::ConnectionLost { reason } => {
                        if let Some(cslot) = self.conns.get_mut(&cid) {
                            cslot.lost.get_or_insert_with(|| map_conn_error(&reason));
                        }
                    }
                    Event::Stream(StreamEvent::Opened { dir }) => {
                        let is_bidi = dir == Dir::Bi;
                        loop {
                            let opened_id = {
                                let Some(cslot) = self.conns.get_mut(&cid) else {
                                    break;
                                };
                                cslot.conn.streams().accept(dir)
                            };
                            let Some(stream_id) = opened_id else {
                                break;
                            };
                            let sid = self.alloc_id();
                            self.streams.insert(
                                sid,
                                StreamSlot {
                                    conn_id: cid,
                                    stream_id,
                                    can_read: true,
                                    can_write: is_bidi,
                                    fin_sent: !is_bidi,
                                    read_eof: false,
                                    stopped: false,
                                    pending_read: Vec::new(),
                                    pending_offset: 0,
                                },
                            );
                            if let Some(cslot) = self.conns.get_mut(&cid) {
                                cslot.stream_ids_to_slot.insert(stream_id, sid);
                                cslot.incoming_streams.push_back((sid, is_bidi));
                            }
                        }
                    }
                    Event::DatagramReceived => {
                        if let Some(cslot) = self.conns.get_mut(&cid) {
                            while let Some(dgram) = cslot.conn.datagrams().recv() {
                                cslot.incoming_datagrams.push_back(dgram.to_vec());
                            }
                        }
                    }
                    Event::Stream(_) | Event::DatagramsUnblocked => {}
                }
            }
        }
        round_work
    }

    fn gc_drained_connections(&mut self) {
        let to_gc: Vec<usize> = self
            .conns
            .iter()
            .filter(|(_, c)| c.closed_by_host && c.conn.is_drained())
            .map(|(&cid, _)| cid)
            .collect();
        for cid in to_gc {
            if let Some(cslot) = self.conns.remove(&cid)
                && let Some(ep) = self.endpoints.get_mut(&cslot.endpoint_id)
            {
                ep.conns_by_handle.remove(&cslot.handle);
                let remove_ep = !ep.is_server && ep.conns_by_handle.is_empty();
                if remove_ep {
                    self.endpoints.remove(&cslot.endpoint_id);
                }
            }
        }
    }
}
