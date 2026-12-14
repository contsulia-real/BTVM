use std::env;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use btvm::host::{MountedDir, StdHost};
use btvm::perm::PermissionManifest;
use btvm::tef::TefProgram;
use btvm::vm::{ExecState, ScheduleMode, Vm};
use btvm_quic::QuicRuntime;
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use tril::{build_simple_package_graph, compile_file_to_tef_bytes_with_packages};

struct QuicTestCerts {
    ca_der: Vec<u8>,
    leaf_der: Vec<u8>,
    leaf_key_der: Vec<u8>,
}

fn generate_test_certs() -> QuicTestCerts {
    let mut ca_params = CertificateParams::new(Vec::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_key = KeyPair::generate().unwrap();
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca_params, &ca_key);

    let leaf_params =
        CertificateParams::new(vec!["localhost".to_string(), "127.0.0.1".to_string()]).unwrap();
    let leaf_key = KeyPair::generate().unwrap();
    let leaf_cert = leaf_params.signed_by(&leaf_key, &issuer).unwrap();

    QuicTestCerts {
        ca_der: ca_cert.der().to_vec(),
        leaf_der: leaf_cert.der().to_vec(),
        leaf_key_der: leaf_key.serialize_der(),
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = env::temp_dir().join(format!("btvm_quic_acc_{tag}_{nanos}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn compile_tril(tag: &str, src: &str) -> TefProgram {
    let dir = temp_dir(tag);
    let main_path = dir.join("main.tril");
    fs::write(&main_path, src).unwrap();
    let graph = build_simple_package_graph(dir.clone(), &[]);
    let bytes = compile_file_to_tef_bytes_with_packages(&main_path, &graph)
        .unwrap_or_else(|e| panic!("compile {tag} failed: {e}"));
    let _ = fs::remove_dir_all(&dir);
    TefProgram::from_bytes(&bytes).unwrap()
}

fn run_with_std_host(
    prog: &TefProgram,
    ca_der: Option<&[u8]>,
    mounted_ro: Option<MountedDir>,
) -> i64 {
    let dirs = mounted_ro.into_iter().collect();
    let base = StdHost::new(
        Box::new(io::empty()),
        Box::new(io::sink()),
        Box::new(io::sink()),
        dirs,
        Vec::new(),
    )
    .with_sandbox_only(true)
    .with_cli_net_permissions(PermissionManifest::new(vec!["net:local".to_string()]).unwrap());
    let host = match ca_der {
        Some(der) => base
            .with_extra_quic_root_ders(&[der.to_vec()])
            .expect("valid test root CA"),
        None => base,
    };
    let mut vm = Vm::load_with_host(prog, Box::new(host)).unwrap();
    vm.set_schedule_mode(ScheduleMode::RoundRobin);
    let state = vm.run();
    assert_eq!(state, ExecState::Halted, "fault: {:?}", vm.fault());
    assert!(!vm.any_faulted());
    vm.exit_code().unwrap_or(0)
}

#[test]
fn real_quic_client_server_streams_datagrams_and_trits() {
    let certs = generate_test_certs();
    let cert_dir = temp_dir("certs");
    fs::write(cert_dir.join("leaf.der"), &certs.leaf_der).unwrap();
    fs::write(cert_dir.join("leaf.key"), &certs.leaf_key_der).unwrap();
    let mount = MountedDir::open(&cert_dir, true).unwrap();

    let src = r#"
use std.fs.File
use std.net.{POLL_READ, PollFd, poll}
use std.parallel.{JoinOutcome, Scope, Task}
use std.quic.{QuicConn, QuicServer}
use std.sys

struct QuicLoopClient : Task {
    val port: i27

    func run_inner(var self) -> Result<i27, Error> {
        var conn = QuicConn.connect_timeout("127.0.0.1:${self.port}", "localhost", "btvm-quic/1", 5000)?
        if conn.alpn()? != "btvm-quic/1" {
            return Ok(10)
        }
        if conn.max_datagram_size()? < 1000 {
            return Ok(11)
        }

        // Bidi stream echo + FIN
        var bi = conn.open_bi()?
        bi.write_str("real-quic-msg")?
        val echo = bi.read_str(64)?
        if echo != "echo:real-quic-msg" {
            return Ok(12)
        }
        bi.finish()?
        bi.close()?

        // Uni stream in native 5T trit mode
        var uni = conn.open_uni()?
        var trits = list<trit>.new()
        trits.push(0t+)
        trits.push(0t-)
        trits.push(0t0)
        trits.push(0t+)
        trits.push(0t-)
        if uni.write_trits(trits)? != 5 {
            return Ok(13)
        }
        uni.finish()?
        uni.close()?

        // RFC 9221 unreliable byte + trit datagrams
        conn.send_datagram_str("dgram-req")?
        val dg_resp = conn.recv_datagram_str(64, 5000)?
        if dg_resp != "dgram-ack" {
            return Ok(14)
        }
        conn.send_trit_datagram(trits)?
        val dg_t = conn.recv_trit_datagram(5, 5000)?
        if dg_t.len() != 5 or dg_t[0] != 0t+ or dg_t[1] != 0t- {
            return Ok(15)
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
    var cert_f = File.open_read("leaf.der")?
    val cert_der = cert_f.read_bytes(16384)?
    cert_f.close()?

    var key_f = File.open_read("leaf.key")?
    val key_der = key_f.read_bytes(16384)?
    key_f.close()?

    var srv = QuicServer.bind("127.0.0.1:0", cert_der, key_der, "btvm-quic/1")?
    val port = srv.local_port()

    var task = QuicLoopClient { port: port }
    var sc = Scope.new()
    sc.spawn(task as var Task)?

    var (conn, peer) = srv.accept_timeout(5000)?
    if peer.len() == 0 or conn.alpn()? != "btvm-quic/1" {
        return Ok(1)
    }

    var s_bi = conn.accept_stream_timeout(5000)?
    if !s_bi.is_bidi() {
        return Ok(2)
    }
    var pfds = list<PollFd>.new()
    pfds.push(PollFd.new(s_bi.raw_fd(), POLL_READ))
    val ready = poll(pfds, 5000)?
    if ready < 1 or !pfds[0].is_readable() {
        return Ok(3)
    }
    val req = s_bi.read_str(64)?
    if req != "real-quic-msg" {
        return Ok(4)
    }
    s_bi.write_str("echo:${req}")?
    val eof = s_bi.read_to_string()?
    if eof.len() != 0 {
        return Ok(5)
    }
    s_bi.close()?

    var s_uni = conn.accept_stream_timeout(5000)?
    if s_uni.is_bidi() {
        return Ok(6)
    }
    val rx_trits = s_uni.read_trits(5)?
    if rx_trits.len() != 5 or rx_trits[0] != 0t+ or rx_trits[1] != 0t- {
        return Ok(7)
    }
    s_uni.close()?

    val dg = conn.recv_datagram_str(64, 5000)?
    if dg != "dgram-req" {
        return Ok(8)
    }
    conn.send_datagram_str("dgram-ack")?

    val dg_t = conn.recv_trit_datagram(5, 5000)?
    if dg_t.len() != 5 or dg_t[0] != 0t+ {
        return Ok(9)
    }
    conn.send_trit_datagram(dg_t)?

    conn.close()?
    srv.close()?

    val outcomes = sc.join_all()?
    match outcomes[0] {
        JoinOutcome.Completed(code) -> {
            if code != 0 {
                return Ok(code)
            }
        }
        JoinOutcome.Faulted -> return Ok(10)
    }
    return Ok(0)
}
"#;
    let prog = compile_tril("real_quic_loopback", src);
    let code = run_with_std_host(&prog, Some(&certs.ca_der), Some(mount));
    let _ = fs::remove_dir_all(&cert_dir);
    assert_eq!(code, 0);
}

#[test]
fn real_quic_rejects_untrusted_ca_and_sni_mismatch_with_etls() {
    let certs = generate_test_certs();
    let done = Arc::new(AtomicBool::new(false));
    let done_bg = Arc::clone(&done);

    let mut srv = QuicRuntime::new();
    let (_eid, port) = srv
        .bind_server(
            "127.0.0.1:0".parse().unwrap(),
            &certs.leaf_der,
            &certs.leaf_key_der,
            vec![b"btvm-quic/1".to_vec()],
        )
        .unwrap();

    let handle = thread::spawn(move || {
        while !done_bg.load(Ordering::Relaxed) {
            srv.drive(Instant::now());
            thread::sleep(Duration::from_millis(1));
        }
    });

    let src_bad_sni = format!(
        r#"
use std.quic.QuicConn
use std.sys

func main() -> i27 {{
    match QuicConn.connect_timeout("127.0.0.1:{port}", "wrong.example", "btvm-quic/1", 4000) {{
        Ok(_c) -> return 1
        Err(e) -> {{
            if e.code != sys.ETLS {{
                return 2
            }}
        }}
    }}
    return 0
}}
"#
    );

    let src_untrusted = format!(
        r#"
use std.quic.QuicConn
use std.sys

func main() -> i27 {{
    match QuicConn.connect_timeout("127.0.0.1:{port}", "localhost", "btvm-quic/1", 4000) {{
        Ok(_c) -> return 1
        Err(e) -> {{
            if e.code != sys.ETLS {{
                return 2
            }}
        }}
    }}
    return 0
}}
"#
    );

    let p_untrusted = compile_tril("quic_untrusted", &src_untrusted);
    assert_eq!(run_with_std_host(&p_untrusted, None, None), 0);

    let p_bad_sni = compile_tril("quic_bad_sni", &src_bad_sni);
    assert_eq!(run_with_std_host(&p_bad_sni, Some(&certs.ca_der), None), 0);

    done.store(true, Ordering::Relaxed);
    handle.join().unwrap();
}

#[test]
fn real_udp_connected_and_broadcast_over_std_host() {
    let src = r#"
use std.net.UdpSocket

func main() -> Result<i27, Error> {
    var u1 = UdpSocket.bind("127.0.0.1:0")?
    var u2 = UdpSocket.bind("127.0.0.1:0")?
    u1.set_broadcast(true)?
    u1.set_read_timeout(2000)?
    u2.set_read_timeout(2000)?
    val a1 = u1.local_addr()?
    val a2 = u2.local_addr()?

    u1.connect(a2)?
    if u1.peer_addr()? != a2 {
        return Ok(1)
    }
    u1.send_str("os-udp-ping")?
    val (msg, peer) = u2.recv_str_from(64, 2000)?
    if msg != "os-udp-ping" or peer != a1 {
        return Ok(2)
    }
    u2.connect(a1)?
    u2.send_str("os-udp-pong")?
    if u1.recv_str(64)? != "os-udp-pong" {
        return Ok(3)
    }
    u1.close()?
    u2.close()?
    return Ok(0)
}
"#;
    let prog = compile_tril("std_udp_real", src);
    assert_eq!(run_with_std_host(&prog, None, None), 0);
}
