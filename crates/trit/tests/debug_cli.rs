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
            std::env::temp_dir().join(format!("trit-dbg-{tag}-{}-{stamp}", std::process::id()));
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
        "failed to build btvm: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    target.join("debug").join(exe_name)
}

#[test]
fn trit_debug_end_to_end_on_tril_program() {
    let tmp = TempDir::new("tril");
    let btvm_bin = ensure_btvm_binary(&tmp.0);
    let pkg = tmp.0.join("dbg_app");
    fs::create_dir_all(pkg.join("src")).unwrap();
    fs::write(
        pkg.join("trit.toml"),
        "[package]\nname = \"dbg_app\"\nversion = \"0.1.0\"\nkind = \"bin\"\n",
    )
    .unwrap();

    // Multi-function program with i27, bool, f27, string params & locals.
    let main_src = "\
func add_scaled(a: i27, scale: i27) -> i27 {
    var acc = 3
    for i in 0..scale {
        acc += a
    }
    val result = acc
    return result
}

func main() -> i27 {
    val label = \"hello\"
    val ok = true
    val ratio: f27 = 1.5
    val total = add_scaled(5, 4)
    if total == 23 and ok and label == \"hello\" and ratio > 1.0 {
        return 0
    }
    return 1
}
";
    fs::write(pkg.join("src/main.tril"), main_src).unwrap();

    // Find the line numbers of `val total = add_scaled(5, 4)` and `return result`.
    let total_line = main_src
        .lines()
        .enumerate()
        .find(|(_, l)| l.contains("val total = add_scaled(5, 4)"))
        .map(|(i, _)| i + 1)
        .unwrap();
    let result_line = main_src
        .lines()
        .enumerate()
        .find(|(_, l)| l.contains("return result"))
        .map(|(i, _)| i + 1)
        .unwrap();

    let bp_main_src = format!("b main.tril:{total_line}");
    let bp_add_src = format!("b main.tril:{result_line}");

    let output = Command::new(env!("CARGO_BIN_EXE_trit"))
        .env("BTVM_BIN", &btvm_bin)
        .args(["debug", "--manifest-path"])
        .arg(pkg.join("trit.toml"))
        .args([
            "--cmd",
            &bp_main_src,
            "--cmd",
            &bp_add_src,
            "--cmd",
            "c",
            "--cmd",
            "l",
            "--cmd",
            "p label",
            "--cmd",
            "p ok",
            "--cmd",
            "p ratio",
            "--cmd",
            "c",
            "--cmd",
            "locals",
            "--cmd",
            "bt",
            "--cmd",
            "disas 2",
            "--cmd",
            "fin",
            "--cmd",
            "n",
            "--cmd",
            "p total",
            "--cmd",
            "c",
            "--cmd",
            "q",
        ])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "trit debug failed:\nstderr:\n{stderr}\nstdout:\n{stdout}"
    );
    assert!(
        stdout.contains("label : string = \"hello\" (len=5)"),
        "{stdout}"
    );
    assert!(stdout.contains("ok : bool = true"), "{stdout}");
    assert!(stdout.contains("ratio : f27 = 1.499"), "{stdout}");
    assert!(
        stdout.contains("=>"),
        "expected list source marker `=>`:\n{stdout}"
    );
    assert!(stdout.contains("[param] a: i27 = 5"), "{stdout}");
    assert!(stdout.contains("[param] scale: i27 = 4"), "{stdout}");
    assert!(stdout.contains("[local] acc: i27 = 23"), "{stdout}");
    assert!(stdout.contains("add_scaled"), "{stdout}");
    assert!(stdout.contains("#1: PC="), "{stdout}");
    assert!(stdout.contains("total : i27 = 23"), "{stdout}");
    assert!(stdout.contains("Program Halted"), "{stdout}");
}
