//! `tric` — CLI compiler driver for the Tril programming language.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process;

const VERSION: &str = concat!("tric ", env!("CARGO_PKG_VERSION"), "\n");

#[derive(Clone, Copy, Eq, PartialEq)]
enum EmitKind {
    Tef,
    Mir,
    Tasm,
}

fn usage() -> &'static str {
    "usage:\n  tric build <input.tril> -o <output.tef> [--emit=tef|mir|tasm] [--emit-map <output.map>]\n  tric check <input.tril> [--emit=mir]\n  tric --help | -h\n  tric --version | -V"
}

fn looks_like_option(arg: &OsString) -> bool {
    arg.as_encoded_bytes().starts_with(b"-")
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
        "--help" | "-h" => i32::from(writeln!(out, "{}", usage()).is_err()),
        "--version" | "-V" => i32::from(out.write_all(VERSION.as_bytes()).is_err()),
        "check" => {
            let mut input: Option<OsString> = None;
            let mut emit = EmitKind::Tef;
            for arg in it {
                if arg == "--help" || arg == "-h" {
                    return i32::from(writeln!(out, "{}", usage()).is_err());
                } else if arg == "--version" || arg == "-V" {
                    return i32::from(out.write_all(VERSION.as_bytes()).is_err());
                } else if arg == "--emit=mir" {
                    emit = EmitKind::Mir;
                } else if looks_like_option(&arg) {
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
            let mut emit_map: Option<OsString> = None;
            let mut emit = EmitKind::Tef;
            while let Some(arg) = it.next() {
                if arg == "--help" || arg == "-h" {
                    return i32::from(writeln!(out, "{}", usage()).is_err());
                } else if arg == "--version" || arg == "-V" {
                    return i32::from(out.write_all(VERSION.as_bytes()).is_err());
                } else if arg == "-o" {
                    if output.is_some() {
                        let _ = writeln!(err, "tric build: -o can only be specified once");
                        return 2;
                    }
                    let Some(p) = it.next().filter(|p| !looks_like_option(p)) else {
                        let _ = writeln!(err, "tric build: missing path after -o");
                        return 2;
                    };
                    output = Some(p);
                } else if arg == "--emit-map" {
                    if emit_map.is_some() {
                        let _ = writeln!(err, "tric build: --emit-map can only be specified once");
                        return 2;
                    }
                    let Some(p) = it.next().filter(|p| !looks_like_option(p)) else {
                        let _ = writeln!(err, "tric build: missing path after --emit-map");
                        return 2;
                    };
                    emit_map = Some(p);
                } else if arg == "--emit=mir" {
                    emit = EmitKind::Mir;
                } else if arg == "--emit=tasm" {
                    emit = EmitKind::Tasm;
                } else if arg == "--emit=tef" {
                    emit = EmitKind::Tef;
                } else if looks_like_option(&arg) {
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
            if emit != EmitKind::Tef && emit_map.is_some() {
                let _ = writeln!(
                    err,
                    "tric build: --emit-map requires --emit=tef\n{}",
                    usage()
                );
                return 2;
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
                    if let Some(map_path) = emit_map {
                        match tril::compile_file_to_tef_bytes_with_map(in_file) {
                            Ok((bytes, map)) => {
                                if let Err(e) = fs::write(&out_path, bytes) {
                                    let _ = writeln!(
                                        err,
                                        "tric: failed to write '{}': {e}",
                                        out_path.to_string_lossy()
                                    );
                                    return 1;
                                }
                                if let Err(e) = fs::write(&map_path, map) {
                                    let _ = writeln!(
                                        err,
                                        "tric: failed to write '{}': {e}",
                                        map_path.to_string_lossy()
                                    );
                                    return 1;
                                }
                                0
                            }
                            Err(e) => {
                                report_compile_error(in_file, &e, err);
                                1
                            }
                        }
                    } else {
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

    #[test]
    fn tric_help_version_and_emit_map_work() {
        for flag in ["--help", "-h"] {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run_args([OsString::from(flag)], &mut out, &mut err);
            assert_eq!(code, 0);
            assert!(err.is_empty());
            let text = String::from_utf8(out).unwrap();
            assert!(text.contains("--emit-map"), "{text}");
        }
        for flag in ["--version", "-V"] {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run_args([OsString::from(flag)], &mut out, &mut err);
            assert_eq!(code, 0);
            assert!(err.is_empty());
            assert_eq!(
                String::from_utf8(out).unwrap(),
                format!("tric {}\n", env!("CARGO_PKG_VERSION"))
            );
        }

        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("tric-map-{}-{stamp}", process::id()));
        fs::create_dir(&dir).unwrap();
        let src = dir.join("app.tril");
        let tef = dir.join("app.tef");
        let map = dir.join("app.map");
        fs::write(
            &src,
            "use std.io.println;\nfunc main() -> i27 {\n    println(\"ok\");\n    return 0;\n}\n",
        )
        .unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_args(
            [
                OsString::from("build"),
                src.as_os_str().to_os_string(),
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
        assert!(String::from_utf8(err2)
            .unwrap()
            .contains("--emit-map requires --emit=tef"));
    }
}
