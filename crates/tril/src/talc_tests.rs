use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

#[test]
fn talc_check_emits_source_annotated_diagnostics() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!("talc-diag-{}-{stamp}.tril", process::id()));
    fs::write(&path, "func main() -> i27 {\n    val x: i27 = \"bad\"\n}\n").unwrap();

    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run_args(
        [OsString::from("check"), path.as_os_str().to_os_string()],
        &mut out,
        &mut err,
    );
    let _ = fs::remove_file(&path);

    assert_eq!(code, 1);
    assert!(out.is_empty());
    let text = String::from_utf8(err).unwrap();
    assert!(text.contains("error:"), "{text}");
    assert!(text.contains("--> "), "{text}");
    assert!(text.contains("val x: i27 = \"bad\""), "{text}");
    assert!(text.contains('^'), "{text}");
}

#[test]
fn talc_help_version_emit_map_kind_and_lib_work() {
    for flag in ["--help", "-h"] {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_args([OsString::from(flag)], &mut out, &mut err);
        assert_eq!(code, 0);
        assert!(err.is_empty());
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("--emit-map")
                && text.contains("--kind")
                && text.contains("--lib")
                && text.contains("--tlib"),
            "{text}"
        );
    }
    for flag in ["--version", "-V"] {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_args([OsString::from(flag)], &mut out, &mut err);
        assert_eq!(code, 0);
        assert!(err.is_empty());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("talc {}\n", env!("CARGO_PKG_VERSION"))
        );
    }

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("talc-map-{}-{stamp}", process::id()));
    let lib_dir = dir.join("mylib");
    fs::create_dir_all(&lib_dir).unwrap();
    let lib_file = lib_dir.join("lib.tril");
    fs::write(
        &lib_file,
        "pub func double_plus(x: i27) -> i27 {\n    return (x * 2) + 1\n}\n",
    )
    .unwrap();

    // Check library without `main` succeeds with `--kind lib` and fails under default `--kind bin`.
    let mut lout = Vec::new();
    let mut lerr = Vec::new();
    assert_eq!(
        run_args(
            [
                OsString::from("check"),
                lib_file.as_os_str().to_os_string(),
                OsString::from("--kind"),
                OsString::from("lib"),
            ],
            &mut lout,
            &mut lerr,
        ),
        0,
        "{}",
        String::from_utf8_lossy(&lerr)
    );
    assert_eq!(
        run_args(
            [OsString::from("check"), lib_file.as_os_str().to_os_string(),],
            &mut Vec::new(),
            &mut lerr,
        ),
        1
    );

    let src = dir.join("app.tril");
    let tef = dir.join("app.tef");
    let map = dir.join("app.map");
    fs::write(
        &src,
        "use std.io.println;\nuse mylib;\nfunc main() -> i27 {\n    val v = mylib.double_plus(4);\n    println(\"v=${v}\");\n    return 0;\n}\n",
    )
    .unwrap();

    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut lib_spec = OsString::from("mylib=");
    lib_spec.push(lib_dir.as_os_str());
    let code = run_args(
        [
            OsString::from("build"),
            src.as_os_str().to_os_string(),
            OsString::from("--lib"),
            lib_spec,
            OsString::from("-o"),
            tef.as_os_str().to_os_string(),
            OsString::from("--emit-map"),
            map.as_os_str().to_os_string(),
        ],
        &mut out,
        &mut err,
    );
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
    assert!(tef.exists());
    let map_text = fs::read_to_string(&map).unwrap();
    assert!(map_text.contains("__fn_main"), "{map_text}");
    assert!(map_text.contains("app.tril:"), "{map_text}");

    let mut out2 = Vec::new();
    let mut err2 = Vec::new();
    let bad = run_args(
        [
            OsString::from("build"),
            src.as_os_str().to_os_string(),
            OsString::from("--emit=mir"),
            OsString::from("--emit-map"),
            map.as_os_str().to_os_string(),
        ],
        &mut out2,
        &mut err2,
    );
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(bad, 2);
    assert!(
        String::from_utf8(err2)
            .unwrap()
            .contains("--emit-map requires --emit=tef")
    );
}
