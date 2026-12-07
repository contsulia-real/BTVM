use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

struct TempDirGuard {
    dir: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}_{}_{}", std::process::id(), nanos));
        fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn trit_bin() -> &'static str {
    env!("CARGO_BIN_EXE_trit")
}

#[test]
fn trit_fmt_check_format_stdin_and_error_rejection() {
    let tmp = TempDirGuard::new("trit_fmt_cli");
    let pkg_dir = tmp.dir.join("app");
    fs::create_dir_all(pkg_dir.join("src")).unwrap();
    fs::write(
        pkg_dir.join("trit.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nkind = \"bin\"\n",
    )
    .unwrap();
    let main_tril = pkg_dir.join("src/main.tril");
    let messy = "func   main(  )   ->   i27 {\nval x=1+2\nreturn   x\n}\n";
    fs::write(&main_tril, messy).unwrap();

    // 1. `--check` fails with exit 1 on unformatted source.
    let check_dirty = Command::new(trit_bin())
        .args(["fmt", "--check", "--manifest-path"])
        .arg(pkg_dir.join("trit.toml"))
        .output()
        .unwrap();
    assert_eq!(check_dirty.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&check_dirty.stdout).contains("Diff in"),
        "expected Diff notice in stdout, got: {}",
        String::from_utf8_lossy(&check_dirty.stdout)
    );

    // 2. Formatting in place succeeds, then `--check` exits 0.
    let fmt_ok = Command::new(trit_bin())
        .args(["fmt", "--manifest-path"])
        .arg(pkg_dir.join("trit.toml"))
        .output()
        .unwrap();
    assert!(
        fmt_ok.status.success(),
        "trit fmt failed: {}",
        String::from_utf8_lossy(&fmt_ok.stderr)
    );
    let formatted_on_disk = fs::read_to_string(&main_tril).unwrap();
    assert!(formatted_on_disk.contains("func main() -> i27 {"));
    assert!(formatted_on_disk.contains("    val x = 1 + 2"));

    let check_clean = Command::new(trit_bin())
        .args(["fmt", "--check", "--manifest-path"])
        .arg(pkg_dir.join("trit.toml"))
        .output()
        .unwrap();
    assert_eq!(check_clean.status.code(), Some(0));

    // 3. `--stdin` formats piped source cleanly.
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new(trit_bin())
        .args(["fmt", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(messy.as_bytes())
        .unwrap();
    let stdin_out = child.wait_with_output().unwrap();
    assert!(stdin_out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&stdin_out.stdout),
        formatted_on_disk
    );

    // 4. Syntax error rejects formatting with non-zero exit and does NOT overwrite file.
    let broken_file = tmp.dir.join("broken.tril");
    let broken_src = "func bad( {\n";
    fs::write(&broken_file, broken_src).unwrap();
    let bad_res = Command::new(trit_bin())
        .args(["fmt"])
        .arg(&broken_file)
        .output()
        .unwrap();
    assert!(!bad_res.status.success());
    assert_eq!(fs::read_to_string(&broken_file).unwrap(), broken_src);
}
