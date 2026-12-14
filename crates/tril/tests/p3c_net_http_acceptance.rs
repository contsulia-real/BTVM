//! P3-C acceptance tests: Tril `std.net` & `std.http` in both source and precompiled `std.tlib` modes.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use btvm::host::MemoryHost;
use btvm::tef::TefProgram;
use btvm::vm::{ExecState, ScheduleMode, Vm};
use tasm::tlib::TlibArchive;
use tril::stdlib::load_or_build_std_tlib;
use tril::{build_simple_package_graph, compile_file_to_tef_bytes_with_packages};

const MODES: [ScheduleMode; 2] = [ScheduleMode::RoundRobin, ScheduleMode::BankParallel];

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = env::temp_dir().join(format!("btvm_p3c_net_{tag}_{nanos}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn compile_both_modes(
    tag: &str,
    src: &str,
    std_tlib: Arc<TlibArchive>,
) -> (TefProgram, TefProgram) {
    let dir = temp_dir(tag);
    let main_path = dir.join("main.tril");
    fs::write(&main_path, src).unwrap();

    let src_graph = build_simple_package_graph(dir.clone(), &[]);
    let tlib_graph = build_simple_package_graph(dir.clone(), &[]).with_std_tlib(std_tlib);

    let src_bytes = compile_file_to_tef_bytes_with_packages(&main_path, &src_graph)
        .unwrap_or_else(|e| panic!("source compile failed: {e}"));
    let tlib_bytes = compile_file_to_tef_bytes_with_packages(&main_path, &tlib_graph)
        .unwrap_or_else(|e| panic!("std.tlib compile failed: {e}"));

    let _ = fs::remove_dir_all(&dir);
    (
        TefProgram::from_bytes(&src_bytes).unwrap(),
        TefProgram::from_bytes(&tlib_bytes).unwrap(),
    )
}

fn run_on_memory_net(prog: &TefProgram, mode: ScheduleMode) -> i64 {
    let mut host = MemoryHost::new();
    host.allow_net_rules(vec!["net:all".to_string()]).unwrap();
    host.add_dns_record("service.local", vec!["127.0.0.1".to_string()]);
    host.add_dns_record("good.test", vec!["127.0.0.1".to_string()]);
    host.add_dns_record("bad.test", vec!["127.0.0.1".to_string()]);
    host.add_dns_record("a.test", vec!["127.0.0.1".to_string()]);
    host.add_dns_record("b.test", vec!["127.0.0.1".to_string()]);
    host.reject_tls_sni("bad.test");
    let mut vm = Vm::load_with_host(prog, Box::new(host)).unwrap();
    vm.set_schedule_mode(mode);
    let state = vm.run();
    assert_eq!(state, ExecState::Halted, "fault: {:?}", vm.fault());
    if vm.any_faulted() {
        for (idx, c) in vm.controllers().iter().enumerate() {
            eprintln!(
                "controller {idx}: state={:?}, fault={:?}",
                c.exec_state(),
                c.fault()
            );
        }
        panic!("any_faulted triggered (exit_code={:?})", vm.exit_code());
    }
    vm.exit_code().unwrap_or(0)
}

#[test]
fn std_net_tcp_udp_poll_resolve_and_trits_both_modes() {
    let src = r#"
use std.io
use std.net.{POLL_READ, POLL_WRITE, PollFd, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket, poll, resolve}
use std.parallel.{JoinOutcome, Scope, Task}
use std.sys

struct ClientTask : Task {
    val addr: string

    func run(var self) -> i27 {
        match TcpStream.connect(self.addr) {
            Ok(s) -> {
                var stream = move s
                val _nd = stream.set_nodelay(true)
                val _la = stream.local_addr()
                val _pa = stream.peer_addr()
                val _w = stream.write_str("hello-tcp")
                match stream.read_str(32) {
                    Ok(reply) -> {
                        if reply != "echo:hello-tcp" {
                            return 10
                        }
                    }
                    Err(_e) -> return 11
                }
                var trits = list<trit>.new()
                trits.push(0t+)
                trits.push(0t-)
                trits.push(0t0)
                trits.push(0t+)
                trits.push(0t-)
                match stream.write_trits(trits) {
                    Ok(n) -> {
                        if n != 5 {
                            return 12
                        }
                    }
                    Err(_e) -> return 13
                }
                val _sh = stream.shutdown(Shutdown.Write)
                val _cl = stream.close()
                return 0
            }
            Err(_e) -> return 14
        }
    }
}

func main() -> Result<i27, Error> {
    val sa = SocketAddr.parse("127.0.0.1:8080")?
    if sa.host != "127.0.0.1" or sa.port != 8080 or sa.to_string() != "127.0.0.1:8080" {
        return Ok(1)
    }

    val ips = resolve("localhost")?
    if ips.len() == 0 {
        return Ok(2)
    }

    var listener = TcpListener.bind("127.0.0.1:0")?
    val addr = listener.local_addr()?

    var task = ClientTask { addr: addr }
    var sc = Scope.new()
    sc.spawn(task as var Task)?

    var (srv_stream, peer) = listener.accept()?
    if peer.len() == 0 {
        return Ok(3)
    }
    var pfds = list<PollFd>.new()
    pfds.push(PollFd.new(srv_stream.raw_fd(), POLL_READ))
    val ready = poll(pfds, 5000)?
    if ready < 1 or !pfds[0].is_readable() {
        return Ok(4)
    }
    var wpfds = list<PollFd>.new()
    wpfds.push(PollFd.new(srv_stream.raw_fd(), POLL_WRITE))
    val wready = poll(wpfds, 0)?
    if wready < 1 or !wpfds[0].is_writable() {
        return Ok(4)
    }
    val req = srv_stream.read_str(64)?
    if req != "hello-tcp" {
        return Ok(5)
    }
    srv_stream.write_str("echo:${req}")?
    val rx_trits = srv_stream.read_trits(5)?
    if rx_trits.len() != 5 or rx_trits[0] != 0t+ or rx_trits[1] != 0t- {
        return Ok(6)
    }
    val eof = srv_stream.read_bytes(16)?
    if eof.len() != 0 {
        return Ok(7)
    }
    srv_stream.close()?
    listener.close()?

    val outcomes = sc.join_all()?
    match outcomes[0] {
        JoinOutcome.Completed(code) -> {
            if code != 0 {
                return Ok(8)
            }
        }
        JoinOutcome.Faulted -> return Ok(8)
    }

    // UDP byte + trit roundtrip
    var u1 = UdpSocket.bind("127.0.0.1:0")?
    var u2 = UdpSocket.bind("127.0.0.1:0")?
    val u2_addr = u2.local_addr()?
    val sent_s = u1.send_str_to(u2_addr, "ping-udp")?
    if sent_s != 8 {
        return Ok(9)
    }
    val (ubytes, _upeer) = u2.recv_from(64, 5000)?
    if ubytes.len() != 8 {
        return Ok(10)
    }
    var utx = list<trit>.new()
    utx.push(0t-)
    utx.push(0t0)
    utx.push(0t+)
    utx.push(0t+)
    utx.push(0t-)
    val sent_t = u1.send_trits_to(u2_addr, utx)?
    if sent_t != 5 {
        return Ok(11)
    }
    val (urx, _upeer2) = u2.recv_trits_from(5, 5000)?
    if urx.len() != 5 or urx[0] != 0t- or urx[2] != 0t+ {
        return Ok(12)
    }
    u1.close()?
    u2.close()?
    return Ok(0)
}
"#;
    let std_tlib = load_or_build_std_tlib(None).expect("std.tlib");
    let (src_prog, tlib_prog) = compile_both_modes("std_net", src, std_tlib);

    for prog in [&src_prog, &tlib_prog] {
        for mode in MODES {
            assert_eq!(run_on_memory_net(prog, mode), 0);
        }
    }
}

#[test]
fn std_http_client_server_https_redirects_keepalive_and_chunked() {
    let src = r#"
use std.http.{Client, Headers, Server, Session, Url, get, post}
use std.json
use std.net.TcpListener
use std.option.Option
use std.parallel.{JoinOutcome, Scope, Task}
use std.sys

struct HttpClientTask : Task {
    val base_url: string
    val port: i27

    func run(var self) -> i27 {
        match get("${self.base_url}/hello?name=btvm") {
            Ok(resp) -> {
                if !resp.is_success() or resp.status != 200 or resp.body != "hello:btvm" {
                    return 20
                }
            }
            Err(_e) -> return 21
        }
        match post("${self.base_url}/echo", "payload-123") {
            Ok(resp) -> {
                if resp.status != 201 {
                    return 22
                }
                match resp.json_body() {
                    Ok(jv) -> {
                        match jv.get("echo") {
                            Option.Some(ev) -> {
                                if ev.as_str().unwrap_or("") != "payload-123" {
                                    return 23
                                }
                            }
                            Option.None -> return 24
                        }
                    }
                    Err(_e) -> return 25
                }
            }
            Err(_e) -> return 26
        }
        // MemoryNet HTTPS upgrade: bad.test rejected with ETLS (-18), good.test succeeds.
        match get("https://bad.test:${self.port}/fail") {
            Ok(_r) -> return 27
            Err(e) -> {
                if e.code != sys.ETLS {
                    return 28
                }
            }
        }
        match get("https://good.test:${self.port}/tls") {
            Ok(resp) -> {
                if resp.status != 200 or resp.body != "tls-ok" {
                    return 29
                }
            }
            Err(_e) -> return 30
        }
        return 0
    }
}

struct RedirectKeepAliveClient : Task {
    val port: i27

    func run(var self) -> i27 {
        // 1. no_redirects returns raw 302.
        match Client.new().no_redirects().get("http://a.test:${self.port}/start") {
            Ok(r) -> {
                if r.status != 302 {
                    return 40
                }
            }
            Err(_e) -> return 41
        }
        // 2. 303 POST -> GET across origin strips Authorization.
        var auth_h = Headers.new()
        match auth_h.set("Authorization", "Bearer secret") {
            Ok -> {}
            Err(_e) -> return 42
        }
        match Client.new().request("POST", "http://a.test:${self.port}/start", auth_h, "post-body") {
            Ok(r) -> {
                if r.status != 200 or r.body != "GET:noauth:" {
                    return 43
                }
            }
            Err(_e) -> return 44
        }
        // 3. Session reuses one Keep-Alive ServerConn across two requests.
        var sess = Session.new()
        match sess.get("http://a.test:${self.port}/ka1") {
            Ok(r1) -> {
                if r1.body != "ka:1" or !sess.is_connected() {
                    return 45
                }
            }
            Err(_e) -> return 46
        }
        match sess.post("http://a.test:${self.port}/ka2", "two") {
            Ok(r2) -> {
                if r2.body != "ka:two" {
                    return 47
                }
            }
            Err(_e) -> return 48
        }
        val _c = sess.close()
        return 0
    }
}

func main() -> Result<i27, Error> {
    val u = Url.parse("http://localhost:8080/items?page=2")?
    if u.scheme != "http" or u.host != "localhost" or u.port != 8080 or u.path != "/items" or u.query != "page=2" {
        return Ok(1)
    }
    var h = Headers.new()
    h.set("Content-Type", "application/json")?
    if h.get("content-type").unwrap_or("") != "application/json" {
        return Ok(2)
    }

    var srv = Server.bind("127.0.0.1:0")?
    val port = srv.local_port()
    val base = "http://${srv.local_addr()?}"

    var task = HttpClientTask { base_url: base, port: port }
    var sc = Scope.new()
    sc.spawn(task as var Task)?

    // 1. Handle GET /hello?name=btvm
    var (req1, mut_w1) = srv.accept()?
    if req1.method != "GET" or req1.path != "/hello" or req1.query != "name=btvm" {
        return Ok(5)
    }
    mut_w1.respond(200, "text/plain", "hello:btvm")?

    // 2. Handle POST /echo with JSON response
    var (req2, mut_w2) = srv.accept()?
    if req2.method != "POST" or req2.path != "/echo" or req2.body != "payload-123" {
        return Ok(6)
    }
    val json_obj = json.parse("{\"echo\":\"${req2.body}\"}")?
    mut_w2.respond_json(201, json_obj)?

    // 3. Drain aborted bad.test TCP socket, then handle HTTPS request (good.test)
    match srv.accept() {
        Ok(pair) -> {
            val (_bs, mut_bw) = pair
            val _c = mut_bw.respond(500, "text/plain", "unexpected")
        }
        Err(_e) -> {}
    }
    var (req3, mut_w3) = srv.accept()?
    if req3.path != "/tls" {
        return Ok(9)
    }
    mut_w3.respond(200, "text/plain", "tls-ok")?

    val outcomes1 = sc.join_all()?
    match outcomes1[0] {
        JoinOutcome.Completed(code) -> {
            if code != 0 {
                return Ok(7)
            }
        }
        JoinOutcome.Faulted -> return Ok(7)
    }

    // 4. Redirect & Session Keep-Alive checks
    var rtask = RedirectKeepAliveClient { port: port }
    var sc_r = Scope.new()
    sc_r.spawn(rtask as var Task)?

    // 4a. no_redirects 302
    var (_rr1, rw1) = srv.accept()?
    var rh1 = Headers.new()
    rh1.set("Location", "http://b.test:${port}/final")?
    rw1.respond_with_headers(302, rh1, "")?

    // 4b. 303 cross-origin POST -> GET redirect
    var (rr2, rw2) = srv.accept()?
    if rr2.method != "POST" or rr2.headers.get("authorization").unwrap_or("") != "Bearer secret" {
        return Ok(10)
    }
    var rh2 = Headers.new()
    rh2.set("Location", "http://b.test:${port}/final")?
    rw2.respond_with_headers(303, rh2, "")?

    var (rr3, rw3) = srv.accept()?
    val auth_after = if rr3.headers.contains("authorization") { "hasauth" } else { "noauth" }
    rw3.respond(200, "text/plain", "${rr3.method}:${auth_after}:${rr3.body}")?

    // 4c. Keep-Alive ServerConn serves BOTH requests on a SINGLE accepted connection!
    var ka_conn = srv.accept_conn()?
    match ka_conn.read_request()? {
        Option.None -> return Ok(11)
        Option.Some(kreq1) -> {
            if kreq1.path != "/ka1" {
                return Ok(12)
            }
            ka_conn.respond(200, Headers.new(), "ka:1", true)?
        }
    }

    match ka_conn.read_request()? {
        Option.None -> return Ok(13)
        Option.Some(kreq2) -> {
            if kreq2.method != "POST" or kreq2.path != "/ka2" or kreq2.body != "two" {
                return Ok(14)
            }
            ka_conn.respond(200, Headers.new(), "ka:two", false)?
        }
    }

    srv.close()?
    val outcomes_r = sc_r.join_all()?
    match outcomes_r[0] {
        JoinOutcome.Completed(code) -> {
            if code != 0 {
                return Ok(15)
            }
        }
        JoinOutcome.Faulted -> return Ok(15)
    }

    // 5. Chunked Transfer-Encoding decode test with raw TcpListener
    var raw_lst = TcpListener.bind("127.0.0.1:0")?
    val raw_url = "http://${raw_lst.local_addr()?}/chunked"
    var task2 = RawChunkedClient { url: raw_url }
    var sc2 = Scope.new()
    sc2.spawn(task2 as var Task)?
    var (s, _p) = raw_lst.accept()?
    val _r = s.read_str(256)?
    s.write_str("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n")?
    s.close()?
    raw_lst.close()?
    val outcomes2 = sc2.join_all()?
    match outcomes2[0] {
        JoinOutcome.Completed(code) -> {
            if code != 0 {
                return Ok(8)
            }
        }
        JoinOutcome.Faulted -> return Ok(8)
    }
    return Ok(0)
}

struct RawChunkedClient : Task {
    val url: string

    func run(var self) -> i27 {
        match get(self.url) {
            Ok(resp) -> {
                if resp.status != 200 or resp.body != "hello world" {
                    return 30
                }
                return 0
            }
            Err(_e) -> return 31
        }
    }
}
"#;
    let std_tlib = load_or_build_std_tlib(None).expect("std.tlib");
    let (src_prog, tlib_prog) = compile_both_modes("std_http", src, std_tlib);

    for prog in [&src_prog, &tlib_prog] {
        for mode in MODES {
            assert_eq!(run_on_memory_net(prog, mode), 0);
        }
    }
}

#[test]
fn std_url_and_ws_rfc6455_both_modes() {
    let src = r#"
use std.option.Option
use std.net.TcpListener
use std.parallel.{JoinOutcome, Scope, Task}
use std.sys
use std.url.{QueryParams, Url, decode_component, decode_form_component, encode_component}
use std.ws.{WebSocket, accept_key}

struct WsClientTask : Task {
    val port: i27

    func run_inner(var self) -> Result<i27, Error> {
        // Rejected SNI -> ETLS
        match WebSocket.connect("wss://bad.test:${self.port}/chat") {
            Ok(_w) -> return Ok(20)
            Err(e) -> {
                if e.code != sys.ETLS {
                    return Ok(21)
                }
            }
        }
        // ws:// echo
        var ws1 = WebSocket.connect("ws://good.test:${self.port}/ws1?room=alpha")?
        ws1.send_text("hello-ws")?
        val m1 = ws1.recv()?
        if !m1.is_text() or m1.text != "echo:hello-ws" {
            return Ok(25)
        }
        // Binary 300-byte (16-bit extended payload len)
        var bin = list<i9>.with_capacity(300)?
        var i: i27 = 0
        while i < 300 {
            bin.try_push(((i * 7 + 3) % 256) to i9)?
            i += 1
        }
        ws1.send_binary(bin)?
        val m2 = ws1.recv()?
        if !m2.is_binary() or m2.data.len() != 300 or m2.data[299] != bin[299] {
            return Ok(28)
        }
        // Expect server Ping auto-Pong, followed by server text "after-ping"
        val m3 = ws1.recv()?
        if !m3.is_text() or m3.text != "after-ping" {
            return Ok(30)
        }
        ws1.close()?

        // wss:// roundtrip
        var ws2 = WebSocket.connect("wss://good.test:${self.port}/secure")?
        ws2.send_text("wss-hi")?
        val m4 = ws2.recv()?
        if m4.text != "sec:wss-hi" {
            return Ok(33)
        }
        ws2.close()?
        return Ok(0)
    }

    func run(var self) -> i27 {
        return match self.run_inner() {
            Ok(code) -> code,
            Err(_e) -> 99
        }
    }
}

func main() -> Result<i27, Error> {
    // 1. std.url tests
    val u1 = Url.parse("wss://[::1]:8443/stream?v=1#frag")?
    if u1.scheme != "wss" or u1.host != "::1" or u1.port != 8443 or u1.path != "/stream" or u1.query != "v=1" or !u1.is_tls() {
        return Ok(1)
    }
    val u2 = Url.parse("https://example.com/a/b/page?x=1")?.resolve("../next?y=2#h")?
    if u2.to_string() != "https://example.com/a/next?y=2" {
        return Ok(2)
    }
    if encode_component("a b/c+1")? != "a%20b%2Fc%2B1" {
        return Ok(3)
    }
    if decode_component("a%20b%2Fc%2B1")? != "a b/c+1" {
        return Ok(4)
    }
    if decode_form_component("hi+there%21")? != "hi there!" {
        return Ok(5)
    }
    var qp = QueryParams.parse("k1=one&k2=a+b")?
    qp.set("k3", "x y")?
    if qp.get("k2").unwrap_or("") != "a b" or qp.encode()? != "k1=one&k2=a%20b&k3=x%20y" {
        return Ok(6)
    }

    // 2. RFC 6455 Sec-WebSocket-Accept exact test vector
    if accept_key("dGhlIHNhbXBsZSBub25jZQ==")? != "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=" {
        return Ok(7)
    }

    // 3. ws:// & wss:// loopback server + client test
    var lst = TcpListener.bind("127.0.0.1:0")?
    val port = lst.local_port()
    var task = WsClientTask { port: port }
    var sc = Scope.new()
    sc.spawn(task as var Task)?

    // Drain aborted bad.test socket before ws1 (ws://good.test)
    var (bad_s, _bp) = lst.accept()?
    match WebSocket.accept(move bad_s) {
        Ok(_w) -> return Ok(12)
        Err(_e) -> {}
    }

    var (s1, _p1) = lst.accept()?
    var (srv1, target1) = WebSocket.accept(move s1)?
    if target1 != "/ws1?room=alpha" {
        return Ok(8)
    }
    val rm1 = srv1.recv()?
    srv1.send_text("echo:${rm1.text}")?
    val rm2 = srv1.recv()?
    srv1.send_binary(rm2.data)?

    // Server sends Ping with payload [42]; client recv() must auto-reply Pong [42].
    var pdata = list<i9>.new()
    pdata.try_push(42 to i9)?
    srv1.send_ping(pdata)?
    srv1.send_text("after-ping")?
    val close_m = srv1.recv()?
    if !close_m.is_close() {
        return Ok(9)
    }

    var (s2, _p2) = lst.accept()?
    var (srv2, target2) = WebSocket.accept(move s2)?
    if target2 != "/secure" {
        return Ok(10)
    }
    val sm1 = srv2.recv()?
    srv2.send_text("sec:${sm1.text}")?
    val _cm2 = srv2.recv()?

    lst.close()?
    val outcomes = sc.join_all()?
    match outcomes[0] {
        JoinOutcome.Completed(code) -> {
            if code != 0 {
                return Ok(11)
            }
        }
        JoinOutcome.Faulted -> return Ok(11)
    }
    return Ok(0)
}
"#;
    let std_tlib = load_or_build_std_tlib(None).expect("std.tlib");
    let (src_prog, tlib_prog) = compile_both_modes("std_url_ws", src, std_tlib);

    for prog in [&src_prog, &tlib_prog] {
        for mode in MODES {
            assert_eq!(run_on_memory_net(prog, mode), 0);
        }
    }
}

#[test]
fn std_udp_options_and_quic_both_modes() {
    let src = r#"
use std.net.{POLL_READ, POLL_WRITE, PollFd, UdpSocket, poll}
use std.parallel.{JoinOutcome, Scope, Task}
use std.quic.{QuicConn, QuicServer}
use std.sys

struct QuicClientTask : Task {
    val port: i27

    func run_inner(var self) -> Result<i27, Error> {
        val bad_addr = "bad.test:${self.port}"
        match QuicConn.connect_timeout(bad_addr, "bad.test", "btvm/1", 2000) {
            Ok(_c) -> return Ok(10)
            Err(e) -> {
                if e.code != sys.ETLS {
                    return Ok(11)
                }
            }
        }

        val addr = "good.test:${self.port}"
        match QuicConn.connect_timeout(addr, "good.test", "wrong-alpn", 2000) {
            Ok(_c) -> return Ok(12)
            Err(e) -> {
                if e.code != sys.ETLS {
                    return Ok(13)
                }
            }
        }

        var conn = QuicConn.connect_timeout(addr, "good.test", "h3,btvm/1", 5000)?
        if conn.alpn()? != "btvm/1" {
            return Ok(14)
        }
        if conn.max_datagram_size()? < 1000 {
            return Ok(15)
        }

        var bi = conn.open_bi()?
        if !bi.is_bidi() {
            return Ok(16)
        }
        bi.write_str("hello-quic")?
        val echo = bi.read_str(64)?
        if echo != "srv:hello-quic" {
            return Ok(17)
        }
        bi.finish()?
        bi.close()?

        var uni = conn.open_uni()?
        if uni.is_bidi() {
            return Ok(18)
        }
        var trits = list<trit>.new()
        trits.push(0t+)
        trits.push(0t0)
        trits.push(0t-)
        trits.push(0t+)
        trits.push(0t+)
        val wt = uni.write_trits(trits)?
        if wt != 5 {
            return Ok(19)
        }
        uni.finish()?
        uni.close()?

        conn.send_datagram_str("dg-ping")?
        val dg_reply = conn.recv_datagram_str(64, 5000)?
        if dg_reply != "dg-pong" {
            return Ok(20)
        }

        conn.send_trit_datagram(trits)?
        val dg_trits = conn.recv_trit_datagram(5, 5000)?
        if dg_trits.len() != 5 or dg_trits[0] != 0t+ or dg_trits[2] != 0t- {
            return Ok(21)
        }
        conn.close()?
        return Ok(0)
    }

    func run(var self) -> i27 {
        return match self.run_inner() {
            Ok(code) -> code,
            Err(_e) -> 99
        }
    }
}

func main() -> Result<i27, Error> {
    // 1. UDP connected mode & broadcast/timeout options
    var u1 = UdpSocket.bind("127.0.0.1:0")?
    var u2 = UdpSocket.bind("127.0.0.1:0")?
    u1.set_broadcast(true)?
    u1.set_read_timeout(2000)?
    u1.set_write_timeout(2000)?
    u2.set_read_timeout(2000)?
    val u1_addr = u1.local_addr()?
    val u2_addr = u2.local_addr()?
    u1.connect(u2_addr)?
    if u1.peer_addr()? != u2_addr {
        return Ok(1)
    }
    val sent = u1.send_str("udp-conn-hi")?
    if sent != 11 {
        return Ok(2)
    }
    val (got_msg, from_peer) = u2.recv_str_from(64, 2000)?
    if got_msg != "udp-conn-hi" or from_peer != u1_addr {
        return Ok(3)
    }
    u2.connect(u1_addr)?
    u2.send_str("udp-conn-back")?
    val back = u1.recv_str(64)?
    if back != "udp-conn-back" {
        return Ok(4)
    }
    u1.close()?
    u2.close()?

    // 2. QUIC multi-controller client/server over MemoryHost
    var srv = QuicServer.bind_mem("127.0.0.1:0", "btvm/1")?
    val port = srv.local_port()
    var task = QuicClientTask { port: port }
    var sc = Scope.new()
    sc.spawn(task as var Task)?

    var (conn, peer) = srv.accept_timeout(5000)?
    if peer.len() == 0 or conn.alpn()? != "btvm/1" {
        return Ok(5)
    }

    var s_bi = conn.accept_stream_timeout(5000)?
    if !s_bi.is_bidi() {
        return Ok(6)
    }
    var pfds = list<PollFd>.new()
    pfds.push(PollFd.new(s_bi.raw_fd(), POLL_READ))
    val nready = poll(pfds, 5000)?
    if nready < 1 or !pfds[0].is_readable() {
        return Ok(7)
    }
    val msg = s_bi.read_str(64)?
    if msg != "hello-quic" {
        return Ok(8)
    }
    s_bi.write_str("srv:${msg}")?
    val tail = s_bi.read_to_string()?
    if tail.len() != 0 {
        return Ok(9)
    }
    s_bi.close()?

    var s_uni = conn.accept_stream_timeout(5000)?
    if s_uni.is_bidi() {
        return Ok(10)
    }
    val rx_trits = s_uni.read_trits(5)?
    if rx_trits.len() != 5 or rx_trits[0] != 0t+ or rx_trits[2] != 0t- {
        return Ok(11)
    }
    s_uni.close()?

    val dg = conn.recv_datagram_str(64, 5000)?
    if dg != "dg-ping" {
        return Ok(12)
    }
    conn.send_datagram_str("dg-pong")?

    val dg_t = conn.recv_trit_datagram(5, 5000)?
    if dg_t.len() != 5 or dg_t[0] != 0t+ {
        return Ok(13)
    }
    conn.send_trit_datagram(dg_t)?

    conn.close()?
    srv.close()?
    val outcomes = sc.join_all()?
    match outcomes[0] {
        JoinOutcome.Completed(code) -> {
            if code != 0 {
                return Ok(14)
            }
        }
        JoinOutcome.Faulted -> return Ok(15)
    }
    return Ok(0)
}
"#;
    let std_tlib = load_or_build_std_tlib(None).expect("std.tlib");
    let (src_prog, tlib_prog) = compile_both_modes("std_udp_quic", src, std_tlib);

    for prog in [&src_prog, &tlib_prog] {
        for mode in MODES {
            assert_eq!(run_on_memory_net(prog, mode), 0);
        }
    }
}
