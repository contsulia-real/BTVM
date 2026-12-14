use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use btvm::host::StdHost;
use btvm::perm::PermissionManifest;
use btvm::tef::TefProgram;
use btvm::vm::{ExecState, ScheduleMode, Vm};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use rustls::ServerConfig;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tril::{build_simple_package_graph, compile_file_to_tef_bytes_with_packages};

struct TestCertBundle {
    ca_der: Vec<u8>,
    server_config: Arc<ServerConfig>,
}

fn generate_test_certs() -> TestCertBundle {
    let mut ca_params = CertificateParams::new(Vec::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_key = KeyPair::generate().unwrap();
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca_params, &ca_key);

    let leaf_params = CertificateParams::new(vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "good.localhost".to_string(),
    ])
    .unwrap();
    let leaf_key = KeyPair::generate().unwrap();
    let leaf_cert = leaf_params.signed_by(&leaf_key, &issuer).unwrap();

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server_config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf_cert.der().clone()],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der())),
        )
        .unwrap();

    TestCertBundle {
        ca_der: ca_cert.der().to_vec(),
        server_config: Arc::new(server_config),
    }
}

fn compile_tril(tag: &str, src: &str) -> TefProgram {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir: PathBuf = env::temp_dir().join(format!("btvm_tls_acc_{tag}_{nanos}"));
    fs::create_dir_all(&dir).unwrap();
    let main_path = dir.join("main.tril");
    fs::write(&main_path, src).unwrap();
    let graph = build_simple_package_graph(dir.clone(), &[]);
    let bytes = compile_file_to_tef_bytes_with_packages(&main_path, &graph)
        .unwrap_or_else(|e| panic!("compile {tag} failed: {e}"));
    let _ = fs::remove_dir_all(&dir);
    TefProgram::from_bytes(&bytes).unwrap()
}

