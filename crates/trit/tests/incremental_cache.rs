use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use trit::cli::run_args;

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = env::temp_dir().join(format!("btvm_trit_incr_{tag}_{nanos}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_trit(args: &[&str]) -> (i32, String, String) {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run_args(args, &mut out, &mut err, false);
    (
        code,
        String::from_utf8_lossy(&out).into_owned(),
        String::from_utf8_lossy(&err).into_owned(),
    )
}

#[test]
fn incremental_build_check_clean_and_dep_tlib_cache() {
    let ws = temp_dir("ws");
    let lib_dir = ws.join("mylib");
    let app_dir = ws.join("app");
    fs::create_dir_all(lib_dir.join("src")).unwrap();
    fs::create_dir_all(app_dir.join("src")).unwrap();

    fs::write(
        lib_dir.join("trit.toml"),
        "[package]\nname = \"mylib\"\nversion = \"0.1.0\"\nkind = \"lib\"\n",
    )
    .unwrap();
    fs::write(
        lib_dir.join("src").join("lib.tril"),
        "pub func add_magic(x: i27) -> i27 { return x + 40 }\n",
    )
    .unwrap();

    fs::write(
        app_dir.join("trit.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[dependencies]\nmylib = { path = \"../mylib\" }\n",
    )
    .unwrap();
    fs::write(
        app_dir.join("src").join("main.tril"),
        "use std.io\nuse mylib\nfunc main() -> i27 {\n    io.println_i27(mylib.add_magic(2))\n    return mylib.add_magic(2)\n}\n",
    )
    .unwrap();

    let manifest = app_dir.join("trit.toml");
    let manifest_s = manifest.to_str().unwrap();

    let (code, out, err) = run_trit(&["check", "--manifest-path", manifest_s]);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("Checking app"), "out: {out}");

    let (code, out, err) = run_trit(&["check", "--manifest-path", manifest_s]);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("Fresh app"), "out: {out}");

    let (code, out, err) = run_trit(&["build", "--manifest-path", manifest_s]);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("Finished app"), "out: {out}");

    let deps_cache = app_dir
        .join("target")
        .join("tril")
        .join("cache")
        .join("deps");
    assert!(deps_cache.is_dir(), "expected deps cache directory");
    let cached_tlibs: Vec<_> = fs::read_dir(&deps_cache)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|x| x == "tlib"))
        .collect();
    assert_eq!(cached_tlibs.len(), 1, "expected mylib .tlib in deps cache");

    let (code, out, err) = run_trit(&["build", "--manifest-path", manifest_s]);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("Fresh app"), "out: {out}");

    // Editing app/src/main.tril rebuilds app while reusing mylib's cached `.tlib`.
    fs::write(
        app_dir.join("src").join("main.tril"),
        "use std.io\nuse mylib\nfunc main() -> i27 {\n    return mylib.add_magic(5)\n}\n",
    )
    .unwrap();
    let (code, out, err) = run_trit(&["build", "--manifest-path", manifest_s]);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("Finished app"), "out: {out}");

    let (code, out, err) = run_trit(&["build", "--manifest-path", manifest_s]);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("Fresh app"), "out: {out}");

    // Editing mylib/src/lib.tril invalidates both mylib cache & app target cache.
    fs::write(
        lib_dir.join("src").join("lib.tril"),
        "pub func add_magic(x: i27) -> i27 { return x + 50 }\n",
    )
    .unwrap();
    let (code, out, err) = run_trit(&["build", "--manifest-path", manifest_s]);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("Finished app"), "out: {out}");

    let std_out = ws.join("std.tlib");
    let (code, out, err) = run_trit(&["std", "precompile", "--out", std_out.to_str().unwrap()]);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("Precompiled std"), "out: {out}");
    assert!(std_out.is_file());

    let (code, out, err) = run_trit(&["clean", "--manifest-path", manifest_s]);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("Removed"), "out: {out}");
    assert!(!app_dir.join("target").join("tril").exists());

    let (code, out, err) = run_trit(&["build", "--manifest-path", manifest_s]);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("Finished app"), "out: {out}");

    let _ = fs::remove_dir_all(&ws);
}
