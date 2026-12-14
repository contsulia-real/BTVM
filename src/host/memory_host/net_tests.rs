use super::net::{EPHEMERAL_PORT_START, MemNetPollTarget, MemoryNet};
use crate::host::{IoOpOutcome, SysError};
use crate::net::{NET_CTL_SHUTDOWN, POLL_READ, POLL_WRITE, PollEntry};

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
}
