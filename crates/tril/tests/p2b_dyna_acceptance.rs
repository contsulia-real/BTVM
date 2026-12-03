//! Phase 2B end-to-end acceptance tests for `.dyna` runtime dynamic shared libraries.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use btvm::dyna::DynaImage;
use btvm::host::MemoryHost;
use btvm::tef::TefProgram;
use btvm::vm::{ExecState, ScheduleMode, Vm};
use tasm::cli::run_args;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("tril-p2b-{tag}-{}-{stamp}", std::process::id()));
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

fn ensure_btvm_binary(scratch: &Path) -> PathBuf {
    let talc_path = Path::new(talc_exe());
    let exe_name = format!("btvm{}", std::env::consts::EXE_SUFFIX);
    if let Some(parent) = talc_path.parent() {
        let direct = parent.join(&exe_name);
        if direct.is_file() {
            return direct;
        }
        if parent.file_name().is_some_and(|n| n == "deps")
            && let Some(grand) = parent.parent()
        {
            let up = grand.join(&exe_name);
            if up.is_file() {
                return up;
            }
        }
    }

    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let target = scratch.join("btvm_target");
    let offline = std::env::var("CARGO_NET_OFFLINE").as_deref() == Ok("true");
    let mut cmd = Command::new(env!("CARGO"));
    cmd.current_dir(&workspace)
        .env("RUSTC_WRAPPER", "")
        .env("CARGO_INCREMENTAL", "0")
        .arg("build");
    if offline {
        cmd.arg("--offline");
    }
    let out = cmd
        .args(["--bin", "btvm", "--target-dir"])
        .arg(&target)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "failed to build btvm binary: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    target.join("debug").join(&exe_name)
}

