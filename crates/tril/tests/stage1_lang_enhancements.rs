//! Stage 1 comprehensive integration tests:
//! tuples, ranges, context-sensitive `type` aliases, 54T closures (`val`/`var`),
//! interface default methods & super-interfaces, operator & `Index`/`IndexMut` overloading,
//! `assert` / `assert_eq` / `panic` diagnostics + ATI v1 backtraces, and cross-`.tlib`/`.dyna` ABI.

#[path = "support/memory_host.rs"]
mod memory_host;

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use btvm::host::MemoryHost;
use btvm::vm::{ExecState, Vm};
use memory_host::execute_with_mem;
use tril::compile_modules_to_tef;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("tril-stage1-{tag}-{}-{stamp}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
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

fn run_tril(src: &str) -> (i64, String) {
    let (code, state, capture, _) = execute_with_mem(src, MemoryHost::new);
    assert_eq!(state, ExecState::Halted, "unexpected VM state: {state:?}");
    let out = String::from_utf8_lossy(&capture.stdout).into_owned();
    (code, out)
}

#[test]
fn tuples_destruct_drop_and_eq_ord_hash() {
    let src = r#"
use std.io.println

var DROP_COUNT: i27 = 0

struct Track {
    id: i27
    func drop(var self) -> unit {
        DROP_COUNT += self.id
    }
}

func unit_ret() -> () {
    return ()
}

func make_pair() -> (i27, Track) {
    return (10, Track { id: 3 })
}

func main() -> i27 {
    unit_ret()
    val single: (i27,) = (42,)
    var nested: ((i27, i27), string) = ((1, 2), "ok")
    nested.0.1 = 9
    assert_eq(single.0, 42)
    assert_eq(nested.0.0 + nested.0.1, 10)
    assert_eq(nested.1, "ok")

    if true {
        val (num, t) = make_pair()
        assert_eq(num, 10)
        assert_eq(t.id, 3)
        val (_, ignored) = (100, Track { id: 5 })
        assert_eq(ignored.id, 5)
    }
    assert_eq(DROP_COUNT, 8)

    val (_,) = (Track { id: 7 },)
    assert_eq(DROP_COUNT, 15)

    var pairs: list<(i27, string)> = list<(i27, string)>.new()
    pairs.push((2, "b"))
    pairs.push((1, "a"))
    var sum: i27 = 0
    for (n, s) in pairs {
        sum += n + s.len()
    }
    assert_eq(sum, 5)

    val a = (1, "alpha", true)
    val b = (1, "beta", false)
    val a2 = (1, "alpha", true)
    assert(a == a2)
    assert(a != b)
    assert(a < b)
    assert(b > a)
    assert_eq(a.hash(), a2.hash())
    println("tuple_ok")
    return 0
}
"#;
    let (code, out) = run_tril(src);
    assert_eq!(code, 0);
    assert_eq!(out, "tuple_ok\n");

    // Immutable tuple field write must be rejected.
    let err = tril::check(
        r#"
func main() -> i27 {
    val t = (1, 2)
    t.0 = 5
    return 0
}
"#,
    )
    .unwrap_err();
    assert!(err.message.contains("immutable"), "{err}");
}

#[test]
fn ranges_loops_and_methods() {
    let src = r#"
func contains_in_half_open(r: Range, x: i27) -> bool {
    return r.contains(x)
}

func main() -> i27 {
    var acc: i27 = 0
    for i in 0..5 {
        acc += i
    }
    assert_eq(acc, 10)

    var inc_acc: i27 = 0
    for j in 1..=4 {
        inc_acc += j
    }
    assert_eq(inc_acc, 10)

    val r1: Range = 2..6
    val r2: RangeInclusive = 2..=6
    assert_eq(r1.len(), 4)
    assert_eq(r2.len(), 5)
    assert(not r1.is_empty())
    assert((5..2).is_empty())
    assert_eq((5..2).len(), 0)
    assert(contains_in_half_open(r1, 5))
    assert(not contains_in_half_open(r1, 6))
    assert(r2.contains(6))

    // Inclusive upper bound right up to I27_MAX (H = 3_812_798_742_493) without overflow.
    val hi: i27 = 3812798742493
    var count: i27 = 0
    for k in (hi - 2)..=hi {
        count += 1
        assert(k >= hi - 2)
    }
    assert_eq(count, 3)
    return 0
}
"#;
    let (code, _) = run_tril(src);
    assert_eq!(code, 0);
}

#[test]
fn type_aliases_and_contextual_keyword() {
    let lib = r#"
pub type Pair<T> = (T, T)
pub type IntOp = func(i27) -> i27
"#;
    let entry = r#"
use lib.{Pair, IntOp}

struct Packet {
    pub val type: i27
    val payload: Pair<i27>
}

func double(x: i27) -> i27 { return x * 2 }

func run_op(op: IntOp, p: Pair<i27>) -> Pair<i27> {
    return (op(p.0), op(p.1))
}

func main() -> i27 {
    val type: i27 = 7
    val pkt = Packet { type: type, payload: (3, 4) }
    val res = run_op(double, pkt.payload)
    assert_eq(pkt.type, 7)
    assert_eq(res.0 + res.1, 14)
    return 0
}
"#;
    let tef = compile_modules_to_tef(entry, &[("lib", lib)]).unwrap();
    let mut vm = Vm::load_with_host(&tef, Box::new(MemoryHost::new())).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert_eq!(vm.exit_code(), Some(0));

    // Recursive alias cycle must fail cleanly.
    let err = tril::check(
        r#"
type A = B
type B = A
func main() -> i27 { return 0 }
"#,
    )
    .unwrap_err();
    assert!(err.message.contains("cyclic"), "{err}");
}

#[test]
fn closures_val_var_captures_and_borrow_checks() {
    let src = r#"
struct Holder {
    val cb: func(i27) -> i27
}

func add_ten(x: i27) -> i27 {
    return x + 10
}

func apply_ro(f: func(i27) -> i27, x: i27) -> i27 {
    return f(x)
}

func apply_mut(f: var func(i27) -> unit, x: i27) -> unit {
    f(x)
}

func make_adder() -> func(i27) -> i27 {
    return |x| x + 5
}

func apply_var_param(f: func(var i27) -> unit, var n: i27) -> i27 {
    f(n)
    return n
}

func main() -> i27 {
    // Non-capturing fn value + closure stored in struct and list, returned freely.
    val h = Holder { cb: make_adder() }
    assert_eq(h.cb(7), 12)
    assert_eq(apply_ro(add_ten, 4), 14)

    var fns: list<func(i27) -> i27> = list<func(i27) -> i27>.new()
    fns.push(add_ten)
    fns.push(|x| x * 3)
    val tup = (add_ten, |x: i27| x + 1)
    assert_eq(fns[0](5) + fns[1](4) + tup.0(1) + tup.1(2), 15 + 12 + 11 + 3)

    // Immutable capture -> readonly val closure.
    val bias: i27 = 20
    val read_c: func(i27) -> i27 = |x| x + bias
    assert_eq(apply_ro(read_c, 3), 23)
    // Covariant val closure widened to var func variable/parameter.
    var call_log: i27 = 0
    val ro_unit: func(i27) -> unit = |x| { val _unused = x + bias }
    apply_mut(ro_unit, 1)

    // Mutable capture -> var func closure.
    var total: i27 = 0
    if true {
        var acc = |x: i27| {
            total += x
        }
        acc(4)
        apply_mut(acc, 6)
    }
    call_log = total
    assert_eq(call_log, 10)

    // Mutable parameter inside closure.
    var target: i27 = 9
    assert_eq(apply_var_param(|var n| { n *= 2 }, target), 18)
    assert_eq(target, 18)
    return 0
}
"#;
    let (code, _) = run_tril(src);
    assert_eq!(code, 0);

    // Capturing closure must not escape local frame.
    let escape_err = tril::check(
        r#"
func bad() -> func(i27) -> i27 {
    val k: i27 = 10
    return |x| x + k
}
func main() -> i27 { return 0 }
"#,
    )
    .unwrap_err();
    assert!(
        escape_err.message.contains("borrow") || escape_err.message.contains("escape"),
        "{escape_err}"
    );

    // `var func` cannot coerce down to read-only `func`.
    let var_err = tril::check(
        r#"
func need_ro(f: func(i27) -> unit) -> unit { f(1) }
func main() -> i27 {
    var x: i27 = 0
    var f = |v: i27| { x += v }
    need_ro(f)
    return 0
}
"#,
    )
    .unwrap_err();
    assert!(!var_err.message.is_empty());

    // Live mutable capture prevents concurrent direct read/write to captured `var`.
    let borrow_err = tril::check(
        r#"
func main() -> i27 {
    var x: i27 = 0
    var f = |v: i27| { x += v }
    val snap = x
    f(1)
    return snap
}
"#,
    )
    .unwrap_err();
    assert!(borrow_err.message.contains("borrow"), "{borrow_err}");
}

#[test]
fn interfaces_defaults_supers_and_operators() {
    let src = r#"
interface Scorable {
    func base(self) -> i27
    func doubled(self) -> i27 {
        return self.base() * 2
    }
}

interface Bonus : Scorable {
    func total(self) -> i27 {
        return self.doubled() + 5
    }
}

struct Card : Bonus + Scorable {
    pts: i27
    func base(self) -> i27 { return self.pts }
}

struct OverrideCard : Bonus + Scorable {
    pts: i27
    func base(self) -> i27 { return self.pts }
    func doubled(self) -> i27 { return self.pts * 3 }
}

struct Vec2 : Add + Sub + Mul + Div + Mod + Neg + Ord + Eq + Hash {
    pub var x: i27
    pub var y: i27

    func add(self, rhs: Self) -> Self { return Vec2 { x: self.x + rhs.x, y: self.y + rhs.y } }
    func sub(self, rhs: Self) -> Self { return Vec2 { x: self.x - rhs.x, y: self.y - rhs.y } }
    func mul(self, rhs: Self) -> Self { return Vec2 { x: self.x * rhs.x, y: self.y * rhs.y } }
    func div(self, rhs: Self) -> Self { return Vec2 { x: self.x / rhs.x, y: self.y / rhs.y } }
    func rem(self, rhs: Self) -> Self { return Vec2 { x: self.x % rhs.x, y: self.y % rhs.y } }
    func neg(self) -> Self { return Vec2 { x: -self.x, y: -self.y } }
    func eq(self, other: Self) -> bool { return self.x == other.x and self.y == other.y }
    func cmp(self, other: Self) -> trit {
        if self.x != other.x { return self.x.cmp(other.x) }
        return self.y.cmp(other.y)
    }
    func hash(self) -> i27 { return self.x * 131 + self.y }
}

struct IntPairMap : Index<string, i27> + IndexMut<string, i27> {
    var keys: list<string>
    var vals: list<i27>

    func index(self, key: string) -> i27 {
        for i in 0..self.keys.len() {
            if self.keys[i] == key { return self.vals[i] }
        }
        return -1
    }

    func index_set(var self, key: string, move value: i27) -> unit {
        for i in 0..self.keys.len() {
            if self.keys[i] == key {
                self.vals[i] = value
                return
            }
        }
        self.keys.push(key.clone())
        self.vals.push(value)
    }
}

extend IntPairMap : Index<i27, i27> {
    func index(self, key: i27) -> i27 {
        return self.vals[key]
    }
}

enum Color { Red, Green, Blue }

func check_generic<T: Ord + Hash>(a: T, b: T) -> bool {
    val _ha = a.hash()
    val _hb = b.hash()
    return a < b and a != b
}

func main() -> i27 {
    val c1 = Card { pts: 10 }
    val c2 = OverrideCard { pts: 10 }
    assert_eq(c1.doubled(), 20)
    assert_eq(c1.total(), 25)
    assert_eq(c2.doubled(), 30)
    assert_eq(c2.total(), 35)

    var v1 = Vec2 { x: 2, y: 5 }
    val v2 = Vec2 { x: 3, y: 4 }
    val v3 = v1 + v2
    assert(v3 == Vec2 { x: 5, y: 9 })
    assert((-v2) == Vec2 { x: -3, y: -4 })
    v1 += Vec2 { x: 1, y: 1 }
    assert(v1 == Vec2 { x: 3, y: 6 })
    v1 -= Vec2 { x: 1, y: 2 }
    assert(v1 == Vec2 { x: 2, y: 4 })
    assert(Vec2 { x: 2, y: 4 } < Vec2 { x: 3, y: 1 })
    assert(Vec2 { x: 2, y: 4 } <= Vec2 { x: 2, y: 4 })
    assert((v2 * Vec2 { x: 2, y: 3 }) == Vec2 { x: 6, y: 12 })
    assert((Vec2 { x: 10, y: 9 } / Vec2 { x: 2, y: 3 }) == Vec2 { x: 5, y: 3 })
    assert((Vec2 { x: 10, y: 9 } % Vec2 { x: 3, y: 4 }) == Vec2 { x: 1, y: 1 })

    assert(check_generic<i27>(1, 2))
    assert(check_generic<f54>(1.5e20, 2.5e20))
    assert(check_generic<string>("apple", "banana"))
    assert(check_generic<(string, Vec2)>(("a", Vec2 { x: 1, y: 9 }), ("b", Vec2 { x: 0, y: 0 })))
    assert(Color.Red == Color.Red and Color.Red != Color.Blue)
    val _ch = Color.Green.hash()

    var map = IntPairMap { keys: list<string>.new(), vals: list<i27>.new() }
    map["alpha"] = 10
    map["beta"] = 20
    map["alpha"] = 99
    assert_eq(map["alpha"], 99)
    assert_eq(map["beta"], 20)
    assert_eq(map[1], 20)
    return 0
}
"#;
    let (code, _) = run_tril(src);
    assert_eq!(code, 0);

    // Missing super-interface `Eq` when implementing `Ord` must fail.
    let missing_sup = tril::check(
        r#"
struct S : Ord {
    x: i27
    func cmp(self, other: Self) -> trit { return self.x.cmp(other.x) }
}
func main() -> i27 { return 0 }
"#,
    )
    .unwrap_err();
    assert!(missing_sup.message.contains("Eq"), "{missing_sup}");

    // Cyclic super-interfaces must fail cleanly.
    let cycle_sup = tril::check(
        r#"
interface A : B { func a(self) -> i27 }
interface B : A { func b(self) -> i27 }
func main() -> i27 { return 0 }
"#,
    )
    .unwrap_err();
    assert!(cycle_sup.message.contains("cyclic"), "{cycle_sup}");

    // Indexed write on immutable `val` map must be rejected.
    let imm_idx = tril::check(
        r#"
struct M : IndexMut<i27, i27> {
    var x: i27
    func index_set(var self, k: i27, move value: i27) -> unit { self.x = k + value }
}
func main() -> i27 {
    val m = M { x: 0 }
    m[1] = 2
    return 0
}
"#,
    )
    .unwrap_err();
    assert!(imm_idx.message.contains("immutable"), "{imm_idx}");
}

#[test]
fn assert_assert_eq_and_panic_diagnostics_and_backtrace() {
    // Passing assertions + non-consuming string assert_eq + diverging if/match expressions.
    let pass_src = r#"
func pick(flag: bool, x: i27) -> i27 {
    val v = if flag { x } else { panic("unreachable else") }
    return match flag {
        true -> v + 1,
        false -> panic("unreachable match"),
    }
}

func main() -> i27 {
    assert(true)
    assert(true, "fine")
    val s = "hello"
    assert_eq(s, "hello")
    assert_eq(s.len(), 5)
    assert_eq((1, s.clone()), (1, "hello"))
    assert_eq(pick(true, 41), 42)
    return 0
}
"#;
    let (code, _) = run_tril(pass_src);
    assert_eq!(code, 0);

    // Failing `assert_eq` & `panic` verified via btvm --symbols -> stderr + ATI v1 backtrace.
    let tmp = TempDir::new("diag");
    let btvm_exe = ensure_btvm_binary();

    let aeq_src = tmp.0.join("aeq_fail.tril");
    fs::write(
        &aeq_src,
        r#"
func check_val(x: i27) -> unit {
    assert_eq(x, 99, "wrong number")
}

func main() -> i27 {
    check_val(42)
    return 0
}
"#,
    )
    .unwrap();
    let aeq_tef = tmp.0.join("aeq_fail.tef");
    let aeq_map = tmp.0.join("aeq_fail.map");
    let build_aeq = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            aeq_src.into_os_string(),
            OsString::from("-o"),
            aeq_tef.clone().into_os_string(),
            OsString::from("--emit-map"),
            aeq_map.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        build_aeq.status.success(),
        "{}",
        String::from_utf8_lossy(&build_aeq.stderr)
    );
    let run_aeq = Command::new(&btvm_exe)
        .args([
            OsString::from("run"),
            aeq_tef.into_os_string(),
            OsString::from("--symbols"),
            aeq_map.into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(!run_aeq.status.success());
    let err_aeq = String::from_utf8_lossy(&run_aeq.stderr);
    assert!(err_aeq.contains("aeq_fail.tril:3"), "{err_aeq}");
    assert!(err_aeq.contains("wrong number"), "{err_aeq}");
    assert!(err_aeq.contains("left: 42"), "{err_aeq}");
    assert!(err_aeq.contains("right: 99"), "{err_aeq}");
    assert!(err_aeq.contains("Fault=SoftwareTrap"), "{err_aeq}");
    assert!(err_aeq.contains("trap code=-102"), "{err_aeq}");
    assert!(err_aeq.contains("Backtrace:"), "{err_aeq}");

    let panic_src = tmp.0.join("panic_fail.tril");
    fs::write(
        &panic_src,
        r#"
func boom() -> i27 {
    panic("fatal error")
}

func main() -> i27 {
    return boom()
}
"#,
    )
    .unwrap();
    let panic_tef = tmp.0.join("panic_fail.tef");
    let panic_map = tmp.0.join("panic_fail.map");
    let build_panic = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            panic_src.into_os_string(),
            OsString::from("-o"),
            panic_tef.clone().into_os_string(),
            OsString::from("--emit-map"),
            panic_map.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        build_panic.status.success(),
        "{}",
        String::from_utf8_lossy(&build_panic.stderr)
    );
    let run_panic = Command::new(&btvm_exe)
        .args([
            OsString::from("run"),
            panic_tef.into_os_string(),
            OsString::from("--symbols"),
            panic_map.into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(!run_panic.status.success());
    let err_p = String::from_utf8_lossy(&run_panic.stderr);
    assert!(err_p.contains("panic at"), "{err_p}");
    assert!(err_p.contains("panic_fail.tril:3: fatal error"), "{err_p}");
    assert!(err_p.contains("trap code=-100"), "{err_p}");
    assert!(err_p.contains("Backtrace:"), "{err_p}");
}

#[test]
fn cross_tlib_and_dyna_stage1_abi() {
    let tmp = TempDir::new("abi");
    let btvm_exe = ensure_btvm_binary();
    let dyna_dir = tmp.0.join("dlls");
    fs::create_dir_all(&dyna_dir).unwrap();

    // 1. `.tlib` with pub type alias, interface default method, tuples, closures, and `extend Add`.
    let tlib_src = tmp.0.join("mathlib.tril");
    fs::write(
        &tlib_src,
        r#"
pub type Pair<T> = (T, T)

pub interface Bonus {
    func core(self) -> i27
    func doubled(self) -> i27 {
        return self.core() * 2
    }
}

pub struct Vec2 {
    pub val x: i27
    pub val y: i27
}

pub extend Vec2 : Add {
    func add(self, rhs: Self) -> Self {
        return Vec2 { x: self.x + rhs.x, y: self.y + rhs.y }
    }
}

pub func swap_pair(p: (i27, string)) -> (string, i27) {
    return (p.1.clone(), p.0 + 1)
}

pub func apply_twice(f: func(i27) -> i27, x: i27) -> i27 {
    return f(f(x))
}
"#,
    )
    .unwrap();
    let math_tlib = tmp.0.join("mathlib.tlib");
    let build_tlib = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            tlib_src.into_os_string(),
            OsString::from("--kind"),
            OsString::from("lib"),
            OsString::from("-o"),
            math_tlib.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        build_tlib.status.success(),
        "{}",
        String::from_utf8_lossy(&build_tlib.stderr)
    );

    // 2. `.dyna` DLL with tuples, function values, concrete `extend Vec2: Add + Eq`, and v1->v2 hot-swap.
    let dyna_src = tmp.0.join("dynmod.tril");
    fs::write(
        &dyna_src,
        r#"
pub struct Pt {
    pub val x: i27
    pub val y: i27
}

pub extend Pt : Add {
    func add(self, rhs: Self) -> Self {
        return Pt { x: self.x + rhs.x, y: self.y + rhs.y }
    }
}

pub extend Pt : Eq {
    func eq(self, other: Self) -> bool {
        return self.x == other.x and self.y == other.y
    }
}

pub func make_tuple(a: i27, b: i27) -> (i27, i27) {
    return (a + 1, b + 2)
}

pub func run_cb(f: func(i27) -> i27, x: i27) -> i27 {
    return f(x) + 100
}
"#,
    )
    .unwrap();
    let dyn_path = dyna_dir.join("dynmod.dyna");
    let build_dyn = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            dyna_src.clone().into_os_string(),
            OsString::from("--kind"),
            OsString::from("dyna"),
            OsString::from("-o"),
            dyn_path.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        build_dyn.status.success(),
        "{}",
        String::from_utf8_lossy(&build_dyn.stderr)
    );

    let app_src = tmp.0.join("app.tril");
    fs::write(
        &app_src,
        r#"
use std.io.println
use mathlib.{Bonus, Pair, Vec2, swap_pair, apply_twice}
use dynmod.{Pt, make_tuple, run_cb}

struct Boxed : Bonus {
    v: i27
    func core(self) -> i27 { return self.v }
}

func inc(x: i27) -> i27 { return x + 1 }

func main() -> i27 {
    val bx = Boxed { v: 12 }
    assert_eq(bx.doubled(), 24)
    val p: Pair<i27> = (3, 4)
    val v = Vec2 { x: p.0, y: p.1 } + Vec2 { x: 1, y: 2 }
    assert_eq(v.x + v.y, 10)
    val sw = swap_pair((7, "ok"))
    assert_eq(sw.0, "ok")
    assert_eq(sw.1, 8)
    assert_eq(apply_twice(inc, 5), 7)

    val pt_sum = Pt { x: 2, y: 3 } + Pt { x: 4, y: 5 }
    assert(pt_sum == Pt { x: 6, y: 8 })
    val dt = make_tuple(10, 20)
    assert_eq(dt.0 + dt.1, 33)
    val cb_res = run_cb(inc, 5)
    println("cb=${cb_res}")
    return 0
}
"#,
    )
    .unwrap();
    let app_tef = tmp.0.join("app.tef");
    let build_app = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            app_src.into_os_string(),
            OsString::from("--tlib"),
            OsString::from(format!("mathlib={}", math_tlib.display())),
            OsString::from("--dyna"),
            OsString::from(format!("dynmod={}", dyn_path.display())),
            OsString::from("-o"),
            app_tef.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        build_app.status.success(),
        "{}",
        String::from_utf8_lossy(&build_app.stderr)
    );

    let run1 = Command::new(&btvm_exe)
        .args([
            OsString::from("run"),
            app_tef.clone().into_os_string(),
            OsString::from("--dyna-dir"),
            dyna_dir.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        run1.status.success(),
        "{}",
        String::from_utf8_lossy(&run1.stderr)
    );
    assert_eq!(String::from_utf8(run1.stdout).unwrap(), "cb=106\n");

    // Verify tuple vs struct ABI mismatch detection in `.dyna` link check.
    fs::write(
        &dyna_src,
        r#"
pub struct Pt { pub val x: i27, pub val y: i27 }
pub extend Pt : Add { func add(self, rhs: Self) -> Self { return self } }
pub extend Pt : Eq { func eq(self, other: Self) -> bool { return true } }
pub func make_tuple(a: i27, b: i27) -> Pt { return Pt { x: a, y: b } }
pub func run_cb(f: func(i27) -> i27, x: i27) -> i27 { return f(x) }
"#,
    )
    .unwrap();
    let build_bad = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            dyna_src.into_os_string(),
            OsString::from("--kind"),
            OsString::from("dyna"),
            OsString::from("-o"),
            dyn_path.into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(build_bad.status.success());

    let run_bad = Command::new(&btvm_exe)
        .args([
            OsString::from("run"),
            app_tef.into_os_string(),
            OsString::from("--dyna-dir"),
            dyna_dir.into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(!run_bad.status.success());
    let bad_err = String::from_utf8_lossy(&run_bad.stderr);
    assert!(bad_err.contains("ABI mismatch"), "{bad_err}");
}
