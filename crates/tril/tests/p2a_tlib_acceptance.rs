//! Phase 2A end-to-end acceptance tests for `.tlib` precompiled static libraries.

use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use btvm::tef::TefProgram;
use btvm::vm::{ExecState, Vm};
use tasm::tlib::{StubKind, TlibArchive};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("tril-p2a-{tag}-{}-{stamp}", std::process::id()));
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

fn compile_and_run_tef(tef_path: &PathBuf) -> (i64, Vec<u8>) {
    let bytes = fs::read(tef_path).unwrap();
    let tef = TefProgram::from_bytes(&bytes).unwrap();
    // Ensure linked TEF disassembles losslessly without error.
    let dis = tasm::disassemble(&tef);
    assert!(!dis.trim().is_empty());

    let mut vm = Vm::load(&tef).unwrap();
    let state = vm.run();
    assert_eq!(state, ExecState::Halted, "VM halted abnormally: {state:?}");
    (vm.exit_code().unwrap(), bytes)
}

#[test]
fn tlib_zero_source_globals_private_fields_vtables_generics_gc_and_map() {
    let tmp = TempDir::new("full");
    let lib_dir = tmp.0.join("math_kit_src");
    let sub_dir = lib_dir.join("inner");
    fs::create_dir_all(&sub_dir).unwrap();

    fs::write(
        sub_dir.join("ops.tril"),
        r#"
pub func add_mul(a: i27, b: i27, factor: i27) -> i27 {
    return (a + b) * factor
}
"#,
    )
    .unwrap();

    fs::write(
        lib_dir.join("lib.tril"),
        r#"
use inner.ops

pub val TAX_BASE: i27 = 10
pub var COUNTER: i27 = 100
val PRIVATE_SCALE: i27 = 3

func secret_helper(x: i27) -> i27 {
    return x * PRIVATE_SCALE + 77777
}

pub interface Scorable {
    func score(self) -> i27
}

struct HiddenPair {
    a: i27
    b: i27
}

pub struct Vault : Scorable {
    secret: HiddenPair
    pub val tag: i27

    pub func new(tag: i27, seed: i27) -> Vault {
        val hp = HiddenPair { a: seed, b: secret_helper(seed) }
        return Vault { secret: hp, tag: tag }
    }

    pub func total(self) -> i27 {
        return self.tag + self.secret.a + self.secret.b
    }

    pub func score(self) -> i27 {
        return self.tag * 10 + self.secret.a
    }
}

pub enum Mode {
    Fast
    Exact(v: i27)

    pub func eval(self, x: i27) -> i27 {
        match self {
            Mode.Fast -> return x * 2
            Mode.Exact(v) -> return x + v
        }
    }
}

pub func bump_counter(delta: i27) -> i27 {
    COUNTER += delta
    return COUNTER
}

pub func scaled_pair(a: i27, b: i27) -> i27 {
    return ops.add_mul(a, b, PRIVATE_SCALE)
}

pub func id<T>(x: T) -> T {
    return x
}

pub struct Boxed<T> {
    pub val inner: T
    pub func unpack(self) -> T {
        return self.inner
    }
}

pub func unused_heavy(x: i27) -> i27 {
    var acc: i27 = 99991
    var i: i27 = 0
    while i < 8 {
        acc += x + i * 17
        i += 1
    }
    return acc
}
"#,
    )
    .unwrap();

    let tlib_path = tmp.0.join("math_kit.tlib");
    let build_lib = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            lib_dir.join("lib.tril").into_os_string(),
            OsString::from("--kind"),
            OsString::from("lib"),
            OsString::from("-o"),
            tlib_path.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        build_lib.status.success(),
        "talc build --kind lib failed:\n{}",
        String::from_utf8_lossy(&build_lib.stderr)
    );

    // 1. Validate pure 5T/Byte `.tlib` format and zero-body / zero-private leak guarantees.
    let tlib_bytes = fs::read(&tlib_path).unwrap();
    assert!(TlibArchive::is_tlib_bytes(&tlib_bytes));
    let archive = TlibArchive::from_bytes(&tlib_bytes).unwrap();
    assert!(
        archive
            .stubs
            .iter()
            .any(|s| s.kind == StubKind::InterfaceHeader),
        "expected InterfaceHeader stub"
    );
    assert!(
        archive
            .stubs
            .iter()
            .any(|s| s.kind == StubKind::GenericTemplate),
        "expected GenericTemplate stub"
    );
    for stub in &archive.stubs {
        assert!(
            !stub.content.contains("77777"),
            "leaked private constant: {}",
            stub.content
        );
        assert!(
            !stub.content.contains("secret_helper"),
            "leaked private fn: {}",
            stub.content
        );
        assert!(
            !stub.content.contains("PRIVATE_SCALE"),
            "leaked private global: {}",
            stub.content
        );
        assert!(
            !stub.content.contains("99991"),
            "leaked non-generic body: {}",
            stub.content
        );
    }

    // 2. Delete original library source tree completely!
    fs::remove_dir_all(&lib_dir).unwrap();
    assert!(!lib_dir.exists());

    // 3. Verify private encapsulation is still enforced when checking against `.tlib` only.
    let bad_dir = tmp.0.join("bad_consumer");
    fs::create_dir_all(&bad_dir).unwrap();
    let bad_src = bad_dir.join("main.tril");
    fs::write(
        &bad_src,
        r#"
use math_kit.Vault
func main() -> i27 {
    val v = Vault.new(1, 2)
    return v.secret.a
}
"#,
    )
    .unwrap();
    let mut tlib_arg = OsString::from("math_kit=");
    tlib_arg.push(&tlib_path);
    let bad_chk = Command::new(talc_exe())
        .args([
            OsString::from("check"),
            bad_src.into_os_string(),
            OsString::from("--tlib"),
            tlib_arg.clone(),
        ])
        .output()
        .unwrap();
    assert!(
        !bad_chk.status.success(),
        "accessing private field should fail check"
    );

    // 4. Compile & execute consumer binary against deleted-source `.tlib`.
    let app_dir = tmp.0.join("app");
    fs::create_dir_all(&app_dir).unwrap();
    let app_src = app_dir.join("main.tril");
    let app_tef = tmp.0.join("app.tef");
    let app_map = tmp.0.join("app.map");
    fs::write(
        &app_src,
        r#"
use math_kit
use math_kit.{Scorable, Vault, Mode, Boxed, id}

func main() -> i27 {
    // Globals + __tlib_init runtime initialization
    if math_kit.TAX_BASE != 10 { return 1 }
    if math_kit.COUNTER != 100 { return 2 }
    if math_kit.bump_counter(5) != 105 { return 3 }
    if math_kit.COUNTER != 105 { return 4 }

    // Private fields layout (`HiddenPair`) + submodule inside `.tlib`
    val v = Vault.new(2, 1)
    if v.tag != 2 { return 5 }
    // seed=1 => hp.a=1, hp.b=1*3+77777=77780 => total=2+1+77780=77783
    if v.total() != 77783 { return 6 }

    // Dynamic dispatch across `.tlib` interface vtable
    val view: Scorable = v as Scorable
    if view.score() != 21 { return 7 }

    // Enum methods & submodule call
    val m = Mode.Exact(9)
    if m.eval(4) != 13 { return 8 }
    if math_kit.scaled_pair(3, 4) != 21 { return 9 }

    // Monomorphized generic function & generic struct from `.tlib` GenericTemplate
    if id<i27>(42) != 42 { return 10 }
    val b = Boxed<Vault> { inner: Vault.new(7, 2) }
    val inner_v = b.unpack()
    if inner_v.tag != 7 { return 11 }
    // seed=2 => hp.a=2, hp.b=2*3+77777=77783 => 7+2+77783=77792
    if inner_v.total() != 77792 { return 12 }

    return 0
}
"#,
    )
    .unwrap();

    let build_app = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            app_src.into_os_string(),
            OsString::from("--tlib"),
            tlib_arg,
            OsString::from("-o"),
            app_tef.clone().into_os_string(),
            OsString::from("--emit-map"),
            app_map.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        build_app.status.success(),
        "talc build consumer failed:\n{}",
        String::from_utf8_lossy(&build_app.stderr)
    );

    let (exit_code, _tef_bytes) = compile_and_run_tef(&app_tef);
    assert_eq!(
        exit_code, 0,
        "consumer exited with failure code {exit_code}"
    );

    // 5. Verify GC-sections excluded `unused_heavy` and symbol map contains app entry.
    let map_text = fs::read_to_string(&app_map).unwrap();
    assert!(map_text.contains("__fn_main"), "{map_text}");
    assert!(
        !map_text.contains("unused_heavy"),
        "unused exported .tlib function should be stripped by GC-sections:\n{map_text}"
    );
}

