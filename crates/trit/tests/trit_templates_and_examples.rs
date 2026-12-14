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
            std::env::temp_dir().join(format!("trit-tpl-{tag}-{}-{stamp}", std::process::id()));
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

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let ty = entry.file_type().unwrap();
        let target_path = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &target_path);
        } else {
            fs::copy(entry.path(), &target_path).unwrap();
        }
    }
}

fn run_trit_in_store(
    cwd: &Path,
    btvm_exe: &Path,
    store_dir: &Path,
    args: &[&str],
) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_trit"))
        .current_dir(cwd)
        .args(args)
        .env("BTVM_BIN", btvm_exe)
        .env("TRIT_STORE", store_dir)
        .output()
        .unwrap()
}

fn run_trit(cwd: &Path, btvm_exe: &Path, args: &[&str]) -> std::process::Output {
    let fallback_store =
        std::env::temp_dir().join(format!("trit-test-store-{}", std::process::id()));
    run_trit_in_store(cwd, btvm_exe, &fallback_store, args)
}

#[test]
fn trit_templates_list_scaffold_and_verify_all_six() {
    let tmp = TempDir::new("templates");
    let btvm_exe = ensure_btvm_binary(&tmp.0);

    // 1. `trit template list` shows all 7 templates
    let list_out = run_trit(&tmp.0, &btvm_exe, &["template", "list"]);
    assert!(list_out.status.success());
    let list_stdout = String::from_utf8(list_out.stdout).unwrap();
    for tpl in [
        "bin",
        "lib",
        "dyna",
        "workspace",
        "dyna-app",
        "parallel",
        "gui",
    ] {
        assert!(
            list_stdout.contains(tpl),
            "missing `{tpl}` in:\n{list_stdout}"
        );
    }

    // 2. Scaffold and verify all 7 templates
    let expected_runs: [(&str, Option<&str>, Option<&str>); 7] = [
        ("bin", Some("."), Some("Hello from Tril!")),
        ("lib", None, None),
        ("dyna", None, None),
        ("workspace", Some("app/trit.toml"), Some("weighted=123")),
        ("dyna-app", Some("host_app/trit.toml"), Some("plugin=35")),
        ("parallel", Some("."), Some("total=42")),
        ("gui", Some("."), Some("GUI host unavailable")),
    ];

    for (idx, (tpl, manifest_rel, expected_stdout)) in expected_runs.iter().enumerate() {
        let proj_dir = tmp.0.join(format!("proj_{idx}_{tpl}"));
        let scaffold = if idx % 2 == 0 {
            run_trit(
                &tmp.0,
                &btvm_exe,
                &["template", "new", tpl, proj_dir.to_str().unwrap()],
            )
        } else {
            run_trit(
                &tmp.0,
                &btvm_exe,
                &["new", proj_dir.to_str().unwrap(), "--template", tpl],
            )
        };
        assert!(
            scaffold.status.success(),
            "scaffold failed for `{tpl}`: {}",
            String::from_utf8_lossy(&scaffold.stderr)
        );

        let check = run_trit(&proj_dir, &btvm_exe, &["check"]);
        assert!(
            check.status.success(),
            "`trit check` failed for `{tpl}`: {}",
            String::from_utf8_lossy(&check.stderr)
        );

        let build = run_trit(&proj_dir, &btvm_exe, &["build"]);
        assert!(
            build.status.success(),
            "`trit build` failed for `{tpl}`: {}",
            String::from_utf8_lossy(&build.stderr)
        );

        let test = run_trit(&proj_dir, &btvm_exe, &["test"]);
        assert!(
            test.status.success(),
            "`trit test` failed for `{tpl}`:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&test.stdout),
            String::from_utf8_lossy(&test.stderr)
        );

        if let Some(rel) = manifest_rel {
            let run = if *tpl == "gui" {
                run_trit(&proj_dir, &btvm_exe, &["run", "--no-gui"])
            } else if *rel == "." {
                run_trit(&proj_dir, &btvm_exe, &["run"])
            } else {
                run_trit(&proj_dir, &btvm_exe, &["run", "--manifest-path", rel])
            };
            assert!(
                run.status.success(),
                "`trit run` failed for `{tpl}`: {}",
                String::from_utf8_lossy(&run.stderr)
            );
            let run_stdout = String::from_utf8(run.stdout).unwrap();
            if let Some(needle) = expected_stdout {
                assert!(
                    run_stdout.contains(needle),
                    "template `{tpl}` run stdout `{run_stdout}` did not contain `{needle}`"
                );
            }
        }
        if *tpl == "gui" {
            let pkg_name = format!("proj_{idx}_{tpl}");
            let tef_path = proj_dir
                .join("target")
                .join("tril")
                .join(format!("{pkg_name}.tef"));
            let tef_bytes = fs::read(&tef_path).unwrap();
            let prog = tril::tef::TefProgram::from_bytes(&tef_bytes).unwrap();
            assert!(prog.permissions.has_gui());
            assert_eq!(prog.permissions.rules(), &["gui:window".to_string()]);
            assert!(
                !proj_dir.join("target").join("tril").join("dyna").exists(),
                "official system btvm_ui.dyna must NOT be copied into per-app target/tril/dyna"
            );

            // Standalone `.tef` runs directly without `run` subcommand or explicit `--store`.
            let fallback_store =
                std::env::temp_dir().join(format!("trit-test-store-{}", std::process::id()));
            let direct_gui = Command::new(&btvm_exe)
                .args([tef_path.to_str().unwrap(), "--no-gui"])
                .env("TRIT_STORE", &fallback_store)
                .output()
                .unwrap();
            assert!(
                direct_gui.status.success(),
                "direct `.tef` invocation failed: {}",
                String::from_utf8_lossy(&direct_gui.stderr)
            );
            assert!(
                String::from_utf8_lossy(&direct_gui.stdout).contains("GUI host unavailable"),
                "unexpected direct `.tef` stdout: {}",
                String::from_utf8_lossy(&direct_gui.stdout)
            );
        }
    }

    // 3. `trit new --dyna` + explicit `{ dyna = "..." }` implicit DLL linking + hot-swap
    let plug_dir = tmp.0.join("ext_plugin");
    let new_dyna = run_trit(
        &tmp.0,
        &btvm_exe,
        &["new", plug_dir.to_str().unwrap(), "--dyna"],
    );
    assert!(new_dyna.status.success());
    let build_plug = run_trit(&plug_dir, &btvm_exe, &["build", "--dyna"]);
    assert!(build_plug.status.success());

    let consumer_dir = tmp.0.join("consumer_app");
    fs::create_dir_all(consumer_dir.join("src")).unwrap();
    fs::create_dir_all(consumer_dir.join("tests")).unwrap();
    fs::write(
        consumer_dir.join("trit.toml"),
        "[package]\nname = \"consumer_app\"\nversion = \"0.1.0\"\nkind = \"bin\"\n\n[dependencies]\next_plugin = { dyna = \"../ext_plugin/target/tril/ext_plugin.dyna\" }\n",
    )
    .unwrap();
    fs::write(
        consumer_dir.join("src").join("main.tril"),
        "use std.io.println\nuse ext_plugin.{Scaler, combine}\n\nfunc main() -> i27 {\n    val s = Scaler.new(3)\n    val out = combine(5, 6) + s.apply(2)\n    println(\"ext=${out}\")\n    return 0\n}\n",
    )
    .unwrap();
    fs::write(
        consumer_dir.join("tests").join("ext_test.tril"),
        "use ext_plugin.{Scaler, combine}\n\nfunc main() -> i27 {\n    if combine(2, 5) != 20 { return 1 }\n    val s = Scaler.new(4)\n    if s.apply(5) != 30 { return 2 }\n    return 0\n}\n",
    )
    .unwrap();

    let run_consumer = run_trit(&consumer_dir, &btvm_exe, &["run"]);
    assert!(
        run_consumer.status.success(),
        "consumer run failed: {}",
        String::from_utf8_lossy(&run_consumer.stderr)
    );
    assert_eq!(String::from_utf8(run_consumer.stdout).unwrap(), "ext=56\n");
    let test_consumer = run_trit(&consumer_dir, &btvm_exe, &["test"]);
    assert!(test_consumer.status.success());

    // Hot-swap ext_plugin.dyna (BIAS 10 -> 100) without recompiling consumer_app.tef
    fs::write(
        plug_dir.join("src").join("lib.tril"),
        r#"pub var BIAS: i27 = 100

pub struct Scaler {
    factor: i27

    pub func new(factor: i27) -> Scaler {
        return Scaler { factor: factor }
    }

    pub func apply(self, x: i27) -> i27 {
        return x * self.factor + BIAS
    }
}

pub func api_version() -> i27 {
    return 1
}

pub func combine(a: i27, b: i27) -> i27 {
    return a * b + BIAS
}
"#,
    )
    .unwrap();
    let rebuild_plug = run_trit(&plug_dir, &btvm_exe, &["build", "--dyna"]);
    assert!(rebuild_plug.status.success());

    let tef_path = consumer_dir
        .join("target")
        .join("tril")
        .join("consumer_app.tef");
    let dyna_dir = plug_dir.join("target").join("tril");
    let hotswap_out = Command::new(&btvm_exe)
        .args([
            "run",
            tef_path.to_str().unwrap(),
            "--dyna-dir",
            dyna_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        hotswap_out.status.success(),
        "hot-swap run failed: {}",
        String::from_utf8_lossy(&hotswap_out.stderr)
    );
    assert_eq!(String::from_utf8(hotswap_out.stdout).unwrap(), "ext=236\n");
}

#[test]
fn example_projects_check_build_run_and_test() {
    let tmp = TempDir::new("examples");
    let btvm_exe = ensure_btvm_binary(&tmp.0);
    let examples_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("examples")
        .join("projects");

    let cases = [
        (
            "tlib_workspace",
            "crates/calculator/trit.toml",
            "scaled=390 clamped=300",
        ),
        (
            "dyna_plugin",
            "crates/plugin_host/trit.toml",
            "ver=2 score=142 total=123",
        ),
        ("parallel_stats", ".", "sum=66"),
    ];

    for (name, manifest_rel, expected_stdout) in cases {
        let src = examples_root.join(name);
        let dst = tmp.0.join(name);
        copy_dir_recursive(&src, &dst);

        let check = run_trit(&dst, &btvm_exe, &["check"]);
        assert!(
            check.status.success(),
            "example `{name}` check failed: {}",
            String::from_utf8_lossy(&check.stderr)
        );

        let build = run_trit(&dst, &btvm_exe, &["build"]);
        assert!(
            build.status.success(),
            "example `{name}` build failed: {}",
            String::from_utf8_lossy(&build.stderr)
        );

        let run = if manifest_rel == "." {
            run_trit(&dst, &btvm_exe, &["run"])
        } else {
            run_trit(&dst, &btvm_exe, &["run", "--manifest-path", manifest_rel])
        };
        assert!(
            run.status.success(),
            "example `{name}` run failed: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        let stdout = String::from_utf8(run.stdout).unwrap();
        assert!(
            stdout.contains(expected_stdout),
            "example `{name}` stdout `{stdout}` missing `{expected_stdout}`"
        );

        let test = run_trit(&dst, &btvm_exe, &["test"]);
        assert!(
            test.status.success(),
            "example `{name}` test failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&test.stdout),
            String::from_utf8_lossy(&test.stderr)
        );
    }
}

#[test]
fn trit_store_lockfile_ldd_and_multiversion_closure() {
    let tmp = TempDir::new("store");
    let btvm_exe = ensure_btvm_binary(&tmp.0);
    let store_dir = tmp.0.join("trit_store");

    // 1. `trit store path` respects `TRIT_STORE`
    let store_path_out = run_trit_in_store(&tmp.0, &btvm_exe, &store_dir, &["store", "path"]);
    assert!(store_path_out.status.success());
    assert_eq!(
        PathBuf::from(String::from_utf8(store_path_out.stdout).unwrap().trim()),
        store_dir
    );

    // 2. Build `calc` 1.2.0 and `calc` 2.0.0 into distinct `.dyna` packages and add both to Store
    let calc_v1_dir = tmp.0.join("calc_v1");
    let calc_v2_dir = tmp.0.join("calc_v2");
    for (dir, ver, expr) in [
        (&calc_v1_dir, "1.2.0", "x * 10 + 1"),
        (&calc_v2_dir, "2.0.0", "x * 100 + 2"),
    ] {
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("trit.toml"),
            format!("[package]\nname = \"calc\"\nversion = \"{ver}\"\nkind = \"dyna\"\n"),
        )
        .unwrap();
        fs::write(
            dir.join("src").join("lib.tril"),
            format!("pub func eval(x: i27) -> i27 {{ return {expr} }}\n"),
        )
        .unwrap();
        let build = run_trit_in_store(dir, &btvm_exe, &store_dir, &["build", "--dyna"]);
        assert!(
            build.status.success(),
            "build calc {ver} failed: {}",
            String::from_utf8_lossy(&build.stderr)
        );
        let dyna_artifact = dir.join("target").join("tril").join("calc.dyna");
        let add = run_trit_in_store(
            &tmp.0,
            &btvm_exe,
            &store_dir,
            &["store", "add", dyna_artifact.to_str().unwrap()],
        );
        assert!(
            add.status.success(),
            "store add failed: {}",
            String::from_utf8_lossy(&add.stderr)
        );
    }

    let list_out = run_trit_in_store(&tmp.0, &btvm_exe, &store_dir, &["store", "list"]);
    assert!(list_out.status.success());
    let list_text = String::from_utf8(list_out.stdout).unwrap();
    assert!(list_text.contains("calc\tv1.2.0"), "{list_text}");
    assert!(list_text.contains("calc\tv2.0.0"), "{list_text}");

    // 3. Consumer resolves `^1.2.0` + `^2.0.0` from Store, writes `trit.lock`, populates `<target>/tril/dyna`,
    //    executes with both versions simultaneously via `trit run`, and passes `trit ldd`.
    let app_dir = tmp.0.join("app");
    fs::create_dir_all(app_dir.join("src")).unwrap();
    fs::write(
        app_dir.join("trit.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nkind = \"bin\"\n\n[dependencies]\ncalc_v1 = { version = \"^1.2.0\", package = \"calc\" }\ncalc_v2 = { version = \"^2.0.0\", package = \"calc\" }\n",
    )
    .unwrap();
    fs::write(
        app_dir.join("src").join("main.tril"),
        "use std.io.println\nuse calc_v1\nuse calc_v2\n\nfunc main() -> i27 {\n    val r1 = calc_v1.eval(4)\n    val r2 = calc_v2.eval(4)\n    println(\"r1=${r1} r2=${r2}\")\n    return 0\n}\n",
    )
    .unwrap();

    let run_app = run_trit_in_store(&app_dir, &btvm_exe, &store_dir, &["run"]);
    assert!(
        run_app.status.success(),
        "store app run failed: {}",
        String::from_utf8_lossy(&run_app.stderr)
    );
    assert_eq!(String::from_utf8(run_app.stdout).unwrap(), "r1=41 r2=402\n");

    let lock_text = fs::read_to_string(app_dir.join("trit.lock")).unwrap();
    assert!(lock_text.contains("version = 1"), "{lock_text}");
    assert!(lock_text.contains("1.2.0"), "{lock_text}");
    assert!(lock_text.contains("2.0.0"), "{lock_text}");

    let view_dir = app_dir.join("target").join("tril").join("dyna");
    let view_entries: Vec<_> = fs::read_dir(&view_dir)
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    assert_eq!(
        view_entries.len(),
        2,
        "isolated view must contain both calc versions"
    );

    let tef_path = app_dir.join("target").join("tril").join("app.tef");
    let ldd_out = run_trit_in_store(
        &app_dir,
        &btvm_exe,
        &store_dir,
        &["ldd", tef_path.to_str().unwrap()],
    );
    assert!(
        ldd_out.status.success(),
        "trit ldd failed: {}",
        String::from_utf8_lossy(&ldd_out.stderr)
    );
    let ldd_text = String::from_utf8(ldd_out.stdout).unwrap();
    assert!(ldd_text.contains("v1.2.0"), "{ldd_text}");
    assert!(ldd_text.contains("v2.0.0"), "{ldd_text}");
    assert!(!ldd_text.contains("NOT FOUND"), "{ldd_text}");

    // `trit store verify` succeeds on intact store entries.
    let verify_ok = run_trit_in_store(&app_dir, &btvm_exe, &store_dir, &["store", "verify"]);
    assert!(
        verify_ok.status.success(),
        "store verify failed: {}",
        String::from_utf8_lossy(&verify_ok.stderr)
    );
    let verify_text = String::from_utf8(verify_ok.stdout).unwrap();
    assert!(
        verify_text.contains("Verified 2 store entry(s)"),
        "{verify_text}"
    );

    // Publish calc v1.2.1 (`x * 10 + 9`). Before `trit update`, build/run stays pinned at v1.2.0!
    let v121_dir = tmp.0.join("calc_v121");
    fs::create_dir_all(v121_dir.join("src")).unwrap();
    fs::write(
        v121_dir.join("trit.toml"),
        "[package]\nname = \"calc\"\nversion = \"1.2.1\"\nkind = [\"dyna\"]\n",
    )
    .unwrap();
    fs::write(
        v121_dir.join("src").join("lib.tril"),
        "pub func eval(x: i27) -> i27 {\n    return x * 10 + 9\n}\n",
    )
    .unwrap();
    let build_v121 = run_trit_in_store(&v121_dir, &btvm_exe, &store_dir, &["build", "--dyna"]);
    assert!(build_v121.status.success());
    let add_v121 = run_trit_in_store(
        &v121_dir,
        &btvm_exe,
        &store_dir,
        &["store", "add", "target/tril/calc.dyna"],
    );
    assert!(add_v121.status.success());

    let pinned_run = run_trit_in_store(&app_dir, &btvm_exe, &store_dir, &["run"]);
    assert!(pinned_run.status.success());
    assert_eq!(
        String::from_utf8(pinned_run.stdout).unwrap(),
        "r1=41 r2=402\n"
    );

    // `trit update` upgrades lockfile + projected view to 1.2.1 while keeping 2.0.0.
    let update_out = run_trit_in_store(&app_dir, &btvm_exe, &store_dir, &["update"]);
    assert!(
        update_out.status.success(),
        "trit update failed: {}",
        String::from_utf8_lossy(&update_out.stderr)
    );
    let updated_lock = fs::read_to_string(app_dir.join("trit.lock")).unwrap();
    assert!(
        updated_lock.contains("version = \"1.2.1\""),
        "{updated_lock}"
    );
    assert!(
        updated_lock.contains("version = \"2.0.0\""),
        "{updated_lock}"
    );
    assert!(
        !updated_lock.contains("version = \"1.2.0\""),
        "{updated_lock}"
    );

    let updated_run = run_trit_in_store(&app_dir, &btvm_exe, &store_dir, &["run"]);
    assert!(updated_run.status.success());
    assert_eq!(
        String::from_utf8(updated_run.stdout).unwrap(),
        "r1=49 r2=402\n"
    );

    // `trit store gc --lock <trit.lock>` prunes obsolete 1.2.0 and preserves active 1.2.1 + 2.0.0.
    let gc_out = run_trit_in_store(
        &app_dir,
        &btvm_exe,
        &store_dir,
        &[
            "store",
            "gc",
            "--lock",
            app_dir.join("trit.lock").to_str().unwrap(),
        ],
    );
    assert!(
        gc_out.status.success(),
        "trit store gc failed: {}",
        String::from_utf8_lossy(&gc_out.stderr)
    );
    let gc_text = String::from_utf8(gc_out.stdout).unwrap();
    assert!(gc_text.contains("-calc-1.2.0"), "{gc_text}");
    assert!(
        gc_text.contains("removed 1 entry(s), kept 2 entry(s)"),
        "{gc_text}"
    );

    let list_after_gc = run_trit_in_store(&app_dir, &btvm_exe, &store_dir, &["store", "list"]);
    let list_text = String::from_utf8(list_after_gc.stdout).unwrap();
    assert!(!list_text.contains("v1.2.0"), "{list_text}");
    assert!(list_text.contains("v1.2.1"), "{list_text}");
    assert!(list_text.contains("v2.0.0"), "{list_text}");

    // Tampering with a stored `.dyna` fails `trit store verify`.
    let bad_store = tmp.0.join("bad_store");
    let copy_dir = fs::read_dir(&store_dir)
        .unwrap()
        .filter_map(Result::ok)
        .find(|e| e.file_name().to_string_lossy().ends_with("-calc-1.2.1"))
        .unwrap();
    let bad_entry_dir = bad_store.join(copy_dir.file_name());
    fs::create_dir_all(&bad_entry_dir).unwrap();
    let mut tampered = fs::read(copy_dir.path().join("calc.dyna")).unwrap();
    let last = tampered.len() - 1;
    tampered[last] ^= 0xff;
    fs::write(bad_entry_dir.join("calc.dyna"), tampered).unwrap();
    let verify_bad = run_trit_in_store(&app_dir, &btvm_exe, &bad_store, &["store", "verify"]);
    assert!(
        !verify_bad.status.success(),
        "tampered store must fail verification"
    );
}

#[test]
fn trit_run_and_test_forward_backend_flags() {
    let tmp = TempDir::new("backend-flags");
    let btvm_exe = ensure_btvm_binary(&tmp.0);
    let proj_dir = tmp.0.join("flag_app");

    let scaffold = run_trit(&tmp.0, &btvm_exe, &["new", proj_dir.to_str().unwrap()]);
    assert!(
        scaffold.status.success(),
        "trit new failed: {}",
        String::from_utf8_lossy(&scaffold.stderr)
    );
    fs::create_dir_all(proj_dir.join("tests")).unwrap();
    fs::write(
        proj_dir.join("tests/basic.tril"),
        "func main() -> i27 {\n    return 0\n}\n",
    )
    .unwrap();

    let run_interp = run_trit(
        &proj_dir,
        &btvm_exe,
        &[
            "run",
            "--backend",
            "interp",
            "--no-jit",
            "--no-simd",
            "--no-gpu",
        ],
    );
    assert!(
        run_interp.status.success(),
        "trit run --backend interp failed: {}",
        String::from_utf8_lossy(&run_interp.stderr)
    );
    assert!(String::from_utf8_lossy(&run_interp.stdout).contains("Hello from Tril!"));

    let test_simd = run_trit(&proj_dir, &btvm_exe, &["test", "--backend", "simd"]);
    assert!(
        test_simd.status.success(),
        "trit test --backend simd failed: {}",
        String::from_utf8_lossy(&test_simd.stderr)
    );

    let run_headless = run_trit(
        &proj_dir,
        &btvm_exe,
        &["run", "--no-gui", "--sandbox", "--non-interactive"],
    );
    assert!(
        run_headless.status.success(),
        "trit run --no-gui --sandbox --non-interactive failed: {}",
        String::from_utf8_lossy(&run_headless.stderr)
    );

    let bad_run = run_trit(&proj_dir, &btvm_exe, &["run", "--backend", "foo"]);
    assert_eq!(bad_run.status.code(), Some(2));
    let bad_test = run_trit(&proj_dir, &btvm_exe, &["test", "--backend", "foo"]);
    assert_eq!(bad_test.status.code(), Some(2));
}
