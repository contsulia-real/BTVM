use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

use tasm::assemble_to_bytes;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("tasm-cli-acc-{}-{}", std::process::id(), time));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tasm_cmd(args: &[&OsStr]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tasm"))
        .args(args)
        .output()
        .unwrap()
}

fn tasm_ok(args: &[&OsStr]) -> String {
    let result = tasm_cmd(args);
    assert_eq!(
        result.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(result.stderr.is_empty());
    String::from_utf8(result.stdout).unwrap()
}

#[test]
fn tasm_binary_round_trips_p0_float_and_concurrency_programs() {
    let dir = TempDir::new();
    let source = dir.0.join("mixed input.tasm");
    let image = dir.0.join("mixed output.tef");
    let dis_short = dir.0.join("dis short.tasm");
    let dis_long = dir.0.join("dis long.tasm");
    let round = dir.0.join("round trip.tef");

    let program_src = "\
.entry 0
.segment code, 0, rx
    FILL.27 [ival], 7, 1
    ITOF.54 [fval], [ival], 1
    FSQRT.54 [fval], [fval], 1
    SPAWN [cid], worker, [0]
    JOIN [status], [cid]
    HALT
worker:
    CID [self_id]
    YIELD
    HALT
.segment data, -500, rw
cid:     .word 0
self_id: .word 0
status:  .trit 0
ival:    .reserve 27
fval:    .reserve 54
";
    fs::write(&source, program_src).unwrap();

    let out = tasm_ok(&[source.as_os_str(), "-o".as_ref(), image.as_os_str()]);
    assert!(out.is_empty());

    tasm_ok(&[
        "-d".as_ref(),
        image.as_os_str(),
        "-o".as_ref(),
        dis_short.as_os_str(),
    ]);
    tasm_ok(&[
        "--disassemble".as_ref(),
        image.as_os_str(),
        "-o".as_ref(),
        dis_long.as_os_str(),
    ]);
    tasm_ok(&[dis_short.as_os_str(), "-o".as_ref(), round.as_os_str()]);

    let bytes = fs::read(&image).unwrap();
    assert_eq!(bytes, assemble_to_bytes(program_src).unwrap());
    assert_eq!(fs::read(&round).unwrap(), bytes);
    assert_eq!(
        fs::read_to_string(&dis_short).unwrap(),
        fs::read_to_string(&dis_long).unwrap()
    );
}

#[test]
fn tasm_binary_reports_help_usage_and_error_statuses() {
    for flag in ["--help", "-h"] {
        let out = tasm_ok(&[flag.as_ref()]);
        assert!(out.contains("tasm <input.tasm> -o <output.tef>"));
        assert!(out.contains("tasm --disassemble <input.tef> -o <output.tasm>"));
    }

    for args in [
        &[][..],
        &["only_input.tasm"],
        &["-d", "only_input.tef"],
        &["-o", "out.tef"],
        &["--bogus", "in.tasm", "-o", "out.tef"],
    ] {
        let os_args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
        let output = tasm_cmd(&os_args);
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("Usage:"));
    }

    let dir = TempDir::new();
    let bad_tasm = dir.0.join("bad.tasm");
    let bad_tef = dir.0.join("bad.tef");
    let out_file = dir.0.join("never_created.out");
    let missing = dir.0.join("missing.tasm");

    let res = tasm_cmd(&[missing.as_os_str(), "-o".as_ref(), out_file.as_os_str()]);
    assert_eq!(res.status.code(), Some(1));
    assert!(!out_file.exists());

    fs::write(&bad_tasm, ".entry UNKNOWN").unwrap();
    let res = tasm_cmd(&[bad_tasm.as_os_str(), "-o".as_ref(), out_file.as_os_str()]);
    assert_eq!(res.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&res.stderr).contains("line 1"));
    assert!(!out_file.exists());

    fs::write(&bad_tef, [121, 121]).unwrap();
    let res = tasm_cmd(&[
        "-d".as_ref(),
        bad_tef.as_os_str(),
        "-o".as_ref(),
        out_file.as_os_str(),
    ]);
    assert_eq!(res.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&res.stderr).contains("truncated TEF"));
    assert!(!out_file.exists());
}