#[test]
fn multi_tlib_isolation_and_abi_mismatch_rejection() {
    let tmp = TempDir::new("multi_abi");
    let lib1_dir = tmp.0.join("lib1");
    let lib2_dir = tmp.0.join("lib2");
    fs::create_dir_all(&lib1_dir).unwrap();
    fs::create_dir_all(&lib2_dir).unwrap();

    // Intentionally give BOTH libraries identical module names (`lib.tril`), identical private fn names (`helper`),
    // and identical public fn names (`compute`).
    fs::write(
        lib1_dir.join("lib.tril"),
        "var BIAS: i27 = 5\nfunc helper(x: i27) -> i27 { return x + BIAS }\npub func compute(x: i27) -> i27 { return helper(x) }\n",
    )
    .unwrap();
    fs::write(
        lib2_dir.join("lib.tril"),
        "var BIAS: i27 = 100\nfunc helper(x: i27) -> i27 { return x * 2 + BIAS }\npub func compute(x: i27) -> i27 { return helper(x) }\n",
    )
    .unwrap();

    let tlib1 = tmp.0.join("same_name_a.tlib");
    let tlib2 = tmp.0.join("same_name_b.tlib");
    for (src_dir, out_tlib) in [(&lib1_dir, &tlib1), (&lib2_dir, &tlib2)] {
        let out = Command::new(talc_exe())
            .args([
                OsString::from("build"),
                src_dir.join("lib.tril").into_os_string(),
                OsString::from("--kind"),
                OsString::from("lib"),
                OsString::from("-o"),
                out_tlib.clone().into_os_string(),
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    fs::remove_dir_all(&lib1_dir).unwrap();
    fs::remove_dir_all(&lib2_dir).unwrap();

    let app_dir = tmp.0.join("app");
    fs::create_dir_all(&app_dir).unwrap();
    let app_src = app_dir.join("main.tril");
    let app_tef = tmp.0.join("multi.tef");
    fs::write(
        &app_src,
        "use one\nuse two\nfunc main() -> i27 {\n    val a = one.compute(10)\n    val b = two.compute(10)\n    if a != 15 { return 1 }\n    if b != 120 { return 2 }\n    return 0\n}\n",
    )
    .unwrap();

    let mut arg1 = OsString::from("one=");
    arg1.push(&tlib1);
    let mut arg2 = OsString::from("two=");
    arg2.push(&tlib2);

    let ok_build = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            app_src.clone().into_os_string(),
            OsString::from("--tlib"),
            arg1,
            OsString::from("--tlib"),
            arg2.clone(),
            OsString::from("-o"),
            app_tef.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        ok_build.status.success(),
        "multi-tlib link failed:\n{}",
        String::from_utf8_lossy(&ok_build.stderr)
    );
    let (exit_code, _) = compile_and_run_tef(&app_tef);
    assert_eq!(exit_code, 0);

    // Corrupt export ABI fingerprint in `tlib1` while leaving stub unchanged -> static linker rejects!
    let mut corrupted = TlibArchive::from_bytes(&fs::read(&tlib1).unwrap()).unwrap();
    for exp in &mut corrupted.exports {
        if exp.name.contains("compute") {
            exp.abi_fingerprint ^= 12345;
        }
    }
    let bad_tlib = tmp.0.join("tampered.tlib");
    fs::write(&bad_tlib, corrupted.to_bytes().unwrap()).unwrap();
    let mut bad_arg = OsString::from("one=");
    bad_arg.push(&bad_tlib);

    let bad_build = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            app_src.into_os_string(),
            OsString::from("--tlib"),
            bad_arg,
            OsString::from("--tlib"),
            arg2,
            OsString::from("-o"),
            tmp.0.join("should_fail.tef").into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(!bad_build.status.success(), "tampered ABI should fail link");
    let stderr = String::from_utf8_lossy(&bad_build.stderr);
    assert!(
        stderr.contains("ABI fingerprint mismatch") || stderr.contains("abi"),
        "expected ABI mismatch error, got:\n{stderr}"
    );
}
