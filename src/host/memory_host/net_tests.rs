use super::net::{EPHEMERAL_PORT_START, MemNetPollTarget, MemoryNet};
use super::quic::MemoryQuic;
use crate::host::{IoOpOutcome, SysError};
use crate::net::{
    NET_CTL_PEER_ADDR, NET_CTL_SET_BROADCAST, NET_CTL_SHUTDOWN, POLL_READ, POLL_WRITE, PollEntry,
    QUIC_CTL_ALPN, QUIC_CTL_MAX_DATAGRAM_SIZE,
};

#[test]
fn memory_net_tcp_udp_poll_resolve_unit_tests() {
    let mut net = MemoryNet::new();
    net.add_dns_record("unit.test", vec!["127.0.0.1".into()]);
    assert_eq!(net.resolve_host("unit.test"), Ok(vec!["127.0.0.1".into()]));
    assert_eq!(net.resolve_host("missing.test"), Err(SysError::Enoent));

    // TCP listen, duplicate bind -> EADDRINUSE, connect -> ECONNREFUSED on unbound port
    let (lid, port) = net.tcp_listen("127.0.0.1:0").unwrap();
    assert!(port >= EPHEMERAL_PORT_START);
    let addr = format!("127.0.0.1:{port}");
    assert_eq!(net.tcp_listen(&addr), Err(SysError::Eaddrinuse));
    assert_eq!(net.tcp_connect("127.0.0.1:1"), Err(SysError::Econnrefused));

    // Connect, poll listener, accept, write, read, half-close EOF
    let cli_id = net.tcp_connect(&addr).unwrap();
    let mut poll_entries = [PollEntry {
        fd: 0,
        events: POLL_READ,
        revents: 0,
    }];
    assert_eq!(
        net.poll(&[MemNetPollTarget::TcpListener(lid)], &mut poll_entries, 0),
        IoOpOutcome::Ready(Ok(1))
    );
    assert_eq!(poll_entries[0].revents, POLL_READ);

    let IoOpOutcome::Ready(Ok((srv_id, _peer))) = net.tcp_accept(lid, 0) else {
        panic!("expected ready accept");
    };
    assert_eq!(net.tcp_write(cli_id, b"abc"), IoOpOutcome::Ready(Ok(3)));

    let mut spoll = [PollEntry {
        fd: 0,
        events: POLL_READ | POLL_WRITE,
        revents: 0,
    }];
    assert_eq!(
        net.poll(&[MemNetPollTarget::TcpStream(srv_id)], &mut spoll, 0),
        IoOpOutcome::Ready(Ok(1))
    );
    assert_eq!(spoll[0].revents, POLL_READ | POLL_WRITE);

    let mut buf = [0u8; 8];
    assert_eq!(net.tcp_read(srv_id, &mut buf), IoOpOutcome::Ready(Ok(3)));
    assert_eq!(&buf[..3], b"abc");

    net.ctl_stream(cli_id, NET_CTL_SHUTDOWN, 1).unwrap();
    assert_eq!(net.tcp_read(srv_id, &mut buf), IoOpOutcome::Ready(Ok(0)));
    assert_eq!(
        net.tcp_write(cli_id, b"x"),
        IoOpOutcome::Ready(Err(SysError::Econnreset))
    );

    // UDP bind & sendto/recvfrom
    let (u1, _) = net.udp_bind("127.0.0.1:0").unwrap();
    let (u2, u2_port) = net.udp_bind("127.0.0.1:0").unwrap();
    let u2_addr = format!("127.0.0.1:{u2_port}");
    assert_eq!(net.udp_sendto(u1, &u2_addr, b"hi"), Ok(2));
    let IoOpOutcome::Ready(Ok((n, _))) = net.udp_recvfrom(u2, &mut buf, 0) else {
        panic!("expected udp datagram");
    };
    assert_eq!((n, &buf[..n]), (2, &b"hi"[..]));

    // TLS upgrade in MemoryNet: rejected SNI -> Etls, valid upgrade -> Ok, double upgrade -> Einval
    let tls_cli = net.tcp_connect(&addr).unwrap();
    net.reject_tls_sni("bad.test");
    assert_eq!(net.tls_upgrade(tls_cli, "bad.test"), Err(SysError::Etls));
    assert_eq!(net.tls_upgrade(tls_cli, "good.test"), Ok(()));
    assert_eq!(net.tls_upgrade(tls_cli, "good.test"), Err(SysError::Einval));

    // UDP broadcast + connected peer read/write
    net.ctl_udp(u1, NET_CTL_SET_BROADCAST, 1).unwrap();
    assert_eq!(
        net.ctl_udp(u1, NET_CTL_PEER_ADDR, 0),
        Err(SysError::Enotconn)
    );
    net.udp_connect(u1, &u2_addr).unwrap();
    assert_eq!(
        net.ctl_udp(u1, NET_CTL_PEER_ADDR, 0),
        Ok(crate::net::NetCtlResult::Addr(u2_addr.clone()))
    );
    assert_eq!(net.udp_write(u1, b"conn-msg"), IoOpOutcome::Ready(Ok(8)));
    assert_eq!(net.udp_sendto(u2, "127.0.0.1:49152", b"noise"), Ok(5));
    let crate::net::NetCtlResult::Addr(u1_addr) =
        net.ctl_udp(u1, crate::net::NET_CTL_LOCAL_ADDR, 0).unwrap()
    else {
        unreachable!();
    };
    net.udp_connect(u2, &u1_addr).unwrap();
    assert_eq!(net.udp_read(u2, &mut buf), IoOpOutcome::Ready(Ok(8)));
    assert_eq!(&buf[..8], b"conn-msg");

    // MemoryQuic: listen/connect/accept, ALPN + SNI checks, bidi/uni streams, datagrams, poll
    let mut quic = MemoryQuic::new();
    let (qlid, qport) = quic.listen(&net, "127.0.0.1:0", "h3,btvm/1").unwrap();
    let qaddr = format!("127.0.0.1:{qport}");
    assert_eq!(
        quic.connect(&net, &qaddr, "bad.test", "h3"),
        Err(SysError::Etls)
    );
    assert_eq!(
        quic.connect(&net, &qaddr, "good.test", "unknown"),
        Err(SysError::Etls)
    );
    let qcli = quic
        .connect(&net, &qaddr, "good.test", "btvm/1,other")
        .unwrap();
    assert_eq!(
        quic.ctl_conn(qcli, QUIC_CTL_ALPN, 0),
        Ok(crate::net::QuicCtlResult::Text("btvm/1".to_string()))
    );
    let IoOpOutcome::Ready(Ok((qsrv, _peer))) = quic.accept(qlid, 0) else {
        panic!("expected accepted QUIC conn");
    };
    let s_bi = quic.open_stream(qcli, true).unwrap();
    assert_eq!(
        quic.stream_write(s_bi, b"q-ping"),
        IoOpOutcome::Ready(Ok(6))
    );
    let IoOpOutcome::Ready(Ok((s_srv, true))) = quic.accept_stream(qsrv, 0) else {
        panic!("expected accepted bidi QUIC stream");
    };
    assert_eq!(quic.poll_stream_state(s_srv), Ok((true, true, false)));
    assert_eq!(quic.stream_read(s_srv, &mut buf), IoOpOutcome::Ready(Ok(6)));
    assert_eq!(&buf[..6], b"q-ping");

    let s_uni = quic.open_stream(qcli, false).unwrap();
    assert_eq!(
        quic.stream_read(s_uni, &mut buf),
        IoOpOutcome::Ready(Err(SysError::Ebadf))
    );
    assert_eq!(quic.stream_write(s_uni, b"uni"), IoOpOutcome::Ready(Ok(3)));
    quic.ctl_stream(s_uni, NET_CTL_SHUTDOWN, 1).unwrap();
    let IoOpOutcome::Ready(Ok((s_uni_srv, false))) = quic.accept_stream(qsrv, 0) else {
        panic!("expected accepted uni QUIC stream");
    };
    assert_eq!(
        quic.stream_write(s_uni_srv, b"nope"),
        IoOpOutcome::Ready(Err(SysError::Ebadf))
    );
    assert_eq!(
        quic.stream_read(s_uni_srv, &mut buf),
        IoOpOutcome::Ready(Ok(3))
    );
    assert_eq!(&buf[..3], b"uni");
    assert_eq!(
        quic.stream_read(s_uni_srv, &mut buf),
        IoOpOutcome::Ready(Ok(0))
    );

    assert!(matches!(
        quic.ctl_conn(qcli, QUIC_CTL_MAX_DATAGRAM_SIZE, 0),
        Ok(crate::net::QuicCtlResult::Value(v)) if v >= 1200
    ));
    assert_eq!(quic.send_datagram(qcli, b"dgram"), Ok(5));
    assert_eq!(
        quic.recv_datagram(qsrv, &mut buf, 0),
        IoOpOutcome::Ready(Ok(5))
    );
    assert_eq!(&buf[..5], b"dgram");
}