#[test]
fn dyna_build_inspect_wx_refcount_abi_errors_concurrent_and_stdhost_isolation() {
    let tmp = TempDir::new("dyna");
    let plugin_dir = tmp.0.join("plugin_src");
    let inner_dir = plugin_dir.join("inner");
    fs::create_dir_all(&inner_dir).unwrap();

    fs::write(
        inner_dir.join("helper.tril"),
        r#"
pub func mul_add(a: i27, b: i27, c: i27) -> i27 {
    return a * b + c
}
"#,
    )
    .unwrap();

    fs::write(
        plugin_dir.join("lib.tril"),
        r#"
use inner.helper

var ACC: i27 = 50

pub func bump_zero() -> unit {
    ACC = ACC + 5
}

pub func bump_by(delta: i27) -> unit {
    ACC = ACC + delta
}

pub func read_acc() -> i27 {
    return ACC
}

pub func inc1(x: i27) -> i27 {
    return x + ACC
}

pub func combine2(a: i27, b: i27) -> i27 {
    return a * 10 + b
}

pub func fused3(a: i27, b: i27, c: i27) -> i27 {
    return helper.mul_add(a, b, c)
}
"#,
    )
    .unwrap();

    let dyna_dir = tmp.0.join("dyna_repo");
    fs::create_dir_all(&dyna_dir).unwrap();
    let dyna_path = dyna_dir.join("plugin.dyna");

    // 1. `talc check --kind dyna` and `talc build --kind dyna`
    let check_out = Command::new(talc_exe())
        .args([
            OsString::from("check"),
            plugin_dir.join("lib.tril").into_os_string(),
            OsString::from("--kind"),
            OsString::from("dyna"),
        ])
        .output()
        .unwrap();
    assert!(
        check_out.status.success(),
        "talc check --kind dyna failed: {}",
        String::from_utf8_lossy(&check_out.stderr)
    );

    let build_out = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            plugin_dir.join("lib.tril").into_os_string(),
            OsString::from("--kind"),
            OsString::from("dyna"),
            OsString::from("-o"),
            dyna_path.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        build_out.status.success(),
        "talc build --kind dyna failed: {}",
        String::from_utf8_lossy(&build_out.stderr)
    );

    // 2. Verify DynaImage container & strict W^X invariant & `tasm --inspect`
    let dyna_bytes = fs::read(&dyna_path).unwrap();
    assert!(DynaImage::is_dyna_bytes(&dyna_bytes));
    let image = DynaImage::from_bytes(&dyna_bytes).unwrap();
    image.validate().unwrap();
    assert!(image.exports.iter().any(|e| e.name == "fused3"));
    for seg in &image.segments {
        assert!(
            !(seg.perms.write && seg.perms.exec),
            "W^X violated on dyna segment: {seg:?}"
        );
    }

    let mut inspect_out = Vec::new();
    let mut inspect_err = Vec::new();
    let inspect_status = run_args(
        [
            OsString::from("--inspect"),
            dyna_path.clone().into_os_string(),
        ],
        &mut inspect_out,
        &mut inspect_err,
    );
    assert_eq!(inspect_status, 0);
    let inspect_text = String::from_utf8(inspect_out).unwrap();
    assert!(inspect_text.contains("DYNA v1\n"), "{inspect_text}");
    assert!(inspect_text.contains("Exports:"), "{inspect_text}");
    assert!(inspect_text.contains("fused3"), "{inspect_text}");
    assert!(inspect_text.contains("Relocs:"), "{inspect_text}");
    assert!(inspect_text.contains("Stubs:"), "{inspect_text}");

    // 3. Build host program testing typed calls, init globals, refcounting, ABI/ENOENT/EACCES,
    //    deferred close, and 4-controller concurrent `call_raw_i27_2` calls.
    let host_src = tmp.0.join("host.tril");
    fs::write(
        &host_src,
        r#"
use std.dyna.{DynaLib, ABI_ANY, ABI_I27_1, ABI_I27_2, call_raw_i27_2}
use std.parallel.{AtomicI27, JoinOutcome, Scope, Task}
use std.sys.{EACCES, EINVAL, ENOENT}

struct DynaTask {
    fn_addr: i27
    a: i27
    b: i27
    sum: var ptr<AtomicI27>
}

extend DynaTask: Task {
    func run(var self) -> i27 {
        val v = call_raw_i27_2(self.fn_addr, self.a, self.b)
        unsafe { (*self.sum).fetch_add(v) }
        return v
    }
}

func run_all() -> Result<i27, Error> {
    // Path traversal rejection -> EACCES
    match DynaLib.open_default("../plugin.dyna") {
        Result.Ok(_bad) -> { return Ok(1) }
        Result.Err(err) -> {
            if err.code != EACCES { return Ok(2) }
        }
    }

    // Open + refcount dedup
    val lib1 = DynaLib.open_default("plugin.dyna")?
    val lib2 = DynaLib.open_default("plugin.dyna")?
    if lib1.raw_handle() != lib2.raw_handle() { return Ok(5) }

    // Init hook initialized ACC = 50
    if lib1.call_i27_0("read_acc")? != 50 { return Ok(6) }
    lib1.call_unit_0("bump_zero")?
    lib1.call_unit_1("bump_by", 15)?
    if lib1.call_i27_1("inc1", 7)? != 77 { return Ok(10) }
    if lib1.call_i27_2("combine2", 3, 4)? != 34 { return Ok(12) }
    if lib1.call_i27_3("fused3", 3, 5, 2)? != 17 { return Ok(14) }

    // ABI mismatch -> EINVAL; unknown symbol -> ENOENT
    match lib1.resolve_raw("combine2", ABI_I27_1) {
        Result.Ok(_) -> { return Ok(16) }
        Result.Err(err) -> {
            if err.code != EINVAL { return Ok(17) }
        }
    }
    match lib1.resolve_raw("nonexistent_fn", ABI_ANY) {
        Result.Ok(_) -> { return Ok(18) }
        Result.Err(err) -> {
            if err.code != ENOENT { return Ok(19) }
        }
    }

    // Close first ref; second ref stays usable
    lib1.close()?
    if lib2.call_i27_2("combine2", 6, 8)? != 68 { return Ok(21) }

    // 4-controller concurrent calls to resolved function pointer
    val fn_addr = lib2.resolve_raw("combine2", ABI_I27_2)?
    var sum = AtomicI27.new(0)
    val sum_ptr = unsafe { var_ptr_of(sum) }
    var w0 = DynaTask { fn_addr: fn_addr, a: 1, b: 1, sum: sum_ptr }
    var w1 = DynaTask { fn_addr: fn_addr, a: 2, b: 2, sum: sum_ptr }
    var w2 = DynaTask { fn_addr: fn_addr, a: 3, b: 3, sum: sum_ptr }
    var w3 = DynaTask { fn_addr: fn_addr, a: 4, b: 4, sum: sum_ptr }
    var scope = Scope.new()
    scope.spawn(w0 as var Task)?
    scope.spawn(w1 as var Task)?
    scope.spawn(w2 as var Task)?
    scope.spawn(w3 as var Task)?
    val outcomes = scope.join_all()?
    for outcome in outcomes {
        match outcome {
            JoinOutcome.Completed(_) -> {}
            JoinOutcome.Faulted -> { return Ok(29) }
        }
    }
    if sum.load() != 110 { return Ok(30) }

    // Deferred close safely tears down after scheduling settles
    lib2.close_deferred()?
    return Ok(0)
}

func main() -> i27 {
    match run_all() {
        Result.Ok(code) -> { return code }
        Result.Err(err) -> { return 100 - err.code }
    }
}
"#,
    )
    .unwrap();

    let host_tef_path = tmp.0.join("host.tef");
    let talc_host = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            host_src.into_os_string(),
            OsString::from("-o"),
            host_tef_path.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        talc_host.status.success(),
        "talc build host failed: {}",
        String::from_utf8_lossy(&talc_host.stderr)
    );
    let tef_bytes = fs::read(&host_tef_path).unwrap();
    let program = TefProgram::from_bytes(&tef_bytes).unwrap();

    // Run under MemoryHost with both RoundRobin and BankParallel
    for mode in [ScheduleMode::RoundRobin, ScheduleMode::BankParallel] {
        let mut host = MemoryHost::new();
        let dir_id = host.mount_dyna_dir();
        assert_eq!(dir_id, 0);
        host.insert_dyna(dir_id, "plugin.dyna", dyna_bytes.clone())
            .unwrap();
        let mut vm = Vm::load_with_host(&program, Box::new(host)).unwrap();
        vm.set_schedule_mode(mode);
        let state = vm.run();
        assert_eq!(state, ExecState::Halted, "mode={mode:?} state={state:?}");
        assert_eq!(vm.exit_code(), Some(0), "mode={mode:?}");
    }

    // 4. StdHost CLI isolation check: `--dyna-dir` works, whereas `--dir` alone does not.
    let btvm_exe = ensure_btvm_binary(&tmp.0);
    let ok_cli = Command::new(&btvm_exe)
        .args([
            OsString::from("run"),
            host_tef_path.clone().into_os_string(),
            OsString::from("--dyna-dir"),
            dyna_dir.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        ok_cli.status.success(),
        "btvm run --dyna-dir failed (status={:?}): {}",
        ok_cli.status.code(),
        String::from_utf8_lossy(&ok_cli.stderr)
    );

    let isolated_cli = Command::new(&btvm_exe)
        .args([
            OsString::from("run"),
            host_tef_path.into_os_string(),
            OsString::from("--dir"),
            dyna_dir.into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        !isolated_cli.status.success(),
        "`--dir` alone must not satisfy `SYS_DYNA_OPEN`"
    );
}

#[test]
fn dyna_implicit_dll_zero_source_hotswap_abi_guard_and_transitive_dyna() {
    let tmp = TempDir::new("dll");
    let btvm_exe = ensure_btvm_binary(&tmp.0);
    let dyna_dir = tmp.0.join("dlls");
    fs::create_dir_all(&dyna_dir).unwrap();

    // 1. Build base.dyna exporting global + function
    let base_src = tmp.0.join("base_src");
    fs::create_dir_all(&base_src).unwrap();
    fs::write(
        base_src.join("lib.tril"),
        r#"
pub var BASE_MULT: i27 = 2

pub func scale(x: i27) -> i27 {
    return x * BASE_MULT
}
"#,
    )
    .unwrap();
    let base_dyna = dyna_dir.join("base.dyna");
    let build_base = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            base_src.join("lib.tril").into_os_string(),
            OsString::from("--kind"),
            OsString::from("dyna"),
            OsString::from("-o"),
            base_dyna.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        build_base.status.success(),
        "build base.dyna failed: {}",
        String::from_utf8_lossy(&build_base.stderr)
    );

    // 2. Build greeter.dyna depending transitively on base.dyna via `--dyna`,
    //    exporting globals, structs/methods, interface impl, free funcs, and generics.
    let greeter_src = tmp.0.join("greeter_src");
    fs::create_dir_all(&greeter_src).unwrap();
    let greeter_v1_code = r#"
use base.{BASE_MULT, scale}

pub var GLOBAL_BIAS: i27 = 10

pub interface Scorable {
    func score(self) -> i27
}

pub struct Vault : Scorable {
    secret: i27
    pub val tag: i27

    pub func new(tag: i27, seed: i27) -> Vault {
        return Vault { secret: seed * BASE_MULT, tag: tag }
    }

    pub func read_total(self) -> i27 {
        return self.tag + self.secret + GLOBAL_BIAS
    }

    func score(self) -> i27 {
        return self.secret + GLOBAL_BIAS
    }
}

pub func compute(a: i27, b: i27) -> i27 {
    return scale(a + b) + GLOBAL_BIAS
}

pub func wrap<T>(x: T) -> T {
    return x
}
"#;
    fs::write(greeter_src.join("lib.tril"), greeter_v1_code).unwrap();
    let greeter_dyna = dyna_dir.join("greeter.dyna");
    let build_greeter_v1 = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            greeter_src.join("lib.tril").into_os_string(),
            OsString::from("--kind"),
            OsString::from("dyna"),
            OsString::from("--dyna"),
            OsString::from(format!("base={}", base_dyna.display())),
            OsString::from("-o"),
            greeter_dyna.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        build_greeter_v1.status.success(),
        "build greeter.dyna failed: {}",
        String::from_utf8_lossy(&build_greeter_v1.stderr)
    );

    // Delete both library source trees completely to prove zero-source DLL consumption.
    fs::remove_dir_all(&base_src).unwrap();
    fs::remove_dir_all(&greeter_src).unwrap();

    // 3. Compile consumer binary via implicit `--dyna` (ordinary `use greeter.{...}` code).
    let app_src = tmp.0.join("app.tril");
    fs::write(
        &app_src,
        r#"
use std.io.println
use greeter.{GLOBAL_BIAS, Scorable, Vault, compute, wrap}

func main() -> i27 {
    val a = compute(3, 4)
    val v = Vault.new(5, 6)
    val b = v.read_total()
    val view = v as Scorable
    val c = view.score()
    val g = wrap<i27>(9)
    GLOBAL_BIAS = 100
    val d = compute(1, 2)
    println("a=${a} b=${b} c=${c} g=${g} d=${d}")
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
            OsString::from("--dyna"),
            OsString::from(format!("greeter={}", greeter_dyna.display())),
            OsString::from("-o"),
            app_tef.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        build_app.status.success(),
        "build app.tef failed: {}",
        String::from_utf8_lossy(&build_app.stderr)
    );

    // Run v1 in MemoryHost (with both base.dyna & greeter.dyna mounted).
    let program = TefProgram::from_bytes(&fs::read(&app_tef).unwrap()).unwrap();
    let mut mem_host = MemoryHost::new();
    let d_id = mem_host.mount_dyna_dir();
    mem_host
        .insert_dyna(d_id, "base.dyna", fs::read(&base_dyna).unwrap())
        .unwrap();
    mem_host
        .insert_dyna(d_id, "greeter.dyna", fs::read(&greeter_dyna).unwrap())
        .unwrap();
    let mut vm = Vm::load_with_host(&program, Box::new(mem_host)).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert_eq!(vm.exit_code(), Some(0));

    // Run v1 via StdHost CLI.
    let run_v1 = Command::new(&btvm_exe)
        .args([
            OsString::from("run"),
            app_tef.clone().into_os_string(),
            OsString::from("--dyna-dir"),
            dyna_dir.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        run_v1.status.success(),
        "v1 run failed: {}",
        String::from_utf8_lossy(&run_v1.stderr)
    );
    assert_eq!(
        String::from_utf8(run_v1.stdout).unwrap(),
        "a=24 b=27 c=22 g=9 d=106\n"
    );

    // 4. DLL Hot-Swap: compile v2 of greeter.dyna (same ABI, changed logic & GLOBAL_BIAS=200),
    //    overwrite greeter.dyna on disk, and run the UNMODIFIED app.tef.
    let v2_src = tmp.0.join("greeter_v2_src");
    fs::create_dir_all(&v2_src).unwrap();
    fs::write(
        v2_src.join("lib.tril"),
        r#"
use base.{BASE_MULT, scale}

pub var GLOBAL_BIAS: i27 = 200

pub interface Scorable {
    func score(self) -> i27
}

pub struct Vault : Scorable {
    secret: i27
    pub val tag: i27

    pub func new(tag: i27, seed: i27) -> Vault {
        return Vault { secret: seed * BASE_MULT, tag: tag }
    }

    pub func read_total(self) -> i27 {
        return self.tag + self.secret + GLOBAL_BIAS
    }

    func score(self) -> i27 {
        return self.secret + GLOBAL_BIAS + 5
    }
}

pub func compute(a: i27, b: i27) -> i27 {
    return scale(a + b) + GLOBAL_BIAS + 1000
}

pub func wrap<T>(x: T) -> T {
    return x
}
"#,
    )
    .unwrap();
    let build_v2 = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            v2_src.join("lib.tril").into_os_string(),
            OsString::from("--kind"),
            OsString::from("dyna"),
            OsString::from("--dyna"),
            OsString::from(format!("base={}", base_dyna.display())),
            OsString::from("-o"),
            greeter_dyna.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        build_v2.status.success(),
        "build greeter v2 failed: {}",
        String::from_utf8_lossy(&build_v2.stderr)
    );

    let run_v2 = Command::new(&btvm_exe)
        .args([
            OsString::from("run"),
            app_tef.clone().into_os_string(),
            OsString::from("--dyna-dir"),
            dyna_dir.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        run_v2.status.success(),
        "v2 hot-swap run failed: {}",
        String::from_utf8_lossy(&run_v2.stderr)
    );
    assert_eq!(
        String::from_utf8(run_v2.stdout).unwrap(),
        "a=1214 b=217 c=217 g=9 d=1106\n"
    );

    // 5. ABI Mismatch Guard: change `compute` arity in greeter.dyna, re-run unmodified app.tef.
    let v3_src = tmp.0.join("greeter_v3_src");
    fs::create_dir_all(&v3_src).unwrap();
    fs::write(
        v3_src.join("lib.tril"),
        r#"
use base.{BASE_MULT, scale}

pub var GLOBAL_BIAS: i27 = 200

pub interface Scorable {
    func score(self) -> i27
}

pub struct Vault : Scorable {
    secret: i27
    pub val tag: i27

    pub func new(tag: i27, seed: i27) -> Vault {
        return Vault { secret: seed * BASE_MULT, tag: tag }
    }

    pub func read_total(self) -> i27 {
        return self.tag + self.secret + GLOBAL_BIAS
    }

    func score(self) -> i27 {
        return self.secret + GLOBAL_BIAS
    }
}

pub func compute(a: i27) -> i27 {
    return scale(a) + GLOBAL_BIAS
}

pub func wrap<T>(x: T) -> T {
    return x
}
"#,
    )
    .unwrap();
    let build_v3 = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            v3_src.join("lib.tril").into_os_string(),
            OsString::from("--kind"),
            OsString::from("dyna"),
            OsString::from("--dyna"),
            OsString::from(format!("base={}", base_dyna.display())),
            OsString::from("-o"),
            greeter_dyna.into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(build_v3.status.success());

    let run_v3 = Command::new(&btvm_exe)
        .args([
            OsString::from("run"),
            app_tef.clone().into_os_string(),
            OsString::from("--dyna-dir"),
            dyna_dir.into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(!run_v3.status.success());
    let v3_err = String::from_utf8(run_v3.stderr).unwrap();
    assert!(
        v3_err.contains("ABI mismatch") && v3_err.contains("dynamic link"),
        "{v3_err}"
    );

    // 6. Verify `tasm --inspect` reports TEF v2 metadata, needs & imports, and `tasm -d` round-trips cleanly.
    let mut tef_inspect_out = Vec::new();
    let mut tef_inspect_err = Vec::new();
    assert_eq!(
        run_args(
            [
                OsString::from("--inspect"),
                app_tef.clone().into_os_string()
            ],
            &mut tef_inspect_out,
            &mut tef_inspect_err,
        ),
        0
    );
    let tef_inspect_text = String::from_utf8(tef_inspect_out).unwrap();
    assert!(tef_inspect_text.contains("TEF v2\n"), "{tef_inspect_text}");
    assert!(
        tef_inspect_text.contains("Dynamic Needs:"),
        "{tef_inspect_text}"
    );
    assert!(tef_inspect_text.contains("greeter"), "{tef_inspect_text}");

    let disasm_tasm = tasm::disassemble_bytes(&fs::read(&app_tef).unwrap()).unwrap();
    let reassembled_tef = tasm::assemble(&disasm_tasm).unwrap();
    assert_eq!(
        reassembled_tef.to_bytes().unwrap(),
        fs::read(&app_tef).unwrap()
    );
}

#[test]
fn dyna_multi_version_coexistence_init_fini_lifecycle_and_semver_guards() {
    let tmp = TempDir::new("multiver");
    let btvm_exe = ensure_btvm_binary(&tmp.0);

    // 1. Multi-version coexistence (`math@1.2.0` + `math@2.0.0` simultaneously in one VM process)
    let mv_store = tmp.0.join("mv_store");
    let v1_src = tmp.0.join("math_v1_src");
    let v2_src = tmp.0.join("math_v2_src");
    fs::create_dir_all(&v1_src).unwrap();
    fs::create_dir_all(&v2_src).unwrap();
    fs::write(
        v1_src.join("lib.tril"),
        "pub func calc(x: i27) -> i27 { return x * 10 + 1 }\n",
    )
    .unwrap();
    fs::write(
        v2_src.join("lib.tril"),
        "pub func calc(x: i27) -> i27 { return x * 100 + 2 }\n",
    )
    .unwrap();

    let v1_raw = tmp.0.join("math_v1.dyna");
    let v2_raw = tmp.0.join("math_v2.dyna");
    for (src, ver, out) in [(&v1_src, "1.2.0", &v1_raw), (&v2_src, "2.0.0", &v2_raw)] {
        let status = Command::new(talc_exe())
            .args([
                OsString::from("build"),
                src.join("lib.tril").into_os_string(),
                OsString::from("--kind"),
                OsString::from("dyna"),
                OsString::from("--pkg-name"),
                OsString::from("math"),
                OsString::from("--pkg-version"),
                OsString::from(ver),
                OsString::from("-o"),
                out.clone().into_os_string(),
            ])
            .output()
            .unwrap();
        assert!(
            status.status.success(),
            "build math@{ver} failed: {}",
            String::from_utf8_lossy(&status.stderr)
        );
    }

    for raw in [&v1_raw, &v2_raw] {
        let img = DynaImage::from_bytes(&fs::read(raw).unwrap()).unwrap();
        let dir = mv_store.join(img.meta.store_key());
        fs::create_dir_all(&dir).unwrap();
        fs::copy(raw, dir.join("math.dyna")).unwrap();
    }

    let mv_app_src = tmp.0.join("mv_app.tril");
    fs::write(
        &mv_app_src,
        "use std.io.println\nuse math_v1\nuse math_v2\n\nfunc main() -> i27 {\n    val a = math_v1.calc(3)\n    val b = math_v2.calc(3)\n    println(\"v1=${a} v2=${b}\")\n    return 0\n}\n",
    )
    .unwrap();
    let mv_tef = tmp.0.join("mv_app.tef");
    let build_mv = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            mv_app_src.into_os_string(),
            OsString::from("--dyna"),
            OsString::from(format!("math_v1={}:^1.2.0", v1_raw.display())),
            OsString::from("--dyna"),
            OsString::from(format!("math_v2={}:^2.0.0", v2_raw.display())),
            OsString::from("-o"),
            mv_tef.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        build_mv.status.success(),
        "build mv_app failed: {}",
        String::from_utf8_lossy(&build_mv.stderr)
    );
    let run_mv = Command::new(&btvm_exe)
        .args([
            OsString::from("run"),
            mv_tef.into_os_string(),
            OsString::from("--no-local-dyna"),
            OsString::from("--store"),
            mv_store.into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        run_mv.status.success(),
        "mv run failed: {}",
        String::from_utf8_lossy(&run_mv.stderr)
    );
    assert_eq!(String::from_utf8(run_mv.stdout).unwrap(), "v1=31 v2=302\n");

    // 2. Topological init & reverse topological fini (`app -> mid -> leaf`),
    //    bare `btvm run` local `./dyna` auto-mount vs `--no-local-dyna`, SemVer mismatch & patch hot-swap.
    let app_dir = tmp.0.join("lifecycle_app");
    let local_store = app_dir.join("dyna");
    let leaf_src = tmp.0.join("leaf_src");
    let mid_src = tmp.0.join("mid_src");
    for d in [&app_dir, &local_store, &leaf_src, &mid_src] {
        fs::create_dir_all(d).unwrap();
    }
    fs::write(
        leaf_src.join("lib.tril"),
        "use std.io.println\n\nfunc __dyna_init() -> unit {\n    println(\"init:leaf\")\n}\n\nfunc __dyna_fini() -> unit {\n    println(\"fini:leaf\")\n}\n\npub func leaf_val() -> i27 {\n    return 100\n}\n",
    )
    .unwrap();
    let leaf_raw = tmp.0.join("leaf_100.dyna");
    let build_leaf = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            leaf_src.join("lib.tril").into_os_string(),
            OsString::from("--kind"),
            OsString::from("dyna"),
            OsString::from("--pkg-name"),
            OsString::from("leaf"),
            OsString::from("--pkg-version"),
            OsString::from("1.0.0"),
            OsString::from("-o"),
            leaf_raw.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        build_leaf.status.success(),
        "build leaf 1.0.0 failed: {}",
        String::from_utf8_lossy(&build_leaf.stderr)
    );

    fs::write(
        mid_src.join("lib.tril"),
        "use std.io.println\nuse leaf.leaf_val\n\nfunc __dyna_init() -> unit {\n    println(\"init:mid\")\n}\n\nfunc __dyna_fini() -> unit {\n    println(\"fini:mid\")\n}\n\npub func mid_val() -> i27 {\n    return leaf_val() + 23\n}\n",
    )
    .unwrap();
    let mid_raw = tmp.0.join("mid_100.dyna");
    let build_mid = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            mid_src.join("lib.tril").into_os_string(),
            OsString::from("--kind"),
            OsString::from("dyna"),
            OsString::from("--pkg-name"),
            OsString::from("mid"),
            OsString::from("--pkg-version"),
            OsString::from("1.0.0"),
            OsString::from("--dyna"),
            OsString::from(format!("leaf={}", leaf_raw.display())),
            OsString::from("-o"),
            mid_raw.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        build_mid.status.success(),
        "build mid 1.0.0 failed: {}",
        String::from_utf8_lossy(&build_mid.stderr)
    );

    for raw in [&leaf_raw, &mid_raw] {
        let img = DynaImage::from_bytes(&fs::read(raw).unwrap()).unwrap();
        let dir = local_store.join(img.meta.store_key());
        fs::create_dir_all(&dir).unwrap();
        fs::copy(raw, dir.join(format!("{}.dyna", img.meta.name))).unwrap();
    }

    let life_app_src = tmp.0.join("life_app.tril");
    fs::write(
        &life_app_src,
        "use std.io.println\nuse mid.mid_val\n\nfunc main() -> i27 {\n    val x = mid_val()\n    println(\"run:app:${x}\")\n    return 0\n}\n",
    )
    .unwrap();
    let life_tef = app_dir.join("app.tef");
    let build_life = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            life_app_src.into_os_string(),
            OsString::from("--dyna"),
            OsString::from(format!("mid={}", mid_raw.display())),
            OsString::from("-o"),
            life_tef.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        build_life.status.success(),
        "build life_app failed: {}",
        String::from_utf8_lossy(&build_life.stderr)
    );

    // Bare `btvm run app.tef` resolves `<parent>/dyna` automatically; init runs B->A, fini runs A->B.
    let run_bare = Command::new(&btvm_exe)
        .args([OsString::from("run"), life_tef.clone().into_os_string()])
        .output()
        .unwrap();
    assert!(
        run_bare.status.success(),
        "bare btvm run failed: {}",
        String::from_utf8_lossy(&run_bare.stderr)
    );
    assert_eq!(
        String::from_utf8(run_bare.stdout).unwrap(),
        "init:leaf\ninit:mid\nrun:app:123\nfini:mid\nfini:leaf\n"
    );

    // `--no-local-dyna` skips auto-mounting `<parent>/dyna` and fails cleanly before instruction 0.
    let run_isolated = Command::new(&btvm_exe)
        .args([
            OsString::from("run"),
            life_tef.clone().into_os_string(),
            OsString::from("--no-local-dyna"),
        ])
        .output()
        .unwrap();
    assert!(!run_isolated.status.success());
    assert!(!String::from_utf8_lossy(&run_isolated.stdout).contains("run:app"));

    // SemVer mismatch (only `leaf@2.0.0` offered for `^1.0.0` requirement) is rejected before insn 0.
    let bad_ver_store = tmp.0.join("bad_ver_store");
    let leaf_v2_raw = tmp.0.join("leaf_200.dyna");
    let build_leaf_v2 = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            leaf_src.join("lib.tril").into_os_string(),
            OsString::from("--kind"),
            OsString::from("dyna"),
            OsString::from("--pkg-name"),
            OsString::from("leaf"),
            OsString::from("--pkg-version"),
            OsString::from("2.0.0"),
            OsString::from("-o"),
            leaf_v2_raw.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(build_leaf_v2.status.success());
    for raw in [&mid_raw, &leaf_v2_raw] {
        let img = DynaImage::from_bytes(&fs::read(raw).unwrap()).unwrap();
        let dir = bad_ver_store.join(img.meta.store_key());
        fs::create_dir_all(&dir).unwrap();
        fs::copy(raw, dir.join(format!("{}.dyna", img.meta.name))).unwrap();
    }
    let run_bad_ver = Command::new(&btvm_exe)
        .args([
            OsString::from("run"),
            life_tef.clone().into_os_string(),
            OsString::from("--no-local-dyna"),
            OsString::from("--store"),
            bad_ver_store.into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(!run_bad_ver.status.success());
    assert!(!String::from_utf8_lossy(&run_bad_ver.stdout).contains("run:app"));

    // Compatible patch hot-swap (`leaf@1.0.1` returning 200) runs against unmodified `app.tef`.
    let patch_store = tmp.0.join("patch_store");
    fs::write(
        leaf_src.join("lib.tril"),
        "use std.io.println\n\nfunc __dyna_init() -> unit {\n    println(\"init:leaf101\")\n}\n\nfunc __dyna_fini() -> unit {\n    println(\"fini:leaf101\")\n}\n\npub func leaf_val() -> i27 {\n    return 200\n}\n",
    )
    .unwrap();
    let leaf_v101_raw = tmp.0.join("leaf_101.dyna");
    let build_leaf_v101 = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            leaf_src.join("lib.tril").into_os_string(),
            OsString::from("--kind"),
            OsString::from("dyna"),
            OsString::from("--pkg-name"),
            OsString::from("leaf"),
            OsString::from("--pkg-version"),
            OsString::from("1.0.1"),
            OsString::from("-o"),
            leaf_v101_raw.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(build_leaf_v101.status.success());
    for raw in [&mid_raw, &leaf_v101_raw] {
        let img = DynaImage::from_bytes(&fs::read(raw).unwrap()).unwrap();
        let dir = patch_store.join(img.meta.store_key());
        fs::create_dir_all(&dir).unwrap();
        fs::copy(raw, dir.join(format!("{}.dyna", img.meta.name))).unwrap();
    }
    let run_patch = Command::new(&btvm_exe)
        .args([
            OsString::from("run"),
            life_tef.into_os_string(),
            OsString::from("--no-local-dyna"),
            OsString::from("--store"),
            patch_store.into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        run_patch.status.success(),
        "patch hot-swap failed: {}",
        String::from_utf8_lossy(&run_patch.stderr)
    );
    assert_eq!(
        String::from_utf8(run_patch.stdout).unwrap(),
        "init:leaf101\ninit:mid\nrun:app:223\nfini:mid\nfini:leaf101\n"
    );
}
