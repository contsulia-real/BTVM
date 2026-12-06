//! Stage 3 acceptance tests:
//! `std.io` dual-mode byte/trit streams & `BufReader`/`BufWriter`,
//! `std.time`, `std.rand`, `std.math` extensions, `std.parallel` sync & `parallel_for`,
//! `std.test`, and `std.json`.

#[path = "support/memory_host.rs"]
mod memory_host;

use btvm::host::MemoryHost;
use btvm::vm::ExecState;
use memory_host::execute_with_mem;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

fn run_tril_with_host(src: &str, make_host: impl FnMut() -> MemoryHost) -> (i64, String, Vec<u8>) {
    let (code, state, capture, _) = execute_with_mem(src, make_host);
    let stderr = String::from_utf8_lossy(&capture.stderr);
    assert_eq!(
        state,
        ExecState::Halted,
        "unexpected VM state: {state:?}\nstderr:\n{stderr}"
    );
    let out = String::from_utf8_lossy(&capture.stdout).into_owned();
    (
        code,
        out,
        capture
            .written_files
            .get("trytes.bin")
            .cloned()
            .unwrap_or_default(),
    )
}

fn talc_exe() -> &'static str {
    env!("CARGO_BIN_EXE_talc")
}

fn ensure_btvm_binary() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    static BUILD_LOCK: Mutex<()> = Mutex::new(());
    if let Some(p) = PATH.get() {
        return p.clone();
    }
    let _g = BUILD_LOCK.lock().unwrap();
    if let Some(p) = PATH.get() {
        return p.clone();
    }
    let talc_path = Path::new(talc_exe());
    let exe_name = format!("btvm{}", std::env::consts::EXE_SUFFIX);
    for cand in [
        talc_path.parent().map(|p| p.join(&exe_name)),
        talc_path
            .parent()
            .filter(|p| p.file_name().is_some_and(|n| n == "deps"))
            .and_then(|p| p.parent())
            .map(|p| p.join(&exe_name)),
    ]
    .into_iter()
    .flatten()
    {
        if cand.is_file() {
            let _ = PATH.set(cand.clone());
            return cand;
        }
    }
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let offline = std::env::var("CARGO_NET_OFFLINE").as_deref() == Ok("true");
    let mut cmd = Command::new(env!("CARGO"));
    cmd.current_dir(&workspace)
        .env("RUSTC_WRAPPER", "")
        .arg("build");
    if !cfg!(debug_assertions) {
        cmd.arg("--release");
    }
    if offline {
        cmd.arg("--offline");
    }
    let out = cmd.args(["-j", "2", "--bin", "btvm"]).output().unwrap();
    assert!(
        out.status.success(),
        "failed to build btvm: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let profile_dir = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let exe = workspace.join("target").join(profile_dir).join(exe_name);
    let _ = PATH.set(exe.clone());
    exe
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("tril-s3-{tag}-{}-{stamp}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn std_io_dual_mode_byte_trit_streams_and_buffers() {
    let src = r#"
use std.fs.File
use std.io
use std.io.{BufReader, BufWriter, FdStream}
use std.option.Option
use std.sys

func test_stdin_lines() -> Result<unit, Error> {
    assert(sys.IO_MODE_BYTE == 0)
    assert(sys.IO_MODE_TRIT == 1)

    val l1 = io.read_line()?.unwrap_or("?")
    assert_eq(l1, "alpha")
    val l2 = io.read_line()?.unwrap_or("?")
    assert_eq(l2, "beta")
    val l3 = io.read_line()?.unwrap_or("?")
    assert_eq(l3, "tail")
    assert(io.read_line()?.is_none())
    return Ok
}

func test_byte_fd_and_buf_streams() -> Result<unit, Error> {
    // Write raw bytes and buffered lines to a file (RAII Drop auto-flushes BufWriter).
    if true {
        var wf = File.open_write("notes.txt")?
        var bw = BufWriter<File>.with_capacity(move wf, 8)?
        bw.write_str("hello ")?
        bw.write_line("world")?
        bw.write_line("line2")?
        var tail = list<i9>.new()
        tail.push(101 to i9)
        tail.push(110 to i9)
        tail.push(100 to i9)
        val _w = bw.write_bytes(tail)?
    }

    // Read via BufReader<File>.
    var rf = File.open_read("notes.txt")?
    var br = BufReader<File>.with_capacity(move rf, 5)?
    assert_eq(br.read_line()?.unwrap_or("?"), "hello world")
    val until_n = br.read_until(10 to i9)?.unwrap_or(list<i9>.new())
    assert_eq(until_n.len(), 6)
    assert_eq(br.read_to_string()?, "end")
    assert(br.read_line()?.is_none())

    // read_fd / read_all_fd / read_bytes_fd / write_bytes_fd
    var rf2 = File.open_read("notes.txt")?
    val head5 = io.read_fd(rf2.raw_fd(), 5)?
    assert_eq(head5, "hello")
    val rest_bytes = io.read_all_fd(rf2.raw_fd())?
    assert_eq(rest_bytes.len(), 16)
    assert_eq(rest_bytes[0], 32 to i9)

    // FdStream Read/Write on raw fd
    var wf2 = File.open_write("rawbytes.bin")?
    var fs_w = FdStream.from_fd(wf2.raw_fd())
    var raw = list<i9>.new()
    raw.push(0 to i9)
    raw.push(255 to i9)
    raw.push(65 to i9)
    assert_eq(fs_w.write_bytes(raw)?, 3)
    wf2.close()?

    var rf3 = File.open_read("rawbytes.bin")?
    val got = io.read_bytes_fd(rf3.raw_fd(), 10)?
    assert_eq(got.len(), 3)
    assert_eq(got[0], 0 to i9)
    assert_eq(got[1], 255 to i9)
    assert_eq(got[2], 65 to i9)
    return Ok
}

func test_native_trit_streams() -> Result<unit, Error> {
    // Trits (non-multiple of 5: 7 trits -> padded 10T -> 2 bytes)
    var trits = list<trit>.new()
    trits.push(0t-)
    trits.push(0t0)
    trits.push(0t+)
    trits.push(0t+)
    trits.push(0t-)
    trits.push(0t0)
    trits.push(0t+)
    if true {
        var ft = File.open_write("trits.bin")?
        io.write_trits_fd(ft.raw_fd(), trits)?
        ft.close()?
    }
    var fr_t = File.open_read("trits.bin")?
    assert_eq(fr_t.size()?, 2)
    val rt = io.read_trits_fd(fr_t.raw_fd(), 7)?
    assert_eq(rt.len(), 7)
    for i in 0..7 {
        assert(rt[i] == trits[i])
    }

    // Trytes (5 trytes = 45T = 9 bytes exact, full i9 range +-9841)
    var trytes = list<i9>.new()
    trytes.push(-9841 to i9)
    trytes.push(-123 to i9)
    trytes.push(0 to i9)
    trytes.push(456 to i9)
    trytes.push(9841 to i9)
    if true {
        var fty = File.open_write("trytes.bin")?
        io.write_trytes_fd(fty.raw_fd(), trytes)?
        fty.close()?
    }
    var fr_ty = File.open_read("trytes.bin")?
    assert_eq(fr_ty.size()?, 9)
    val rty = io.read_trytes_fd(fr_ty.raw_fd(), 5)?
    assert_eq(rty.len(), 5)
    for i in 0..5 {
        assert_eq(rty[i], trytes[i])
    }

    // Words (3 words = 81T -> padded 85T -> 17 bytes, full +-H)
    var words = list<i27>.new()
    words.push(-3812798742493)
    words.push(0)
    words.push(3812798742493)
    if true {
        var fw = File.open_write("words.bin")?
        io.write_words_fd(fw.raw_fd(), words)?
        fw.close()?
    }
    var fr_w = File.open_read("words.bin")?
    assert_eq(fr_w.size()?, 17)
    val rw = io.read_words_fd(fr_w.raw_fd(), 3)?
    assert_eq(rw.len(), 3)
    assert_eq(rw[0], -3812798742493)
    assert_eq(rw[1], 0)
    assert_eq(rw[2], 3812798742493)
    return Ok
}

func main() -> Result<i27, Error> {
    test_stdin_lines()?
    test_byte_fd_and_buf_streams()?
    test_native_trit_streams()?
    io.println("io_ok")
    return Ok(0)
}
"#;
    let (code, out, trytes_file) = run_tril_with_host(src, || {
        let mut host = MemoryHost::new();
        host.mount_dir(false);
        host.set_stdin(b"alpha\nbeta\r\ntail".to_vec());
        host
    });
    assert_eq!(code, 0);
    assert_eq!(out, "io_ok\n");
    assert_eq!(trytes_file.len(), 9);
}

#[test]
fn std_io_read_to_string_stdin() {
    let src = r#"
use std.io

func main() -> Result<i27, Error> {
    val all = io.read_to_string()?
    assert_eq(all, "stdin-utf8-payload")
    io.println(all)
    return Ok(0)
}
"#;
    let (code, out, _) = run_tril_with_host(src, || {
        let mut host = MemoryHost::new();
        host.set_stdin(b"stdin-utf8-payload".to_vec());
        host
    });
    assert_eq!(code, 0);
    assert_eq!(out, "stdin-utf8-payload\n");
}

#[test]
fn std_time_rand_and_math_extensions() {
    let src = r#"
use std.io.println
use std.math
use std.rand.Rng
use std.test.assert_approx_eq
use std.time.{Duration, Instant}

func main() -> Result<i27, Error> {
    // std.time
    val d1 = Duration.from_millis(1500)
    val d2 = Duration.from_micros(750000)
    val dsum = d1 + d2
    assert_eq(dsum.as_secs(), 2)
    assert_eq(dsum.subsec_nanos(), 250000000)
    assert_eq(dsum.as_millis(), 2250)
    assert_eq((d1 - d2).as_millis(), 750)
    assert((d2 - d1).is_zero())
    assert(d1 > d2)
    assert_approx_eq(dsum.as_secs_f54(), 2.25, 1.0e-9)

    val t0 = Instant.now()?
    val t1 = Instant.now()?
    val rt = Instant.realtime()?
    assert_eq(rt.sec, 1700000000)
    assert(t1 >= t0)
    assert_eq(t1.duration_since(t0).as_nanos(), 25000000)

    // std.rand
    var r1 = Rng.from_seed(-42)
    var r2 = Rng.from_seed(-42)
    var r3 = Rng.from_seed(43)
    var diff_found = false
    var neg_seen = false
    var pos_seen = false
    for _k in 0..16 {
        val a = r1.next_i27()
        val b = r2.next_i27()
        val c = r3.next_i27()
        assert_eq(a, b)
        if a != c { diff_found = true }
        if a < 0 { neg_seen = true }
        if a > 0 { pos_seen = true }
    }
    for _j in 0..16 {
        val rval = r1.range(-10, 10)
        assert(rval >= -10 and rval < 10)
        val fv = r1.next_f54()
        assert(fv >= 0.0 and fv < 1.0)
    }
    assert(diff_found and neg_seen and pos_seen)

    var neg_t = false
    var zero_t = false
    var pos_t = false
    var t_cnt: i27 = 0
    while t_cnt < 48 {
        val t = r1.next_trit()
        if t == 0t- { neg_t = true }
        if t == 0t0 { zero_t = true }
        if t == 0t+ { pos_t = true }
        val _b = r1.next_bool()
        t_cnt += 1
    }
    assert(neg_t and zero_t and pos_t)

    var deck = list<string>.new()
    deck.push("a")
    deck.push("b")
    deck.push("c")
    deck.push("d")
    deck.push("e")
    r1.shuffle(deck)
    assert_eq(deck.len(), 5)

    // std.math float & trit extensions
    assert_eq(math.round_f54(0.5), 1.0)
    assert_eq(math.round_f54(-0.5), -1.0)
    assert_eq(math.round_f54(2.6), 3.0)
    assert_eq(math.round_f54(-2.6), -3.0)
    assert_eq(math.round_f54(2.4), 2.0)
    assert_eq(math.round_f54(-2.4), -2.0)
    assert_eq(math.trunc_f54(-3.75), -3.0)
    assert_approx_eq(math.exp_f54(0.0), 1.0, 1.0e-12)
    assert_approx_eq(math.exp_f54(1.0), math.E, 1.0e-12)
    assert_approx_eq(math.ln_f54(math.E), 1.0, 1.0e-12)
    assert_approx_eq(math.log10_f54(1000.0), 3.0, 1.0e-12)
    assert_approx_eq(math.pow_f54(2.0, 0.5), math.sqrt_f54(2.0), 1.0e-12)
    assert_approx_eq(math.pow_f54(-3.0, 3.0), -27.0, 1.0e-12)
    assert_approx_eq(math.sin_f54(math.PI / 6.0), 0.5, 1.0e-12)
    assert_approx_eq(math.cos_f54(math.PI), -1.0, 1.0e-12)
    assert_approx_eq(math.tan_f54(math.PI / 4.0), 1.0, 1.0e-12)
    assert_approx_eq(math.atan2_f54(1.0, 1.0), math.PI / 4.0, 1.0e-12)
    assert_approx_eq(math.atan2_f54(1.0, -1.0), 3.0 * math.PI / 4.0, 1.0e-12)

    val n = -3812798742493
    assert(math.trit_at(n, 0) == 0t-)
    assert(math.trit_at(n, 26) == 0t-)
    assert_eq(math.trit_weight(n), 27)
    assert_eq(math.trit_sum(n), -27)
    assert_eq(math.trit_neg(n), 3812798742493)
    val flipped = math.set_trit(n, 26, 0t+)
    assert(math.trit_at(flipped, 26) == 0t+)
    assert_eq(math.from_trits(math.to_trits(123456)), 123456)
    assert_eq(math.from_trits(math.to_trits(n)), n)

    println("c_ok")
    return Ok(0)
}
"#;
    let (code, out, _) = run_tril_with_host(src, || {
        let mut host = MemoryHost::new();
        host.set_monotonic(10, 0, 25_000_000);
        host.set_realtime(1_700_000_000, 123);
        host
    });
    assert_eq!(code, 0);
    assert_eq!(out, "c_ok\n");
}

#[test]
fn std_parallel_sync_primitives_and_parallel_for() {
    let src = r#"
use std.io.println
use std.option.Option
use std.parallel.{AtomicBool, AtomicI27, Barrier, Channel, Mutex, Scope, Task, parallel_for}
use std.str
use std.sys

struct ContendWorker : Task {
    val mutex_p: var ptr<Mutex<i27>>
    val str_mutex_p: var ptr<Mutex<string>>
    val barrier_p: var ptr<Barrier>
    val leaders_p: var ptr<AtomicI27>
    val ch_p: var ptr<Channel<string>>
    val id: i27

    func run(var self) -> i27 {
        for _i in 0..8 {
            unsafe {
                (*self.mutex_p).with_lock(|var v| { v += 1 })
            }
        }
        if unsafe { (*self.barrier_p).wait() } {
            unsafe { (*self.leaders_p).fetch_add(1) }
        }
        unsafe {
            var sg = (*self.str_mutex_p).lock()
            sg.set("w${self.id}")
        }
        if unsafe { (*self.barrier_p).wait() } {
            unsafe { (*self.leaders_p).fetch_add(1) }
        }
        val _s = unsafe { (*self.ch_p).send("msg-${self.id}") }
        return 0
    }
}

func main() -> Result<i27, Error> {
    var ab = AtomicBool.new(false)
    assert(!ab.load())
    assert(!ab.swap(true))
    assert(ab.load())
    assert(ab.compare_exchange(true, false))
    assert(!ab.fetch_not())
    assert(ab.load())

    var mtx = Mutex<i27>.new(0)
    var smtx = Mutex<string>.new("init".clone())
    var bar = Barrier.new(4)?
    var leaders = AtomicI27.new(0)
    var ch = Channel<string>.bounded(2)?

    var w1 = ContendWorker {
        mutex_p: unsafe { var_ptr_of(mtx) },
        str_mutex_p: unsafe { var_ptr_of(smtx) },
        barrier_p: unsafe { var_ptr_of(bar) },
        leaders_p: unsafe { var_ptr_of(leaders) },
        ch_p: unsafe { var_ptr_of(ch) },
        id: 1
    }
    var w2 = ContendWorker {
        mutex_p: unsafe { var_ptr_of(mtx) },
        str_mutex_p: unsafe { var_ptr_of(smtx) },
        barrier_p: unsafe { var_ptr_of(bar) },
        leaders_p: unsafe { var_ptr_of(leaders) },
        ch_p: unsafe { var_ptr_of(ch) },
        id: 2
    }
    var w3 = ContendWorker {
        mutex_p: unsafe { var_ptr_of(mtx) },
        str_mutex_p: unsafe { var_ptr_of(smtx) },
        barrier_p: unsafe { var_ptr_of(bar) },
        leaders_p: unsafe { var_ptr_of(leaders) },
        ch_p: unsafe { var_ptr_of(ch) },
        id: 3
    }
    var scope = Scope.new()
    scope.spawn(w1 as var Task)?
    scope.spawn(w2 as var Task)?
    scope.spawn(w3 as var Task)?

    for _i in 0..8 {
        mtx.with_lock(|var v| { v += 1 })
    }
    if bar.wait() {
        leaders.fetch_add(1)
    }
    if bar.wait() {
        leaders.fetch_add(1)
    }

    var msgs = 0
    while msgs < 3 {
        val m = ch.recv().unwrap_or("")
        assert(m.starts_with("msg-"))
        msgs += 1
    }
    val _outcomes = scope.join_all()?
    ch.close()
    assert(ch.is_closed())
    assert(ch.recv().is_none())

    var final_val: i27 = 0
    mtx.with_lock(|var v| { final_val = v })
    assert_eq(final_val, 32)
    assert_eq(leaders.load(), 2)
    var s_len: i27 = 0
    smtx.with_lock(|var s| { s_len = s.len() })
    assert_eq(s_len, 2)

    // parallel_for with read-only closure
    var sum = AtomicI27.new(0)
    val sum_p = unsafe { var_ptr_of(sum) }
    val scale: i27 = 2
    parallel_for(1..21, |i| {
        unsafe { (*sum_p).fetch_add(i * scale) }
    })?
    assert_eq(sum.load(), 420)

    println("par_ok")
    return Ok(0)
}
"#;
    let (code, out, _) = run_tril_with_host(src, MemoryHost::new);
    assert_eq!(code, 0);
    assert_eq!(out, "par_ok\n");

    // Mutable closure (`var func`) must be rejected for `parallel_for`.
    let bad = tril::check(
        r#"
use std.parallel.parallel_for

func main() -> Result<i27, Error> {
    var acc: i27 = 0
    parallel_for(0..10, |i| { acc += i })?
    return Ok(0)
}
"#,
    )
    .unwrap_err();
    assert!(
        bad.message.contains("readonly")
            || bad.message.contains("var")
            || bad.message.contains("capture")
            || bad.message.contains("mismatch"),
        "unexpected error: {bad}"
    );
}

#[test]
fn std_test_and_std_json_roundtrip_and_backtrace() {
    let src = r#"
use std.collections.Map
use std.io.println
use std.json
use std.json.JsonValue
use std.option.Option
use std.test.{assert_approx_eq, assert_err, assert_ne, assert_none, assert_ok, assert_some}

func ok_fn() -> Result<string, Error> { return Ok("yes".clone()) }
func err_fn() -> Result<i27, Error> { return Err(Error { code: -5 }) }

func main() -> Result<i27, Error> {
    assert_ne(10, 20)
    assert_ne("abc", "xyz")
    assert_eq(assert_ok(ok_fn()), "yes")
    assert_eq(assert_err(err_fn()).code, -5)
    assert_eq(assert_some(Option<string>.Some("hi".clone())), "hi")
    assert_none(Option<i27>.None)
    assert_approx_eq(3.14159, 3.1416, 0.001)

    val raw = "{\"ok\":true,\"no\":false,\"nil\":null,\"n\":-42.5,\"exp\":1.5e2,\"txt\":\"hi\\n\\\"u:\\u0041\\\"\",\"arr\":[1,2,{\"nested\":\"z\"}]}"
    val parsed = json.parse(raw)?
    assert(parsed.is_object())
    assert_eq(parsed.len(), 7)
    assert(parsed.get("nil").unwrap_or(JsonValue.Bool(false)).is_null())
    assert_eq(parsed.get("ok").unwrap_or(JsonValue.Null).as_bool().unwrap_or(false), true)
    assert_approx_eq(parsed.get("n").unwrap_or(JsonValue.Null).as_number().unwrap_or(0.0), -42.5, 1.0e-12)
    assert_approx_eq(parsed.get("exp").unwrap_or(JsonValue.Null).as_number().unwrap_or(0.0), 150.0, 1.0e-12)
    assert_eq(parsed.get("txt").unwrap_or(JsonValue.Null).as_str().unwrap_or("?"), "hi\n\"u:A\"")

    val arr = parsed.get("arr").unwrap_or(JsonValue.Null)
    assert(arr.is_array())
    assert_eq(arr.len(), 3)
    assert_eq(arr.at(2).unwrap_or(JsonValue.Null).get("nested").unwrap_or(JsonValue.Null).as_str().unwrap_or("?"), "z")
    assert(arr.at(9).is_none())

    val cloned = parsed.clone()
    val out_s = cloned.stringify()?
    val reparsed = json.parse(out_s)?
    assert_eq(reparsed.get("txt").unwrap_or(JsonValue.Null).as_str().unwrap_or("?"), "hi\n\"u:A\"")
    assert_eq(reparsed.get("arr").unwrap_or(JsonValue.Null).at(2).unwrap_or(JsonValue.Null).get("nested").unwrap_or(JsonValue.Null).as_str().unwrap_or("?"), "z")

    val _e1 = assert_err(json.parse("{bad"))
    val _e2 = assert_err(json.parse("[1, 2] trailing"))
    val _e3 = assert_err(json.parse("01"))

    println("e_ok")
    return Ok(0)
}
"#;
    let (code, out, _) = run_tril_with_host(src, MemoryHost::new);
    assert_eq!(code, 0);
    assert_eq!(out, "e_ok\n");

    // Verify std.test.assert_ne triggers TRAP + stderr + ATI v1 stack backtrace.
    let btvm = ensure_btvm_binary();
    let scratch = TempDir::new("stdtest");
    let fail_src = scratch.0.join("fail_test.tril");
    let fail_tef = scratch.0.join("fail_test.tef");
    let fail_map = scratch.0.join("fail_test.map");
    fs::write(
        &fail_src,
        r#"
use std.test.assert_ne

func inner_check() -> unit {
    assert_ne(7, 7)
}

func main() -> i27 {
    inner_check()
    return 0
}
"#,
    )
    .unwrap();
    let compile = Command::new(talc_exe())
        .args([
            "build",
            fail_src.to_str().unwrap(),
            "-o",
            fail_tef.to_str().unwrap(),
            "--emit-map",
            fail_map.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        compile.status.success(),
        "{}",
        String::from_utf8_lossy(&compile.stderr)
    );
    let run = Command::new(&btvm)
        .args([
            "run",
            fail_tef.to_str().unwrap(),
            "--symbols",
            fail_map.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!run.status.success());
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("left != right"), "stderr:\n{stderr}");
    assert!(stderr.contains("inner_check"), "stderr:\n{stderr}");
}
