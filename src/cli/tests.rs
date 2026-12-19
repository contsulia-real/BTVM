use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let path = std::env::temp_dir().join(format!(
            "btvm-cli-{}-{}",
            std::process::id(),
            time.as_nanos()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn invoke<I, S>(args: I) -> (i32, String, String)
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut out = Vec::new();
    let mut err = Vec::new();
    let status = run_args(args, &mut out, &mut err);
    (
        status,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

#[test]
fn run_prints_diagnostics_and_multiple_memory_views() {
    let directory = TempDir::new();
    let image = directory.0.join("program.tef");
    let bytes = tasm::assemble_to_bytes(
        ".entry 0\n.segment code, 0, rx\nFILL [value], 12, 1\nHALT\n\
         .segment result, -27, rw\nvalue: .reserve 27\n\
         .segment hidden, 100, none\n.trits \"+-\"",
    )
    .unwrap();
    fs::write(&image, bytes).unwrap();

    let (status, out, err) = invoke([
        "run".as_ref(),
        "--memory".as_ref(),
        "-27:27".as_ref(),
        image.as_os_str(),
        "--memory".as_ref(),
        "100:2".as_ref(),
    ]);
    assert_eq!(status, 0, "{err}");
    assert!(err.is_empty());
    assert!(out.contains("PC=72\nEXEC=0 (Halted)\n"));
    assert!(out.contains(&format!(
        "Memory [-27..=-1]: 0++{} (value=12)",
        "0".repeat(24)
    )));
    assert!(out.contains("Memory [100..=101]: +- (value=-2)"));

    let (status, out, err) = invoke([
        "run".as_ref(),
        image.as_os_str(),
        "--memory".as_ref(),
        "200:1".as_ref(),
        "--memory".as_ref(),
        "100:2".as_ref(),
    ]);
    assert_eq!(status, 1);
    assert!(err.contains("--memory 200:1"), "{err}");
    assert!(out.contains("Memory [100..=101]: +- (value=-2)"));
}

#[test]
fn help_usage_errors_and_runtime_failures_return_status_codes() {
    for args in [vec!["--help"], vec!["run", "any.tef", "--help"]] {
        let (status, out, err) = invoke(args);
        assert_eq!(status, 0, "{err}");
        assert!(out.contains("btvm run") && out.contains("--memory") && out.contains("--profile"));
        assert!(!out.contains("btvm assemble"));
    }
    for args in [
        vec![],
        vec!["unknown"],
        vec!["assemble", "input.tasm", "-o", "out.tef"],
        vec!["disassemble", "input.tef", "-o", "out.tasm"],
        vec!["run", "input.tef", "-o", "out"],
        vec!["run", "input.tef", "--memory"],
        vec!["run", "input.tef", "--memory", "one:3"],
        vec!["run", "input.tef", "--memory", "1:0"],
        vec!["run", "input.tef", "--memory", "1:-2"],
        vec!["run", "input.tef", "--dir"],
        vec!["run", "input.tef", "--ro-dir"],
        vec!["run", "a.tef", "b.tef"],
    ] {
        let (status, out, err) = invoke(args);
        assert_eq!(status, 2, "{err}");
        assert!(out.is_empty());
        assert!(err.contains("Usage:"));
    }

    let directory = TempDir::new();
    let output = directory.0.join("bad.tef");
    let run = || invoke(["run".as_ref(), output.as_os_str()]);
    let (status, _, err) = run();
    assert_eq!(status, 1);
    assert!(err.contains("could not read"), "{err}");

    fs::write(&output, [121]).unwrap();
    let (status, _, err) = run();
    assert_eq!(status, 1);
    assert!(err.contains("truncated TEF"), "{err}");

    for (instruction, detail) in [
        ("TRAP -7", "SoftwareTrap at PC=0 trap code=-7"),
        (
            "DIV.1 [100], [101], [102], 1",
            "DivisionByZero at PC=0 element index=0",
        ),
        ("JMP 1000", "UnmappedMemory at PC=1000 address=1000"),
    ] {
        let bytes = tasm::assemble_to_bytes(&format!(
            ".entry 0\n.segment code, 0, rx\n{instruction}\n\
             .segment data, 100, rw\n.reserve 3"
        ))
        .unwrap();
        fs::write(&output, bytes).unwrap();
        let (status, out, err) = run();
        assert_eq!(status, 1);
        assert!(err.is_empty(), "{err}");
        assert!(out.contains("EXEC=-1 (Faulted)"), "{out}");
        assert!(out.contains(&format!("Fault={detail}")), "{out}");
    }
}

#[test]
fn run_with_profile_reports_counts_to_stderr_without_polluting_stdout() {
    let directory = TempDir::new();
    let tef_path = directory.0.join("prof.tef");
    let bytes = tasm::assemble_to_bytes(
        ".entry 0\n\
         .segment code, 0, rx\n\
         FILL.27 [req], 10, 1\n\
         FILL.27 [req+27], 1, 1\n\
         FILL.27 [req+54], msg, 1\n\
         FILL.27 [req+81], 9, 1\n\
         FILL.27 [req+108], 0, 1\n\
         SYSCALL [req], [req]\n\
         FILL.27 [req], 0, 1\n\
         FILL.27 [req+27], 0, 1\n\
         SYSCALL [req], [req]\n\
         HALT\n\
         .segment ro, 2000, r\n\
         msg: .utf8 \"guest-ok\\n\"\n\
         .segment data, 4000, rw\n\
         req: .reserve 135\n",
    )
    .unwrap();
    fs::write(&tef_path, bytes).unwrap();

    let (status, out, err) = invoke([
        "run".as_ref(),
        tef_path.as_os_str(),
        "--schedule".as_ref(),
        "parallel".as_ref(),
        "--profile".as_ref(),
    ]);
    assert_eq!(status, 0, "{err}");
    assert_eq!(out, "guest-ok\n");
    assert!(err.contains("Profile: instructions=9,"), "{err}");
    assert!(err.contains("syscalls=2,"), "{err}");
    assert!(err.contains("Top opcodes:"), "{err}");
    assert!(err.contains("FILL: 7"), "{err}");
    assert!(err.contains("SYSCALL: 2"), "{err}");
    assert!(err.contains("Top PCs:"), "{err}");
}

#[test]
fn help_version_symbols_trace_and_max_steps_work() {
    for args in [vec!["-h"], vec!["run", "any.tef", "-h"]] {
        let (status, out, err) = invoke(args);
        assert_eq!(status, 0, "{err}");
        assert!(out.contains("--symbols") && out.contains("--max-steps"));
        assert!(err.is_empty());
    }
    for args in [vec!["--version"], vec!["-V"], vec!["run", "any.tef", "-V"]] {
        let (status, out, err) = invoke(args);
        assert_eq!(status, 0, "{err}");
        assert_eq!(out, format!("btvm {}\n", env!("CARGO_PKG_VERSION")));
        assert!(err.is_empty());
    }
    for args in [
        vec!["run", "a.tef", "--symbols"],
        vec!["run", "a.tef", "--trace-limit", "0"],
        vec!["run", "a.tef", "--max-steps", "0"],
        vec!["run", "a.tef", "--max-steps", "nope"],
    ] {
        let (status, out, err) = invoke(args);
        assert_eq!(status, 2, "{err}");
        assert!(out.is_empty());
        assert!(err.contains("Usage:"));
    }

    let directory = TempDir::new();
    let tef_path = directory.0.join("traced.tef");
    let map_path = directory.0.join("traced.map");
    let (bytes, map) = tasm::assemble_to_bytes_with_map(
        ".entry 0\n\
         .segment code, 0, rx\n\
         ; demo.tril:10\n\
         __fn_main:\n\
         __fn_main_bb0:\n\
         FILL.27 [req], 10, 1\n\
         FILL.27 [req+27], 1, 1\n\
         FILL.27 [req+54], msg, 1\n\
         FILL.27 [req+81], 4, 1\n\
         FILL.27 [req+108], 0, 1\n\
         SYSCALL [req], [req]\n\
         ; demo.tril:12\n\
         HALT\n\
         .segment ro, 2000, r\n\
         msg: .utf8 \"ok!\\n\"\n\
         .segment data, 4000, rw\n\
         req: .reserve 135\n",
    )
    .unwrap();
    fs::write(&tef_path, bytes).unwrap();
    fs::write(&map_path, map).unwrap();

    let (status, out, err) = invoke([
        "run".as_ref(),
        tef_path.as_os_str(),
        "--symbols".as_ref(),
        map_path.as_os_str(),
        "--profile".as_ref(),
        "--trace-limit".as_ref(),
        "3".as_ref(),
    ]);
    assert_eq!(status, 0, "{err}");
    assert_eq!(out, "ok!\n");
    assert!(err.contains("Top functions:\n  __fn_main: 7"), "{err}");
    assert!(err.contains("(__fn_main"), "{err}");
    assert!(err.contains("@ demo.tril:10"), "{err}");
    assert!(
        err.contains("Trace (showing 3 of 7 instructions):"),
        "{err}"
    );
    assert!(
        err.contains("  [1] C0 PC=0 (__fn_main @ demo.tril:10) FILL"),
        "{err}"
    );

    // Infinite loop stopped cleanly by --max-steps
    let loop_tef = directory.0.join("loop.tef");
    let loop_bytes =
        tasm::assemble_to_bytes(".entry 0\n.segment code, 0, rx\nloop: JMP rel(0)\n").unwrap();
    fs::write(&loop_tef, loop_bytes).unwrap();
    let (status, _, err) = invoke([
        "run".as_ref(),
        loop_tef.as_os_str(),
        "--max-steps".as_ref(),
        "5".as_ref(),
    ]);
    assert_eq!(status, 1);
    assert!(
        err.contains("step limit exceeded after 5 instructions"),
        "{err}"
    );

    // Symbolicated fault reporting + full ATI v1 multi-frame stack backtrace
    let fault_tef = directory.0.join("fault.tef");
    let fault_map = directory.0.join("fault.map");
    let (f_bytes, f_map) = tasm::assemble_to_bytes_with_map(
        ".entry 0\n.segment code, 0, rx\n; err.tril:42\n__fn_fail:\n    TRAP -5\n",
    )
    .unwrap();
    fs::write(&fault_tef, f_bytes).unwrap();
    fs::write(&fault_map, f_map).unwrap();
    let (status, out, _) = invoke([
        "run".as_ref(),
        fault_tef.as_os_str(),
        "--symbols".as_ref(),
        fault_map.as_os_str(),
    ]);
    assert_eq!(status, 1);
    assert!(
        out.contains("Fault=SoftwareTrap at PC=0 (__fn_fail @ err.tril:42) trap code=-5"),
        "{out}"
    );
    assert!(
        out.contains("Backtrace:\n  #0: PC=0 (__fn_fail @ err.tril:42)"),
        "{out}"
    );

    // Multi-level ATI v1 stack backtrace via tril (`main -> outer -> inner -> boom`)
    let bt_tef = directory.0.join("bt.tef");
    let bt_map = directory.0.join("bt.map");
    let (bt_bytes, bt_sym) = tril::compile_to_tef_bytes_with_map(
        r#"
func boom() -> i27 {
    unsafe { asm { TRAP -9 } }
    return 0
}

func inner() -> i27 {
    return boom() + 1
}

func outer() -> i27 {
    return inner() + 2
}

func main() -> i27 {
    return outer()
}
"#,
    )
    .unwrap();
    fs::write(&bt_tef, bt_bytes).unwrap();
    fs::write(&bt_map, bt_sym).unwrap();
    let (bt_status, bt_out, bt_err) = invoke([
        "run".as_ref(),
        bt_tef.as_os_str(),
        "--symbols".as_ref(),
        bt_map.as_os_str(),
    ]);
    assert_eq!(bt_status, 1);
    assert!(bt_out.is_empty(), "guest stdout must stay empty: {bt_out}");
    assert!(
        bt_err.contains("Fault=SoftwareTrap at PC="),
        "expected fault on stderr: {bt_err}"
    );
    assert!(bt_err.contains("Backtrace:"), "{bt_err}");
    assert!(bt_err.contains("#0: PC="), "{bt_err}");
    assert!(bt_err.contains("__fn_boom @ <entry>:"), "{bt_err}");
    assert!(bt_err.contains("__fn_inner+"), "{bt_err}");
    assert!(bt_err.contains("__fn_outer+"), "{bt_err}");
    assert!(bt_err.contains("__fn_main+"), "{bt_err}");
    assert!(bt_err.contains("__start+"), "{bt_err}");
}

#[test]
fn tril_example_end_to_end_symbolicated_profile_and_trace() {
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/tril/expr_eval.tril");
    let (bytes, map) = tril::compile_file_to_tef_bytes_with_map(&example).unwrap();
    let directory = TempDir::new();
    let tef_path = directory.0.join("expr_eval.tef");
    let map_path = directory.0.join("expr_eval.map");
    fs::write(&tef_path, bytes).unwrap();
    fs::write(&map_path, map).unwrap();

    let (status, out, err) = invoke([
        "run".as_ref(),
        tef_path.as_os_str(),
        "--symbols".as_ref(),
        map_path.as_os_str(),
        "--profile".as_ref(),
        "--trace-limit".as_ref(),
        "25".as_ref(),
    ]);
    assert_eq!(status, 0, "{err}");
    assert!(
        out.contains("a=7(0t+-+) b=34(0t++-+) c=24(0t+0-0) d=-12(0t--0)"),
        "{out}"
    );
    assert!(!out.contains("Top functions:"));
    assert!(err.contains("Top functions:"), "{err}");
    assert!(err.contains("__fn_"), "{err}");
    assert!(err.contains(".tril:"), "{err}");
    assert!(err.contains("Trace (showing 25 of "), "{err}");
}

#[test]
fn backend_flags_validate_and_run_cleanly() {
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/tril/expr_eval.tril");
    let bytes = tril::compile_file_to_tef_bytes(&example).unwrap();
    let directory = TempDir::new();
    let tef_path = directory.0.join("expr_eval.tef");
    fs::write(&tef_path, bytes).unwrap();

    for flags in [
        vec!["--backend", "auto"],
        vec!["--backend", "interp"],
        vec!["--backend", "auto", "--no-gpu", "--no-jit", "--no-simd"],
        vec!["--backend", "simd"],
    ] {
        let mut args: Vec<&OsStr> = vec!["run".as_ref(), tef_path.as_os_str()];
        for f in flags {
            args.push(f.as_ref());
        }
        let (status, out, err) = invoke(args);
        assert_eq!(status, 0, "{err}");
        assert!(out.contains("a=7(0t+-+)"), "{out}");
    }

    let (status, _, err) = invoke([
        "run".as_ref(),
        tef_path.as_os_str(),
        "--backend".as_ref(),
        "bogus".as_ref(),
    ]);
    assert_eq!(status, 2);
    assert!(err.contains("--backend requires"), "{err}");

    let (status, _, err) = invoke([
        "run".as_ref(),
        tef_path.as_os_str(),
        "--backend".as_ref(),
        "auto".as_ref(),
        "--backend".as_ref(),
        "interp".as_ref(),
    ]);
    assert_eq!(status, 2);
    assert!(
        err.contains("--backend can only be specified once"),
        "{err}"
    );
}

#[test]
fn btvm_debug_breakpoints_stepping_watchpoints_locals_and_disas_work() {
    let dir = TempDir::new();
    let tasm_src = "\
; demo.tril:1
.entry __start
.segment code, 0, rx
__start:
    FILL.27 [stack+900], 0, 1
    SETFP [stack+900]
    FILL.27 [FP-27], 7, 1
    GETFP [FP-81]
    SETFP [FP-108]
    JAL [FP+0], rel(__fn_helper)
    SETFP [[FP+27]]
    HALT
; demo.tril:10
__fn_helper:
; var x 81 27 0 i27
; var flag -27 1 0 bool
; var sum -54 27 0 i27
    FILL.1 [FP-27], 1, 1
; demo.tril:11
    FILL.27 [FP-54], 0, 1
; demo.tril:12
    ADD.27 [FP-54], [FP+81], [FP+81], 1
; demo.tril:13
    JMP [FP+0]
.segment bss, -4096, rw
stack:
    .reserve 1024
";
    let (program, map_text) = tasm::assemble_with_map(tasm_src).unwrap();
    assert!(
        map_text.contains("V __fn_helper x 81 27 0 i27"),
        "{map_text}"
    );
    assert!(
        map_text.contains("V __fn_helper flag -27 1 0 bool"),
        "{map_text}"
    );
    assert!(
        map_text.contains("V __fn_helper sum -54 27 0 i27"),
        "{map_text}"
    );

    let tef_path = dir.0.join("demo.tef");
    let map_path = dir.0.join("demo.map");
    fs::write(&tef_path, program.to_bytes().unwrap()).unwrap();
    fs::write(&map_path, &map_text).unwrap();

    let (status, out, err) = invoke([
        "debug".as_ref(),
        tef_path.as_os_str(),
        "--cmd".as_ref(),
        "b __fn_helper".as_ref(),
        "--cmd".as_ref(),
        "bl".as_ref(),
        "--cmd".as_ref(),
        "c".as_ref(),
        "--cmd".as_ref(),
        "disas 3".as_ref(),
        "--cmd".as_ref(),
        "bt".as_ref(),
        "--cmd".as_ref(),
        "si".as_ref(),
        "--cmd".as_ref(),
        "watch sum".as_ref(),
        "--cmd".as_ref(),
        "n".as_ref(),
        "--cmd".as_ref(),
        "locals".as_ref(),
        "--cmd".as_ref(),
        "p x".as_ref(),
        "--cmd".as_ref(),
        "p flag".as_ref(),
        "--cmd".as_ref(),
        "n".as_ref(),
        "--cmd".as_ref(),
        "p sum".as_ref(),
        "--cmd".as_ref(),
        "x/1 FP-54".as_ref(),
        "--cmd".as_ref(),
        "d 1".as_ref(),
        "--cmd".as_ref(),
        "regs".as_ref(),
        "--cmd".as_ref(),
        "fin".as_ref(),
        "--cmd".as_ref(),
        "c".as_ref(),
        "--cmd".as_ref(),
        "q".as_ref(),
    ]);
    assert_eq!(status, 0, "stderr: {err}\nstdout: {out}");
    assert!(out.contains("Breakpoint 1 set at PC="), "{out}");
    assert!(out.contains("Breakpoint 1 hit (__fn_helper)"), "{out}");
    assert!(out.contains("FILL.1"), "{out}");
    assert!(out.contains("#0: PC="), "{out}");
    assert!(out.contains("#1: PC="), "{out}");
    assert!(out.contains("Watchpoint 2 set on sum"), "{out}");
    assert!(out.contains("Watchpoint 2 triggered"), "{out}");
    assert!(out.contains("[param] x: i27 = 7"), "{out}");
    assert!(out.contains("[local] flag: bool = true"), "{out}");
    assert!(out.contains("x : i27 = 7"), "{out}");
    assert!(out.contains("flag : bool = true"), "{out}");
    assert!(out.contains("sum : i27 = 14"), "{out}");
    assert!(out.contains("14  ("), "{out}");
    assert!(out.contains("Thread 0"), "{out}");
    assert!(out.contains("Program Halted"), "{out}");
}

#[test]
fn perm_subcommand_list_revoke_clear_and_sandbox_flag() {
    use crate::perm::store::FilePermissionStore;
    use crate::perm::{PermissionStore, PersistentGrant, PersistentGrantEntry};

    let dir = TempDir::new();
    let db_path = dir.0.join("permissions.db");
    let mut store = FilePermissionStore::new(db_path.clone());
    store
        .record(PersistentGrantEntry {
            pkg_name: "demo".into(),
            pkg_version: "0.1.0".into(),
            content_hash_hex: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                .into(),
            permission: "fs:read:assets".into(),
            grant: PersistentGrant::Always,
        })
        .unwrap();
    store
        .record(PersistentGrantEntry {
            pkg_name: "demo".into(),
            pkg_version: "0.1.0".into(),
            content_hash_hex: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                .into(),
            permission: "net:connect:127.0.0.1:8080".into(),
            grant: PersistentGrant::WhileInUse,
        })
        .unwrap();

    let mut out = Vec::new();
    let act = perm::parse_perm_args(vec!["list".into()]).unwrap();
    assert_eq!(
        perm::run_perm_command_with_store(act, Some(db_path.clone()), &mut out).unwrap(),
        0
    );
    let listed = String::from_utf8(out).unwrap();
    assert!(listed.contains("demo\t0.1.0\t0123456789abcdef\tfs:read:assets\tAlways"));
    assert!(listed.contains("net:connect:127.0.0.1:8080\tWhileInUse"));

    let mut out = Vec::new();
    let act = perm::parse_perm_args(vec![
        "revoke".into(),
        "demo".into(),
        "fs:read:assets".into(),
    ])
    .unwrap();
    assert_eq!(
        perm::run_perm_command_with_store(act, Some(db_path.clone()), &mut out).unwrap(),
        0
    );
    assert!(String::from_utf8(out).unwrap().contains("revoked 1"));

    let mut out = Vec::new();
    let act = perm::parse_perm_args(vec!["clear".into()]).unwrap();
    assert_eq!(
        perm::run_perm_command_with_store(act, Some(db_path), &mut out).unwrap(),
        0
    );
    assert!(String::from_utf8(out).unwrap().contains("cleared 1"));

    let (status, out, err) = invoke(["perm", "--help"]);
    assert_eq!(status, 0, "{err}");
    assert!(out.contains("btvm perm"));

    let (status, _, err) = invoke(["perm", "unknown"]);
    assert_eq!(status, 2, "{err}");

    let image = dir.0.join("app.tef");
    fs::write(
        &image,
        tasm::assemble_to_bytes(".entry 0\n.segment code, 0, rx\nHALT\n").unwrap(),
    )
    .unwrap();
    let (status, _, err) = invoke([
        "run".as_ref(),
        "--sandbox".as_ref(),
        "--non-interactive".as_ref(),
        image.as_os_str(),
    ]);
    assert_eq!(status, 0, "{err}");

    // Direct standalone `.tef` invocation (`btvm <input.tef>`) works without `run`.
    let direct_tef = dir.0.join("direct.tef");
    let direct_bytes = tril::compile_to_tef_bytes(
        "use std.io.println\nfunc main() -> i27 {\n    println(\"direct-ok\")\n    return 0\n}\n",
    )
    .unwrap();
    fs::write(&direct_tef, direct_bytes).unwrap();
    let (status, out, err) = invoke([direct_tef.as_os_str()]);
    assert_eq!(status, 0, "{err}");
    assert_eq!(out, "direct-ok\n");
    let (status, out, err) = invoke([direct_tef.as_os_str(), "--help".as_ref()]);
    assert_eq!(status, 0, "{err}");
    assert!(out.contains("btvm <input.tef>"));

    let missing_tef = dir.0.join("does_not_exist.tef");
    let (status, _, err) = invoke([missing_tef.as_os_str()]);
    assert_eq!(status, 1);
    assert!(err.contains("could not read"), "{err}");
}
