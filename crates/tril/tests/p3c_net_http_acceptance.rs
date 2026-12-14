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
    let mut vm = Vm::load_with_host(prog, Box::new(host)).unwrap();
    vm.set_schedule_mode(mode);
    let state = vm.run();
    assert_eq!(state, ExecState::Halted, "fault: {:?}", vm.fault());
    assert!(!vm.any_faulted());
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
fn std_http_client_server_json_chunked_and_https_enosys() {
    let src = r#"
use std.http.{Client, Headers, Server, Url, get, post}
use std.json
use std.net.TcpListener
use std.option.Option
use std.parallel.{JoinOutcome, Scope, Task}
use std.sys

struct HttpClientTask : Task {
    val base_url: string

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

    // HTTPS returns ENOSYS in P2-C phase 1.
    match get("https://example.com/test") {
        Ok(_r) -> return Ok(3)
        Err(e) -> {
            if e.code != sys.ENOSYS {
                return Ok(4)
            }
        }
    }

    var srv = Server.bind("127.0.0.1:0")?
    val base = "http://${srv.local_addr()?}"

    var task = HttpClientTask { base_url: base }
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

    srv.close()?
    val outcomes1 = sc.join_all()?
    match outcomes1[0] {
        JoinOutcome.Completed(code) -> {
            if code != 0 {
                return Ok(7)
            }
        }
        JoinOutcome.Faulted -> return Ok(7)
    }

    // 3. Chunked Transfer-Encoding decode test with raw TcpListener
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
