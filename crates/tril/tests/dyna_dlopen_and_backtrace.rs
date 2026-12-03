//! Integration tests verifying recursive `SYS_DYNA_OPEN` (`dlopen`) dependency loading
//! and full ATI v1 call-stack backtraces across main TEF, `.dyna` DLLs, and worker controllers.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tril-dlopen-bt-{tag}-{}-{stamp}",
            std::process::id()
        ));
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
    if !cfg!(debug_assertions) {
        cmd.arg("--release");
    }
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
    let profile_dir = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    target.join(profile_dir).join(&exe_name)
}

#[test]
fn sys_dyna_open_loads_transitive_dependencies_init_fini_and_verifies_hash() {
    let tmp = TempDir::new("dlopen");
    let btvm_exe = ensure_btvm_binary(&tmp.0);
    let dyna_dir = tmp.0.join("dlls");
    fs::create_dir_all(&dyna_dir).unwrap();

    // 1. leaf.dyna with __dyna_init / __dyna_fini and exported leaf_val().
    let leaf_src = tmp.0.join("leaf.tril");
    fs::write(
        &leaf_src,
        r#"
use std.io.println

func __dyna_init() -> unit {
    println("init:leaf")
}

func __dyna_fini() -> unit {
    println("fini:leaf")
}

pub func leaf_val() -> i27 {
    return 70
}
"#,
    )
    .unwrap();
    let leaf_dyna = dyna_dir.join("leaf.dyna");
    let build_leaf = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            leaf_src.into_os_string(),
            OsString::from("--kind"),
            OsString::from("dyna"),
            OsString::from("--pkg-name"),
            OsString::from("leaf"),
            OsString::from("--pkg-version"),
            OsString::from("1.0.0"),
            OsString::from("-o"),
            leaf_dyna.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        build_leaf.status.success(),
        "talc build leaf.dyna failed: {}",
        String::from_utf8_lossy(&build_leaf.stderr)
    );

    // 2. mid.dyna depends on leaf.dyna via dyna_needs / dyna_imports.
    let mid_src = tmp.0.join("mid.tril");
    fs::write(
        &mid_src,
        r#"
use std.io.println
use leaf

func __dyna_init() -> unit {
    println("init:mid")
}

func __dyna_fini() -> unit {
    println("fini:mid")
}

pub func mid_val(x: i27) -> i27 {
    return leaf.leaf_val() + x
}
"#,
    )
    .unwrap();
    let mid_dyna = dyna_dir.join("mid.dyna");
    let build_mid = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            mid_src.into_os_string(),
            OsString::from("--kind"),
            OsString::from("dyna"),
            OsString::from("--pkg-name"),
            OsString::from("mid"),
            OsString::from("--pkg-version"),
            OsString::from("1.0.0"),
            OsString::from("--dyna"),
            OsString::from(format!("leaf={}", leaf_dyna.display())),
            OsString::from("-o"),
            mid_dyna.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        build_mid.status.success(),
        "talc build mid.dyna failed: {}",
        String::from_utf8_lossy(&build_mid.stderr)
    );

    // 3. Host binary does NOT declare `mid` or `leaf` at build time; opens `mid.dyna` at runtime via SYS_DYNA_OPEN.
    let host_src = tmp.0.join("host.tril");
    fs::write(
        &host_src,
        r#"
use std.dyna.DynaLib
use std.io.println

func run_plugin() -> Result<i27, Error> {
    val lib = DynaLib.open_default("mid.dyna")?
    val v = lib.call_i27_1("mid_val", 5)?
    println("mid=${v}")
    return Ok(0)
}

func main() -> i27 {
    match run_plugin() {
        Result.Ok(code) -> { return code }
        Result.Err(err) -> { return 100 - err.code }
    }
}
"#,
    )
    .unwrap();
    let host_tef = tmp.0.join("host.tef");
    let build_host = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            host_src.into_os_string(),
            OsString::from("-o"),
            host_tef.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        build_host.status.success(),
        "talc build host.tef failed: {}",
        String::from_utf8_lossy(&build_host.stderr)
    );

    let run_ok = Command::new(&btvm_exe)
        .args([
            OsString::from("run"),
            host_tef.clone().into_os_string(),
            OsString::from("--dyna-dir"),
            dyna_dir.into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        run_ok.status.success(),
        "btvm run failed: {}",
        String::from_utf8_lossy(&run_ok.stderr)
    );
    assert_eq!(
        String::from_utf8(run_ok.stdout).unwrap(),
        "init:leaf\ninit:mid\nmid=75\nfini:mid\nfini:leaf\n"
    );

    // 4. Corrupt mid.dyna in an isolated dir and verify SYS_DYNA_OPEN rejects SHA-256 mismatch with EINVAL (100 - (-2) = 102).
    let bad_dir = tmp.0.join("bad_dlls");
    fs::create_dir_all(&bad_dir).unwrap();
    fs::copy(&leaf_dyna, bad_dir.join("leaf.dyna")).unwrap();
    let mut bad_bytes = fs::read(&mid_dyna).unwrap();
    let last = bad_bytes.len() - 1;
    bad_bytes[last] ^= 0xff;
    fs::write(bad_dir.join("mid.dyna"), bad_bytes).unwrap();

    let run_bad = Command::new(&btvm_exe)
        .args([
            OsString::from("run"),
            host_tef.into_os_string(),
            OsString::from("--dyna-dir"),
            bad_dir.into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(!run_bad.status.success());
    assert_eq!(run_bad.status.code(), Some(102));
}

#[test]
fn btvm_reports_cross_dyna_and_parallel_controller_stack_backtraces() {
    let tmp = TempDir::new("bt");
    let btvm_exe = ensure_btvm_binary(&tmp.0);
    let dyna_dir = tmp.0.join("dlls");
    fs::create_dir_all(&dyna_dir).unwrap();

    // Part A: Main TEF -> outer_fn -> dyna boom_in_leaf(x) trapping inside `.dyna`.
    let leaf_src = tmp.0.join("leaf_fault.tril");
    fs::write(
        &leaf_src,
        r#"
pub func helper_before() -> i27 {
    return 1
}

pub func boom_in_leaf(x: i27) -> i27 {
    if x > 0 {
        unsafe { asm { TRAP -9 } }
    }
    return 0
}
"#,
    )
    .unwrap();
    let leaf_dyna = dyna_dir.join("leaf_fault.dyna");
    let build_leaf = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            leaf_src.into_os_string(),
            OsString::from("--kind"),
            OsString::from("dyna"),
            OsString::from("--pkg-name"),
            OsString::from("leaf_fault"),
            OsString::from("--pkg-version"),
            OsString::from("1.0.0"),
            OsString::from("-o"),
            leaf_dyna.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(build_leaf.status.success());

    let app_src = tmp.0.join("app_bt.tril");
    fs::write(
        &app_src,
        r#"
use std.io.println
use leaf_fault

func outer_fn(v: i27) -> i27 {
    return leaf_fault.boom_in_leaf(v) + 1
}

func main() -> i27 {
    println("starting")
    return outer_fn(1)
}
"#,
    )
    .unwrap();
    let app_tef = tmp.0.join("app_bt.tef");
    let app_map = tmp.0.join("app_bt.map");
    let build_app = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            app_src.into_os_string(),
            OsString::from("--dyna"),
            OsString::from(format!("leaf_fault={}", leaf_dyna.display())),
            OsString::from("-o"),
            app_tef.clone().into_os_string(),
            OsString::from("--emit-map"),
            app_map.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        build_app.status.success(),
        "talc build app_bt failed: {}",
        String::from_utf8_lossy(&build_app.stderr)
    );

    let run_bt = Command::new(&btvm_exe)
        .args([
            OsString::from("run"),
            app_tef.into_os_string(),
            OsString::from("--symbols"),
            app_map.into_os_string(),
            OsString::from("--dyna-dir"),
            dyna_dir.into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(!run_bt.status.success());
    assert_eq!(String::from_utf8(run_bt.stdout).unwrap(), "starting\n");
    let err_bt = String::from_utf8(run_bt.stderr).unwrap();
    assert!(err_bt.contains("Fault=SoftwareTrap"), "{err_bt}");
    assert!(err_bt.contains("trap code=-9"), "{err_bt}");
    assert!(err_bt.contains("Backtrace:"), "{err_bt}");
    assert!(err_bt.contains("#0: PC="), "{err_bt}");
    assert!(err_bt.contains("boom_in_leaf"), "{err_bt}");
    assert!(err_bt.contains("leaf_fault@1.0.0#"), "{err_bt}");
    assert!(err_bt.contains("__fn_outer_fn+"), "{err_bt}");
    assert!(err_bt.contains("app_bt.tril:6)"), "{err_bt}");
    assert!(err_bt.contains("__fn_main+"), "{err_bt}");
    assert!(err_bt.contains("app_bt.tril:11)"), "{err_bt}");

    // Part B: Multi-controller worker fault emits backtrace under the faulted Controller section.
    let par_src = tmp.0.join("par_bt.tril");
    fs::write(
        &par_src,
        r#"
use std.io.println
use std.parallel.{Scope, Task}

func worker_boom() -> i27 {
    unsafe { asm { TRAP -7 } }
    return 0
}

struct BadWorker {
    id: i27
}

extend BadWorker: Task {
    func run(var self) -> i27 {
        if self.id == 1 {
            return worker_boom() + 1
        }
        return self.id
    }
}

func run_workers() -> Result<i27, Error> {
    println("before")
    var scope = Scope.new()
    var w1 = BadWorker { id: 1 }
    var w2 = BadWorker { id: 2 }
    scope.spawn(w1 as var Task)?
    scope.spawn(w2 as var Task)?
    scope.join_all()?
    return Ok(0)
}

func main() -> i27 {
    match run_workers() {
        Result.Ok(c) -> { return c }
        Result.Err(e) -> { return 100 - e.code }
    }
}
"#,
    )
    .unwrap();
    let par_tef = tmp.0.join("par_bt.tef");
    let par_map = tmp.0.join("par_bt.map");
    let build_par = Command::new(talc_exe())
        .args([
            OsString::from("build"),
            par_src.into_os_string(),
            OsString::from("-o"),
            par_tef.clone().into_os_string(),
            OsString::from("--emit-map"),
            par_map.clone().into_os_string(),
        ])
        .output()
        .unwrap();
    assert!(
        build_par.status.success(),
        "talc build par_bt failed: {}",
        String::from_utf8_lossy(&build_par.stderr)
    );

    let run_par = Command::new(&btvm_exe)
        .args([
            OsString::from("run"),
            par_tef.into_os_string(),
            OsString::from("--symbols"),
            par_map.into_os_string(),
        ])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8(run_par.stdout).unwrap(), "before\n");
    let err_par = String::from_utf8(run_par.stderr).unwrap();
    assert!(err_par.contains("Controller 1:"), "{err_par}");
    assert!(err_par.contains("trap code=-7"), "{err_par}");
    assert!(err_par.contains("Backtrace:"), "{err_par}");
    assert!(err_par.contains("__fn_worker_boom"), "{err_par}");
}
