//! `tric` — CLI compiler driver for the Tril programming language.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::process;

#[derive(Clone, Copy, Eq, PartialEq)]
enum EmitKind {
    Tef,
    Mir,
    Tasm,
}

fn usage() -> &'static str {
    "usage:\n  tric build <input.tril> -o <output.tef> [--emit=tef|mir|tasm]\n  tric check <input.tril> [--emit=mir]"
}

pub fn run_args<I>(args: I, out: &mut dyn Write, err: &mut dyn Write) -> i32
where
    I: IntoIterator<Item = OsString>,
{
    let mut it = args.into_iter();
    let Some(cmd) = it.next().and_then(|s| s.into_string().ok()) else {
        let _ = writeln!(err, "{}", usage());
        return 2;
    };

    match cmd.as_str() {
        "check" => {
            let mut input: Option<OsString> = None;
            let mut emit = EmitKind::Tef;
            for arg in it {
                if arg == "--emit=mir" {
                    emit = EmitKind::Mir;
                } else if arg.to_string_lossy().starts_with('-') {
                    let _ = writeln!(
                        err,
                        "tric check: unknown option {}\n{}",
                        arg.to_string_lossy(),
                        usage()
                    );
                    return 2;
                } else if input.is_none() {
                    input = Some(arg);
                } else {
                    let _ = writeln!(err, "tric check: unexpected argument\n{}", usage());
                    return 2;
                }
            }
            let Some(path) = input else {
                let _ = writeln!(err, "{}", usage());
                return 2;
            };
            let Ok(src) = fs::read_to_string(&path) else {
                let _ = writeln!(err, "tric: failed to read '{}'", path.to_string_lossy());
                return 1;
            };
            match emit {
                EmitKind::Mir => match tril::compile_to_mir(&src) {
                    Ok(mir) => {
                        let _ = write!(out, "{mir}");
                        0
                    }
                    Err(e) => {
                        let _ = writeln!(err, "compile error: {e}");
                        1
                    }
                },
                _ => match tril::check(&src) {
                    Ok(_) => 0,
                    Err(e) => {
                        let _ = writeln!(err, "compile error: {e}");
                        1
                    }
                },
            }
        }
        "build" => {
            let mut input: Option<OsString> = None;
            let mut output: Option<OsString> = None;
            let mut emit = EmitKind::Tef;
            while let Some(arg) = it.next() {
                if arg == "-o" {
                    let Some(p) = it.next() else {
                        let _ = writeln!(err, "tric build: missing path after -o");
                        return 2;
                    };
                    output = Some(p);
                } else if arg == "--emit=mir" {
                    emit = EmitKind::Mir;
                } else if arg == "--emit=tasm" {
                    emit = EmitKind::Tasm;
                } else if arg == "--emit=tef" {
                    emit = EmitKind::Tef;
                } else if arg.to_string_lossy().starts_with('-') {
                    let _ = writeln!(
                        err,
                        "tric build: unknown option {}\n{}",
                        arg.to_string_lossy(),
                        usage()
                    );
                    return 2;
                } else if input.is_none() {
                    input = Some(arg);
                } else {
                    let _ = writeln!(err, "tric build: unexpected argument\n{}", usage());
                    return 2;
                }
            }
            let Some(in_path) = input else {
                let _ = writeln!(err, "{}", usage());
                return 2;
            };
            let Ok(src) = fs::read_to_string(&in_path) else {
                let _ = writeln!(err, "tric: failed to read '{}'", in_path.to_string_lossy());
                return 1;
            };
            match emit {
                EmitKind::Mir => match tril::compile_to_mir(&src) {
                    Ok(mir) => write_or_stdout(output, format!("{mir}").as_bytes(), out, err),
                    Err(e) => {
                        let _ = writeln!(err, "compile error: {e}");
                        1
                    }
                },
                EmitKind::Tasm => match tril::compile_to_tasm(&src) {
                    Ok(tasm) => write_or_stdout(output, tasm.as_bytes(), out, err),
                    Err(e) => {
                        let _ = writeln!(err, "compile error: {e}");
                        1
                    }
                },
                EmitKind::Tef => {
                    let Some(out_path) = output else {
                        let _ = writeln!(err, "tric build: missing -o <output.tef>");
                        return 2;
                    };
                    match tril::compile_to_tef_bytes(&src) {
                        Ok(bytes) => match fs::write(&out_path, bytes) {
                            Ok(()) => 0,
                            Err(e) => {
                                let _ = writeln!(
                                    err,
                                    "tric: failed to write '{}': {e}",
                                    out_path.to_string_lossy()
                                );
                                1
                            }
                        },
                        Err(e) => {
                            let _ = writeln!(err, "compile error: {e}");
                            1
                        }
                    }
                }
            }
        }
        _ => {
            let _ = writeln!(err, "{}", usage());
            2
        }
    }
}

fn write_or_stdout(
    output: Option<OsString>,
    bytes: &[u8],
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    if let Some(p) = output {
        match fs::write(&p, bytes) {
            Ok(()) => 0,
            Err(e) => {
                let _ = writeln!(err, "tric: failed to write '{}': {e}", p.to_string_lossy());
                1
            }
        }
    } else if let Err(e) = out.write_all(bytes) {
        let _ = writeln!(err, "tric: write error: {e}");
        1
    } else {
        0
    }
}

fn main() {
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    let code = run_args(env::args_os().skip(1), &mut stdout, &mut stderr);
    process::exit(code);
}
