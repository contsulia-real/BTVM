//! `tric` — CLI compiler driver for the Tril programming language.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::Path;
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
            let in_file = Path::new(&path);
            match emit {
                EmitKind::Mir => match tril::compile_file_to_mir(in_file) {
                    Ok(mir) => {
                        let _ = write!(out, "{mir}");
                        0
                    }
                    Err(e) => {
                        report_compile_error(in_file, &e, err);
                        1
                    }
                },
                _ => match tril::check_file(in_file) {
                    Ok(_) => 0,
                    Err(e) => {
                        report_compile_error(in_file, &e, err);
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
            let in_file = Path::new(&in_path);
            match emit {
                EmitKind::Mir => match tril::compile_file_to_mir(in_file) {
                    Ok(mir) => write_or_stdout(output, format!("{mir}").as_bytes(), out, err),
                    Err(e) => {
                        report_compile_error(in_file, &e, err);
                        1
                    }
                },
                EmitKind::Tasm => match tril::compile_file_to_tasm(in_file) {
                    Ok(tasm) => write_or_stdout(output, tasm.as_bytes(), out, err),
                    Err(e) => {
                        report_compile_error(in_file, &e, err);
                        1
                    }
                },
                EmitKind::Tef => {
                    let Some(out_path) = output else {
                        let _ = writeln!(err, "tric build: missing -o <output.tef>");
                        return 2;
                    };
                    match tril::compile_file_to_tef_bytes(in_file) {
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
                            report_compile_error(in_file, &e, err);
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

fn report_compile_error(in_file: &Path, e: &tril::diag::CompileError, err: &mut dyn Write) {
    if e.file().is_some()
        && e.source().is_some()
        && e.related_errors()
            .iter()
            .all(|r| r.file().is_some() && r.source().is_some())
    {
        let _ = writeln!(err, "{}", e.render());
        return;
    }
    let src = fs::read_to_string(in_file).ok();
    let rendered = e.render_with_fallback(&in_file.display().to_string(), src.as_deref());
    let _ = writeln!(err, "{rendered}");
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
    let builder = std::thread::Builder::new()
        .name("tric".into())
        .stack_size(8 * 1024 * 1024);
    let handle = builder.spawn(|| {
        let mut stdout = std::io::stdout();
        let mut stderr = std::io::stderr();
        run_args(env::args_os().skip(1), &mut stdout, &mut stderr)
    });
    let code = match handle {
        Ok(h) => match h.join() {
            Ok(code) => code,
            Err(_) => process::exit(101),
        },
        Err(_) => {
            let mut stdout = std::io::stdout();
            let mut stderr = std::io::stderr();
            run_args(env::args_os().skip(1), &mut stdout, &mut stderr)
        }
    };
    process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn tric_check_emits_source_annotated_diagnostics() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("tric-diag-{}-{stamp}.tril", process::id()));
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
}