fn run_with_std_host(prog: &TefProgram, ca_der: Option<&[u8]>) -> i64 {
    let base = StdHost::new(
        Box::new(io::empty()),
        Box::new(io::sink()),
        Box::new(io::sink()),
        Vec::new(),
        Vec::new(),
    )
    .with_sandbox_only(true)
    .with_cli_net_permissions(PermissionManifest::new(vec!["net:local".to_string()]).unwrap());
    let host = match ca_der {
        Some(der) => base
            .with_extra_tls_root_ders(&[der.to_vec()])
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

fn sha1_digest(input: &[u8]) -> [u8; 20] {
    let mut msg = input.to_vec();
    let bit_len = (msg.len() as u64) * 8;
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (i, slot) in w[..16].iter_mut().enumerate() {
            let b = &chunk[i * 4..i * 4 + 4];
            *slot = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (t, &wt) in w.iter().enumerate() {
            let (f, k) = match t {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wt);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn base64_encode(bytes: &[u8]) -> String {
    const ALPHA: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHA[((n >> 18) & 63) as usize] as char);
        out.push(ALPHA[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            ALPHA[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHA[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

struct ParsedHttpReq {
    req_line: String,
    headers: Vec<(String, String)>,
    body: String,
}

fn read_http_req_from_stream<S: Read>(stream: &mut S) -> Option<ParsedHttpReq> {
    let mut raw = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => {
                if raw.is_empty() {
                    return None;
                }
                break;
            }
            Ok(_) => {
                raw.push(byte[0]);
                if raw.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof && raw.is_empty() => return None,
            Err(e) => panic!("read http header error: {e}"),
        }
    }
    let text = String::from_utf8(raw).unwrap();
    let mut lines = text.split("\r\n");
    let req_line = lines.next()?.to_string();
    let mut headers = Vec::new();
    let mut content_len = 0usize;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if kl == "content-length" {
                content_len = val.parse::<usize>().unwrap_or(0);
            }
            headers.push((kl, val));
        }
    }
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        stream.read_exact(&mut body).unwrap();
    }
    Some(ParsedHttpReq {
        req_line,
        headers,
        body: String::from_utf8(body).unwrap(),
    })
}

#[test]
fn real_tls13_https_redirects_and_keepalive_session() {
    let certs = generate_test_certs();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted_conns = Arc::new(AtomicUsize::new(0));
    let accepted_clone = Arc::clone(&accepted_conns);
    let srv_cfg = Arc::clone(&certs.server_config);

    let handle = thread::spawn(move || {
        // Connection 1: GET /redir -> 302 Location: /hello
        let (sock1, _) = listener.accept().unwrap();
        accepted_clone.fetch_add(1, Ordering::SeqCst);
        let conn1 = rustls::ServerConnection::new(Arc::clone(&srv_cfg)).unwrap();
        let mut tls1 = rustls::StreamOwned::new(conn1, sock1);
        let ParsedHttpReq { req_line: rl1, .. } = read_http_req_from_stream(&mut tls1).unwrap();
        assert!(rl1.starts_with("GET /redir "), "got {rl1}");
        tls1.write_all(
            b"HTTP/1.1 302 Found\r\nLocation: /hello\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
        tls1.conn.send_close_notify();
        let _ = tls1.flush();

        // Connection 2: GET /hello -> 200 OK
        let (sock2, _) = listener.accept().unwrap();
        accepted_clone.fetch_add(1, Ordering::SeqCst);
        let conn2 = rustls::ServerConnection::new(Arc::clone(&srv_cfg)).unwrap();
        let mut tls2 = rustls::StreamOwned::new(conn2, sock2);
        let ParsedHttpReq { req_line: rl2, .. } = read_http_req_from_stream(&mut tls2).unwrap();
        assert!(rl2.starts_with("GET /hello "), "got {rl2}");
        tls2.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nhello-tls",
        )
        .unwrap();
        tls2.conn.send_close_notify();
        let _ = tls2.flush();

        // Connection 3: Keep-Alive Session handles TWO sequential requests on 1 TLS connection!
        let (sock3, _) = listener.accept().unwrap();
        accepted_clone.fetch_add(1, Ordering::SeqCst);
        let conn3 = rustls::ServerConnection::new(srv_cfg).unwrap();
        let mut tls3 = rustls::StreamOwned::new(conn3, sock3);
        let ParsedHttpReq { req_line: rl3a, .. } = read_http_req_from_stream(&mut tls3).unwrap();
        assert!(rl3a.starts_with("GET /ka1 "), "got {rl3a}");
        tls3.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: keep-alive\r\n\r\nka:1",
        )
        .unwrap();
        tls3.flush().unwrap();

        let ParsedHttpReq {
            req_line: rl3b,
            body: body3b,
            ..
        } = read_http_req_from_stream(&mut tls3).unwrap();
        assert!(rl3b.starts_with("POST /ka2 "), "got {rl3b}");
        assert_eq!(body3b, "{\"k\":\"v\"}");
        tls3.write_all(
            b"HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}",
        )
        .unwrap();
        tls3.conn.send_close_notify();
        let _ = tls3.flush();
    });

    let src = format!(
        r#"
use std.http.{{Session, get}}
use std.json
use std.option.Option

func main() -> Result<i27, Error> {{
    // 1. HTTPS + 302 redirect via one-shot get()
    val r1 = get("https://localhost:{port}/redir")?
    if r1.status != 200 or r1.body != "hello-tls" {{
        return Ok(1)
    }}

    // 2. HTTPS Keep-Alive Session (2 requests on 1 TLS connection)
    var sess = Session.new()
    val r2 = sess.get("https://127.0.0.1:{port}/ka1")?
    if r2.status != 200 or r2.body != "ka:1" or !sess.is_connected() {{
        return Ok(2)
    }}
    val jv = json.parse("{{\"k\":\"v\"}}")?
    val r3 = sess.post_json("https://127.0.0.1:{port}/ka2", jv)?
    if r3.status != 201 {{
        return Ok(3)
    }}
    val parsed = r3.json_body()?
    val ok_v = parsed.get("ok")
    if ok_v.is_none() {{
        return Ok(4)
    }}
    sess.close()?
    return Ok(0)
}}
"#
    );

    let prog = compile_tril("real_tls_http", &src);
    let code = run_with_std_host(&prog, Some(&certs.ca_der));
    assert_eq!(code, 0);
    handle.join().unwrap();
    assert_eq!(accepted_conns.load(Ordering::SeqCst), 3);
}

#[test]
fn real_tls13_rejects_untrusted_ca_and_hostname_mismatch() {
    let certs = generate_test_certs();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv_cfg = Arc::clone(&certs.server_config);

    let handle = thread::spawn(move || {
        for _ in 0..2 {
            let (mut sock, _) = listener.accept().unwrap();
            let mut conn = rustls::ServerConnection::new(Arc::clone(&srv_cfg)).unwrap();
            // Expect client to abort handshake with alert / EOF on untrusted CA or SNI mismatch.
            let _ = conn.complete_io(&mut sock);
        }
    });

    // 1. Untrusted CA (no extra root CA passed to StdHost) -> ETLS (-18)
    let untrusted_src = format!(
        r#"
use std.http.get
use std.sys

func main() -> i27 {{
    match get("https://127.0.0.1:{port}/") {{
        Ok(_r) -> return 1
        Err(e) -> {{
            if e.code == sys.ETLS {{
                return 0
            }}
            return 2
        }}
    }}
}}
"#
    );
    let untrusted_prog = compile_tril("untrusted_ca", &untrusted_src);
    assert_eq!(run_with_std_host(&untrusted_prog, None), 0);

    // 2. Trusted CA, wrong SNI hostname ("wrong.localhost") -> ETLS (-18)
    let mismatch_src = format!(
        r#"
use std.net.TcpStream
use std.sys

func main() -> Result<i27, Error> {{
    var s = TcpStream.connect("127.0.0.1:{port}")?
    match s.upgrade_tls("wrong.localhost") {{
        Ok -> return Ok(1)
        Err(e) -> {{
            if e.code == sys.ETLS {{
                return Ok(0)
            }}
            return Ok(2)
        }}
    }}
}}
"#
    );
    let mismatch_prog = compile_tril("sni_mismatch", &mismatch_src);
    assert_eq!(run_with_std_host(&mismatch_prog, Some(&certs.ca_der)), 0);

    handle.join().unwrap();
}

fn read_ws_frame<S: Read>(stream: &mut S) -> (u8, Vec<u8>) {
    let mut hdr = [0u8; 2];
    stream.read_exact(&mut hdr).unwrap();
    let op = hdr[0] & 0x0F;
    let masked = (hdr[1] & 0x80) != 0;
    let len7 = hdr[1] & 0x7F;
    let len = if len7 < 126 {
        len7 as usize
    } else if len7 == 126 {
        let mut ext = [0u8; 2];
        stream.read_exact(&mut ext).unwrap();
        u16::from_be_bytes(ext) as usize
    } else {
        let mut ext = [0u8; 8];
        stream.read_exact(&mut ext).unwrap();
        u64::from_be_bytes(ext) as usize
    };
    let mut mask = [0u8; 4];
    if masked {
        stream.read_exact(&mut mask).unwrap();
    }
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).unwrap();
    if masked {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
    }
    (op, payload)
}

fn write_ws_frame<S: Write>(stream: &mut S, op: u8, payload: &[u8]) {
    let mut frame = Vec::with_capacity(payload.len() + 4);
    frame.push(0x80 | (op & 0x0F));
    if payload.len() < 126 {
        frame.push(payload.len() as u8);
    } else {
        frame.push(126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    }
    frame.extend_from_slice(payload);
    stream.write_all(&frame).unwrap();
    stream.flush().unwrap();
}

#[test]
fn real_tls13_wss_websocket_client_roundtrip() {
    let certs = generate_test_certs();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv_cfg = Arc::clone(&certs.server_config);

    let handle = thread::spawn(move || {
        let (sock, _) = listener.accept().unwrap();
        let conn = rustls::ServerConnection::new(srv_cfg).unwrap();
        let mut tls = rustls::StreamOwned::new(conn, sock);

        let ParsedHttpReq {
            req_line, headers, ..
        } = read_http_req_from_stream(&mut tls).unwrap();
        assert!(req_line.starts_with("GET /chat "), "got {req_line}");
        let key = headers
            .iter()
            .find(|(k, _)| k == "sec-websocket-key")
            .expect("Sec-WebSocket-Key")
            .1
            .clone();
        let digest = sha1_digest(format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes());
        let accept = base64_encode(&digest);
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        tls.write_all(resp.as_bytes()).unwrap();
        tls.flush().unwrap();

        // 1. Echo client text frame
        let (op1, p1) = read_ws_frame(&mut tls);
        assert_eq!(op1, 1);
        let txt1 = String::from_utf8(p1).unwrap();
        write_ws_frame(&mut tls, 1, format!("srv:{txt1}").as_bytes());

        // 2. Echo client 300-byte binary frame
        let (op2, p2) = read_ws_frame(&mut tls);
        assert_eq!(op2, 2);
        assert_eq!(p2.len(), 300);
        write_ws_frame(&mut tls, 2, &p2);

        // 3. Send Ping [7, 8], expect Pong [7, 8], then send Text "pong-ok"
        write_ws_frame(&mut tls, 9, &[7, 8]);
        let (op_pong, p_pong) = read_ws_frame(&mut tls);
        assert_eq!(op_pong, 10);
        assert_eq!(p_pong, vec![7, 8]);
        write_ws_frame(&mut tls, 1, b"pong-ok");

        // 4. Expect Close frame
        let (op_close, _) = read_ws_frame(&mut tls);
        assert_eq!(op_close, 8);
    });

    let src = format!(
        r#"
use std.ws.WebSocket

func main() -> Result<i27, Error> {{
    var ws = WebSocket.connect("wss://127.0.0.1:{port}/chat")?
    ws.send_text("hello-wss")?
    val m1 = ws.recv()?
    if !m1.is_text() or m1.text != "srv:hello-wss" {{
        return Ok(1)
    }}

    var bin = list<i9>.with_capacity(300)?
    var i: i27 = 0
    while i < 300 {{
        bin.try_push(((i * 5 + 1) % 256) to i9)?
        i += 1
    }}
    ws.send_binary(bin)?
    val m2 = ws.recv()?
    if !m2.is_binary() or m2.data.len() != 300 or m2.data[299] != bin[299] {{
        return Ok(2)
    }}

    // Client recv() auto-replies Pong to server Ping and yields "pong-ok"
    val m3 = ws.recv()?
    if !m3.is_text() or m3.text != "pong-ok" {{
        return Ok(3)
    }}
    ws.close()?
    return Ok(0)
}}
"#
    );

    let prog = compile_tril("real_wss", &src);
    assert_eq!(run_with_std_host(&prog, Some(&certs.ca_der)), 0);
    handle.join().unwrap();
}
