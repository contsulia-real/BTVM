use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use btvm::host::{ClockId, Host, MemoryHost, OpenFlags, SeekWhence, Stat, SysError, Timestamp};
use btvm::tef::TefProgram;
use btvm::vm::{ExecState, Vm};
use std::sync::Mutex;
use tril::module::STD_MODULES;
use tril::stdlib::{build_std_tlib, load_or_build_std_tlib, std_tlib_cache_filename};
use tril::{build_simple_package_graph, compile_file_to_tef_bytes_with_packages};

struct CaptureHost {
    inner: MemoryHost,
    stdout: Arc<Mutex<Vec<u8>>>,
}

impl Host for CaptureHost {
    fn read(&mut self, fd: i64, buf: &mut [u8]) -> Result<usize, SysError> {
        self.inner.read(fd, buf)
    }
    fn write(&mut self, fd: i64, buf: &[u8]) -> Result<usize, SysError> {
        let n = self.inner.write(fd, buf)?;
        if fd == 1 {
            self.stdout.lock().unwrap().extend_from_slice(&buf[..n]);
        }
        Ok(n)
    }
    fn open(&mut self, dir_id: i64, path: &str, flags: OpenFlags) -> Result<i64, SysError> {
        self.inner.open(dir_id, path, flags)
    }
    fn close(&mut self, fd: i64) -> Result<(), SysError> {
        self.inner.close(fd)
    }
    fn seek(&mut self, fd: i64, offset: i64, whence: SeekWhence) -> Result<i64, SysError> {
        self.inner.seek(fd, offset, whence)
    }
    fn stat(&mut self, fd: i64) -> Result<Stat, SysError> {
        self.inner.stat(fd)
    }
    fn clock(&mut self, id: ClockId) -> Result<Timestamp, SysError> {
        self.inner.clock(id)
    }
    fn args(&self) -> &[String] {
        self.inner.args()
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = env::temp_dir().join(format!("btvm_precomp_std_{tag}_{nanos}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_tef_bytes(bytes: &[u8]) -> (ExecState, Option<i64>, String) {
    let prog = TefProgram::from_bytes(bytes).unwrap();
    let out = Arc::new(Mutex::new(Vec::new()));
    let host = CaptureHost {
        inner: MemoryHost::new(),
        stdout: Arc::clone(&out),
    };
    let mut vm = Vm::load_with_host(&prog, Box::new(host)).unwrap();
    let state = vm.run();
    let exit_code = vm.exit_code();
    let stdout = String::from_utf8_lossy(&out.lock().unwrap()).into_owned();
    (state, exit_code, stdout)
}

#[test]
fn build_std_tlib_covers_all_modules_and_disk_cache_roundtrips() {
    let archive = build_std_tlib().expect("std.tlib should compile cleanly");
    assert_eq!(archive.meta.name, "std");
    assert!(!archive.meta.content_hash.is_zero());

    for module_name in STD_MODULES {
        let expected_path = vec!["std".to_string(), (*module_name).to_string()];
        assert!(
            archive.stubs.iter().any(|s| s.module_path == expected_path),
            "missing stub for std.{module_name}"
        );
    }

    let cache_dir = temp_dir("cache");
    let first = load_or_build_std_tlib(Some(&cache_dir)).expect("first cache load");
    let cached_file = cache_dir.join(std_tlib_cache_filename());
    assert!(cached_file.is_file(), "expected cached std.tlib on disk");

    let second = load_or_build_std_tlib(Some(&cache_dir)).expect("second cache load");
    assert_eq!(first.meta.content_hash, second.meta.content_hash);
    assert!(Arc::ptr_eq(&first, &second));
    let _ = fs::remove_dir_all(&cache_dir);
}

#[test]
fn precompiled_std_matches_source_execution_across_modules() {
    let dir = temp_dir("exec");
    let main_path = dir.join("main.tril");
    let src = r#"
use std.algo
use std.cmp
use std.collections.{Map, Set, Queue, Heap, StringBuilder}
use std.http.{Headers, Url}
use std.io
use std.json.{JsonValue, parse, stringify}
use std.math
use std.net.SocketAddr
use std.option.Option
use std.parallel
use std.quic
use std.rand.Rng
use std.str
use std.test
use std.url.{QueryParams, decode_component, encode_component}
use std.ws

func main() -> i27 {
    var m = Map<string, i27>.new()
    m.insert("alpha", 10)
    m.insert("beta", 32)
    val sum = m.get("alpha").unwrap_or(0) + m.get("beta").unwrap_or(0)

    var s = Set<i27>.new()
    s.insert(1)
    s.insert(2)
    s.insert(2)

    var q = Queue<i27>.new()
    q.push(4)
    q.push(5)
    val qv = q.pop().unwrap_or(0)

    var h = Heap<i27>.new()
    h.push(9)
    h.push(3)
    val hv = h.pop().unwrap_or(0)

    var xs = list<i27>.new()
    xs.push(5)
    xs.push(1)
    xs.push(4)
    xs.push(2)
    algo.sort(xs)
    test.assert_ne(xs[0], 5)

    val clamped = cmp.clamp(50, 0, 12)
    val g = math.gcd(24, 36)
    var rng = Rng.from_seed(42)
    val r = rng.next_i27()

    var sb = StringBuilder.new()
    match "  hi  ".trim() {
        Ok(t) -> sb.push_str(t)
        Err(_e) -> {}
    }
    sb.push_str(":${sum}:${s.len()}:${qv}:${hv}:${clamped}:${g}:${r != 0}:${parallel.controller_id()}")

    val out_json = match parse("{\"k\":true}") {
        Ok(parsed) -> match stringify(parsed) {
            Ok(txt) -> txt
            Err(_e) -> ""
        }
        Err(_e) -> ""
    }
    val sock_txt = match SocketAddr.parse("127.0.0.1:8080") {
        Ok(sa) -> sa.to_string()
        Err(_e) -> ""
    }
    val url_txt = match Url.parse("http://localhost:8080/ping?x=1") {
        Ok(u) -> "${u.socket_addr()}${u.request_target()}"
        Err(_e) -> ""
    }
    var hdrs = Headers.new()
    val _hs = hdrs.set("X-Test", "ok")
    val hdr_txt = hdrs.get("x-test").unwrap_or("")
    val q_enc = match encode_component("a b") {
        Ok(v) -> v
        Err(_e) -> ""
    }
    val q_dec = match decode_component("hello%20world") {
        Ok(v) -> v
        Err(_e) -> ""
    }
    var qp = match QueryParams.parse("k=1&k2=two+words") {
        Ok(v) -> v
        Err(_e) -> QueryParams.new()
    }
    val _qps = qp.set("x", "9")
    val qp_v = qp.get("k2").unwrap_or("")
    val ws_acc = match ws.accept_key("dGhlIHNhbXBsZSBub25jZQ==") {
        Ok(v) -> v
        Err(_e) -> ""
    }
    val quic_detached = quic.QuicStream.detached()
    val quic_open = quic_detached.is_open()
    val built = match sb.to_string() {
        Ok(txt) -> txt
        Err(_e) -> ""
    }
    io.println_str("${built}|${out_json}|${sock_txt}|${url_txt}|${hdr_txt}|${q_enc}|${q_dec}|${qp_v}|${ws_acc}|${quic_open}")
    return sum + clamped + g
}
"#;
    fs::write(&main_path, src).unwrap();

    let source_graph = build_simple_package_graph(dir.clone(), &[]);
    let std_tlib = load_or_build_std_tlib(None).expect("std.tlib builds");
    let precomp_graph = build_simple_package_graph(dir.clone(), &[]).with_std_tlib(std_tlib);

    let src_bytes = compile_file_to_tef_bytes_with_packages(&main_path, &source_graph)
        .expect("source std compile");
    let tlib_bytes = compile_file_to_tef_bytes_with_packages(&main_path, &precomp_graph)
        .expect("precompiled std compile");

    let (src_state, src_code, src_out) = run_tef_bytes(&src_bytes);
    let (tlib_state, tlib_code, tlib_out) = run_tef_bytes(&tlib_bytes);

    assert_eq!(src_state, ExecState::Halted);
    assert_eq!(tlib_state, ExecState::Halted);
    assert_eq!(src_code, Some(66));
    assert_eq!(tlib_code, Some(66));
    assert_eq!(src_out, tlib_out);

    let _ = fs::remove_dir_all(&dir);
}
