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
        let dir =
            std::env::temp_dir().join(format!("trit-e2e-{tag}-{}-{stamp}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn ensure_btvm_binary(scratch: &Path) -> PathBuf {
    let trit_exe = Path::new(env!("CARGO_BIN_EXE_trit"));
    let exe_name = format!("btvm{}", std::env::consts::EXE_SUFFIX);
    if let Some(parent) = trit_exe.parent() {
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
fn trit_new_check_build_run_test_workspace_end_to_end() {
    let tmp = TempDir::new("ws");
    let btvm_exe = ensure_btvm_binary(&tmp.0);
    let trit_exe = env!("CARGO_BIN_EXE_trit");

    // 1. `--help` and `--version`
    let ver = Command::new(trit_exe).arg("--version").output().unwrap();
    assert!(ver.status.success());
    assert_eq!(String::from_utf8(ver.stdout).unwrap(), "trit 0.1.0\n");

    let help = Command::new(trit_exe).arg("--help").output().unwrap();
    assert!(help.status.success());
    let help_text = String::from_utf8(help.stdout).unwrap();
    assert!(help_text.contains("trit new") && help_text.contains("trit test"));

    // 2. Scaffold a library with `trit new --lib` and run `trit check` & `trit test`
    let ws = tmp.0.join("ws");
    fs::create_dir_all(&ws).unwrap();
    let core_dir = ws.join("math_lib");
    let new_lib = Command::new(trit_exe)
        .current_dir(&ws)
        .args(["new", "math_lib", "--lib"])
        .env("BTVM_BIN", &btvm_exe)
        .output()
        .unwrap();
    assert!(
        new_lib.status.success(),
        "{}",
        String::from_utf8_lossy(&new_lib.stderr)
    );
    assert!(core_dir.join("src").join("lib.tril").is_file());
    assert!(core_dir.join("tests").join("basic.tril").is_file());

    // Add a helper private submodule to verify isolation + library export.
    fs::write(
        core_dir.join("src").join("util.tril"),
        "pub func secret_scale(x: i27) -> i27 { return x * 3 }\n",
    )
    .unwrap();
    fs::write(
        core_dir.join("src").join("lib.tril"),
        "use util\npub func sum2(a: i27, b: i27) -> i27 { return a + b }\npub func scaled(x: i27) -> i27 { return util.secret_scale(x) }\n",
    )
    .unwrap();

    // 3. Create consumer binary package + workspace manifest at root.
    let app_dir = ws.join("app");
    let new_bin = Command::new(trit_exe)
        .current_dir(&ws)
        .args(["new", "app", "--bin"])
        .output()
        .unwrap();
    assert!(new_bin.status.success());
    fs::write(
        ws.join("trit.toml"),
        "[workspace]\nmembers = [\"math_lib\", \"app\"]\n",
    )
    .unwrap();
    fs::write(
        app_dir.join("trit.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nkind = \"bin\"\n\n[dependencies]\nmath_lib = { path = \"../math_lib\" }\n",
    )
    .unwrap();
    fs::write(
        app_dir.join("src").join("util.tril"),
        "pub func secret_scale(x: i27) -> i27 { return x + 100 }\n",
    )
    .unwrap();
    fs::write(
        app_dir.join("src").join("main.tril"),
        "use std.io.println\nuse math_lib\nuse util\nfunc main() -> i27 {\n    val x = math_lib.sum2(2, 3)\n    val y = math_lib.scaled(x)\n    val z = util.secret_scale(y)\n    println(\"out=${z}\")\n    return 0\n}\n",
    )
    .unwrap();

    // 4. `trit check` across workspace validates lib + bin.
    let chk = Command::new(trit_exe)
        .current_dir(&ws)
        .arg("check")
        .output()
        .unwrap();
    assert!(
        chk.status.success(),
        "{}",
        String::from_utf8_lossy(&chk.stderr)
    );
    let chk_out = String::from_utf8(chk.stdout).unwrap();
    assert!(chk_out.contains("Checking math_lib (lib)"), "{chk_out}");
    assert!(chk_out.contains("Checking app (bin)"), "{chk_out}");

    // 5. `trit run` in `app` builds ONLY into workspace `target/` (never inside `math_lib/target`).
    let run_out = Command::new(trit_exe)
        .current_dir(&app_dir)
        .env("BTVM_BIN", &btvm_exe)
        .args(["run", "--profile"])
        .output()
        .unwrap();
    assert!(
        run_out.status.success(),
        "{}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    assert_eq!(String::from_utf8(run_out.stdout).unwrap(), "out=115\n");
    let run_err = String::from_utf8(run_out.stderr).unwrap();
    assert!(run_err.contains("Top functions:"), "{run_err}");
    assert!(ws.join("target").join("tril").join("app.tef").is_file());
    assert!(ws.join("target").join("tril").join("app.map").is_file());
    assert!(!core_dir.join("target").exists());

    // 6. `trit test` across workspace passes, then detects failing test cleanly.
    let test_ok = Command::new(trit_exe)
        .current_dir(&ws)
        .env("BTVM_BIN", &btvm_exe)
        .arg("test")
        .output()
        .unwrap();
    assert!(
        test_ok.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&test_ok.stdout),
        String::from_utf8_lossy(&test_ok.stderr)
    );
    let test_out = String::from_utf8(test_ok.stdout).unwrap();
    assert!(
        test_out.contains("test math_lib::basic ... ok"),
        "{test_out}"
    );
    assert!(test_out.contains("1 passed; 0 failed"), "{test_out}");

    fs::write(
        core_dir.join("tests").join("fail_case.tril"),
        "use math_lib.sum2\nfunc main() -> i27 {\n    if sum2(1, 1) == 2 { return 7 }\n    return 0\n}\n",
    )
    .unwrap();
    let test_fail = Command::new(trit_exe)
        .current_dir(&core_dir)
        .env("BTVM_BIN", &btvm_exe)
        .arg("test")
        .output()
        .unwrap();
    assert_eq!(test_fail.status.code(), Some(1));
    let fail_out = String::from_utf8(test_fail.stdout).unwrap();
    assert!(
        fail_out.contains("test math_lib::basic ... ok"),
        "{fail_out}"
    );
    assert!(
        fail_out.contains("test math_lib::fail_case ... FAILED"),
        "{fail_out}"
    );
    assert!(fail_out.contains("1 passed; 1 failed"), "{fail_out}");
}

#[test]
fn trit_build_lib_tlib_delete_source_check_build_run_test() {
    let tmp = TempDir::new("p2a_tlib");
    let btvm_exe = ensure_btvm_binary(&tmp.0);
    let trit_exe = env!("CARGO_BIN_EXE_trit");
    let root = &tmp.0;

    // 1. Build a library package to `.tlib` using `trit build --lib`.
    let lib_dir = root.join("geo_lib");
    assert!(
        Command::new(trit_exe)
            .current_dir(root)
            .args(["new", "geo_lib", "--lib"])
            .output()
            .unwrap()
            .status
            .success()
    );
    fs::write(
        lib_dir.join("src").join("lib.tril"),
        "pub var BIAS: i27 = 7\npub func area(w: i27, h: i27) -> i27 { return w * h + BIAS }\n",
    )
    .unwrap();
    let build_lib = Command::new(trit_exe)
        .current_dir(&lib_dir)
        .args(["build", "--lib"])
        .output()
        .unwrap();
    assert!(
        build_lib.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&build_lib.stdout),
        String::from_utf8_lossy(&build_lib.stderr)
    );
    let produced_tlib = lib_dir.join("target").join("tril").join("geo_lib.tlib");
    assert!(produced_tlib.is_file());

    // Copy `.tlib` out and DELETE `geo_lib` source tree completely!
    let prebuilt = root.join("prebuilt");
    fs::create_dir_all(&prebuilt).unwrap();
    let stored_tlib = prebuilt.join("geo_lib.tlib");
    fs::copy(&produced_tlib, &stored_tlib).unwrap();
    fs::remove_dir_all(&lib_dir).unwrap();
    assert!(!lib_dir.exists());

    // 2. Consumer project depends ONLY on `{ tlib = "../prebuilt/geo_lib.tlib" }`.
    let app_dir = root.join("app");
    assert!(
        Command::new(trit_exe)
            .current_dir(root)
            .args(["new", "app", "--bin"])
            .output()
            .unwrap()
            .status
            .success()
    );
    fs::write(
        app_dir.join("trit.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nkind = \"bin\"\n\n[dependencies]\ngeo_lib = { tlib = \"../prebuilt/geo_lib.tlib\" }\n",
    )
    .unwrap();
    fs::write(
        app_dir.join("src").join("main.tril"),
        "use std.io.println\nuse geo_lib\nfunc main() -> i27 {\n    val a = geo_lib.area(3, 4)\n    println(\"area=${a}\")\n    return 0\n}\n",
    )
    .unwrap();
    fs::create_dir_all(app_dir.join("tests")).unwrap();
    fs::write(
        app_dir.join("tests").join("tlib_test.tril"),
        "use geo_lib.area\nfunc main() -> i27 {\n    if area(2, 5) != 17 { return 1 }\n    return 0\n}\n",
    )
    .unwrap();

    for cmd_args in [vec!["check"], vec!["build"]] {
        let out = Command::new(trit_exe)
            .current_dir(&app_dir)
            .args(&cmd_args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{cmd_args:?} failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let run_out = Command::new(trit_exe)
        .current_dir(&app_dir)
        .env("BTVM_BIN", &btvm_exe)
        .arg("run")
        .output()
        .unwrap();
    assert!(
        run_out.status.success(),
        "{}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    assert_eq!(String::from_utf8(run_out.stdout).unwrap(), "area=19\n");

    let test_out = Command::new(trit_exe)
        .current_dir(&app_dir)
        .env("BTVM_BIN", &btvm_exe)
        .arg("test")
        .output()
        .unwrap();
    assert!(
        test_out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&test_out.stdout),
        String::from_utf8_lossy(&test_out.stderr)
    );
    let stdout = String::from_utf8(test_out.stdout).unwrap();
    assert!(stdout.contains("test app::tlib_test ... ok"), "{stdout}");
}

#[test]
fn trit_test_with_std_test_reports_pass_and_failure_backtrace() {
    let trit_exe = Path::new(env!("CARGO_BIN_EXE_trit"));
    let scratch = TempDir::new("std-test");
    let btvm_exe = ensure_btvm_binary(scratch.0.as_path());
    let pkg_dir = scratch.0.join("suite");

    assert!(
        Command::new(trit_exe)
            .current_dir(&scratch.0)
            .args(["new", "suite", "--bin"])
            .output()
            .unwrap()
            .status
            .success()
    );
    fs::create_dir_all(pkg_dir.join("tests")).unwrap();
    fs::write(
        pkg_dir.join("tests").join("pass_case.tril"),
        "use std.test.{assert_approx_eq, assert_ne}\nfunc main() -> i27 {\n    assert_ne(10, 20)\n    assert_approx_eq(1.0, 1.0001, 0.01)\n    return 0\n}\n",
    )
    .unwrap();
    fs::write(
        pkg_dir.join("tests").join("fail_case.tril"),
        "use std.test.assert_ne\nfunc inner_boom() -> unit {\n    assert_ne(42, 42)\n}\nfunc main() -> i27 {\n    inner_boom()\n    return 0\n}\n",
    )
    .unwrap();

    let pass_out = Command::new(trit_exe)
        .current_dir(&pkg_dir)
        .env("BTVM_BIN", &btvm_exe)
        .args(["test", "pass_case"])
        .output()
        .unwrap();
    assert!(
        pass_out.status.success(),
        "{}",
        String::from_utf8_lossy(&pass_out.stderr)
    );
    let pass_stdout = String::from_utf8_lossy(&pass_out.stdout);
    assert!(
        pass_stdout.contains("test suite::pass_case ... ok"),
        "{pass_stdout}"
    );

    let fail_out = Command::new(trit_exe)
        .current_dir(&pkg_dir)
        .env("BTVM_BIN", &btvm_exe)
        .args(["test", "fail_case"])
        .output()
        .unwrap();
    assert!(!fail_out.status.success());
    let fail_combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&fail_out.stdout),
        String::from_utf8_lossy(&fail_out.stderr)
    );
    assert!(
        fail_combined.contains("left != right") || fail_combined.contains("inner_boom"),
        "expected std.test diagnostic in trit test output:\n{fail_combined}"
    );
}

#[test]
fn trit_net_permissions_std_net_http_end_to_end() {
    let tmp = TempDir::new("net_e2e");
    let btvm_exe = ensure_btvm_binary(&tmp.0);
    let trit_exe = env!("CARGO_BIN_EXE_trit");
    let pkg_dir = tmp.0.join("net_app");
    fs::create_dir_all(pkg_dir.join("src")).unwrap();
    fs::write(
        pkg_dir.join("trit.toml"),
        "[package]\nname = \"net_app\"\nversion = \"0.1.0\"\n\n[permissions]\nnet = [\"local\"]\n",
    )
    .unwrap();
    fs::write(
        pkg_dir.join("src").join("main.tril"),
        r#"
use std.http.{Server, get}
use std.parallel.{JoinOutcome, Scope, Task}

struct ClientTask : Task {
    val url: string
    func run(var self) -> i27 {
        match get(self.url) {
            Ok(resp) -> {
                if resp.status == 200 and resp.body == "ok-trit" {
                    return 0
                }
                return 2
            }
            Err(_e) -> return 3
        }
    }
}

func main() -> Result<i27, Error> {
    var srv = Server.bind("127.0.0.1:0")?
    val url = "http://${srv.local_addr()?}/hi"
    var task = ClientTask { url: url }
    var sc = Scope.new()
    sc.spawn(task as var Task)?
    var (req, mut_w) = srv.accept_timeout(5000)?
    if req.path != "/hi" {
        return Ok(1)
    }
    mut_w.respond(200, "text/plain", "ok-trit")?
    srv.close()?
    val outcomes = sc.join_all()?
    match outcomes[0] {
        JoinOutcome.Completed(code) -> return Ok(code)
        JoinOutcome.Faulted -> return Ok(9)
    }
}
"#,
    )
    .unwrap();

    let build_out = Command::new(trit_exe)
        .current_dir(&pkg_dir)
        .env("BTVM_BIN", &btvm_exe)
        .args(["build"])
        .output()
        .unwrap();
    assert!(
        build_out.status.success(),
        "trit build failed: {}",
        String::from_utf8_lossy(&build_out.stderr)
    );
    let tef_path = pkg_dir.join("target").join("tril").join("net_app.tef");
    assert!(tef_path.is_file());

    // Without authorization in non-interactive mode, default zero-pre-grant denies Server.bind (non-zero exit).
    let denied_out = Command::new(&btvm_exe)
        .args(["run", tef_path.to_str().unwrap(), "--non-interactive"])
        .output()
        .unwrap();
    assert!(
        !denied_out.status.success(),
        "expected EACCES denial without interactive/CLI net grant"
    );

    // With explicit `--sandbox --net local`, the app succeeds on OS loopback.
    let run_out = Command::new(&btvm_exe)
        .args([
            "run",
            tef_path.to_str().unwrap(),
            "--sandbox",
            "--net",
            "local",
        ])
        .output()
        .unwrap();
    assert!(
        run_out.status.success(),
        "btvm run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&run_out.stdout),
        String::from_utf8_lossy(&run_out.stderr)
    );
}
