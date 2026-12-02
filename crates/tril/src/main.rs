//! `talc` — CLI compiler driver for the Tril programming language.

use std::collections::HashSet;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process;

use tril::{CompileKind, PackageGraph, build_simple_package_graph};

const VERSION: &str = concat!("talc ", env!("CARGO_PKG_VERSION"), "\n");

#[derive(Clone, Copy, Eq, PartialEq)]
enum EmitKind {
    Tef,
    Mir,
    Tasm,
}

fn usage() -> &'static str {
    "usage:\n  talc build <input.tril> -o <output.tef> [--kind bin|lib] [--lib <name>=<dir>]... [--emit=tef|mir|tasm] [--emit-map <output.map>]\n  talc check <input.tril> [--kind bin|lib] [--lib <name>=<dir>]... [--emit=mir]\n  talc --help | -h\n  talc --version | -V"
}

fn looks_like_option(arg: &OsString) -> bool {
    arg.as_encoded_bytes().starts_with(b"-")
}

fn is_valid_pkg_alias(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first == '_' || first.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

fn parse_lib_spec(raw: &OsString, seen: &mut HashSet<String>) -> Result<(String, PathBuf), String> {
    let text = raw
        .to_str()
        .ok_or_else(|| "--lib specification must be valid UTF-8".to_string())?;
    let Some((name, dir)) = text.split_once('=') else {
        return Err(format!(
            "invalid --lib argument '{text}', expected <name>=<dir>"
        ));
    };
    if !is_valid_pkg_alias(name) {
        return Err(format!("invalid library alias '{name}' in --lib"));
    }
    if name == "std" {
        return Err("cannot bind library alias 'std' (reserved standard library)".into());
    }
    if dir.is_empty() {
        return Err(format!("missing directory path for --lib '{name}'"));
    }
    if !seen.insert(name.to_string()) {
        return Err(format!("duplicate library alias '{name}'"));
    }
    Ok((name.to_string(), PathBuf::from(dir)))
}

fn parse_kind(raw: &str) -> Result<CompileKind, String> {
    match raw {
        "bin" => Ok(CompileKind::Bin),
        "lib" => Ok(CompileKind::Lib),
        other => Err(format!("unknown --kind '{other}', expected 'bin' or 'lib'")),
    }
}

fn package_graph_for_file(entry: &Path, libs: &[(String, PathBuf)]) -> PackageGraph {
    let root_dir = entry
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    build_simple_package_graph(root_dir, libs)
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
            let mut kind = CompileKind::Bin;
            let mut libs = Vec::new();
            let mut seen_libs = HashSet::new();
            while let Some(arg) = it.next() {
                if arg == "--help" || arg == "-h" {
                    return i32::from(writeln!(out, "{}", usage()).is_err());
                } else if arg == "--version" || arg == "-V" {
                    return i32::from(out.write_all(VERSION.as_bytes()).is_err());
                } else if arg == "--emit=mir" {
                    emit = EmitKind::Mir;
                } else if arg == "--kind" {
                    let Some(val) = it.next().and_then(|s| s.into_string().ok()) else {
                        let _ = writeln!(err, "talc check: --kind requires <bin|lib>");
                        return 2;
                    };
                    match parse_kind(&val) {
                        Ok(k) => kind = k,
                        Err(msg) => {
                            let _ = writeln!(err, "talc check: {msg}\n{}", usage());
                            return 2;
                        }
                    }
                } else if let Some(val) = arg.to_str().and_then(|s| s.strip_prefix("--kind=")) {
                    match parse_kind(val) {
                        Ok(k) => kind = k,
                        Err(msg) => {
                            let _ = writeln!(err, "talc check: {msg}\n{}", usage());
                            return 2;
                        }
                    }
                } else if arg == "--lib" {
                    let Some(spec) = it.next() else {
                        let _ = writeln!(err, "talc check: --lib requires <name>=<dir>");
                        return 2;
                    };
                    match parse_lib_spec(&spec, &mut seen_libs) {
                        Ok(parsed) => libs.push(parsed),
                        Err(msg) => {
                            let _ = writeln!(err, "talc check: {msg}\n{}", usage());
                            return 2;
                        }
                    }
                } else if looks_like_option(&arg) {
                    let _ = writeln!(
                        err,
                        "talc check: unknown option {}\n{}",
                        arg.to_string_lossy(),
                        usage()
                    );
                    return 2;
                } else if input.is_none() {
                    input = Some(arg);
                } else {
                    let _ = writeln!(err, "talc check: unexpected argument\n{}", usage());
                    return 2;
                }
            }
            if kind == CompileKind::Lib && emit == EmitKind::Mir {
                let _ = writeln!(
                    err,
                    "talc check: --emit=mir requires --kind bin\n{}",
                    usage()
                );
                return 2;
            }
            let Some(path) = input else {
                let _ = writeln!(err, "{}", usage());
                return 2;
            };
            let in_file = Path::new(&path);
            let pkg_graph = package_graph_for_file(in_file, &libs);
            match emit {
                EmitKind::Mir => match tril::compile_file_to_mir_with_packages(in_file, &pkg_graph)
                {
                    Ok(mir) => {
                        let _ = write!(out, "{mir}");
                        0
                    }
                    Err(e) => {
                        report_compile_error(in_file, &e, err);
                        1
                    }
                },
                _ => match tril::check_file_with_packages(in_file, &pkg_graph, kind) {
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
            let mut kind = CompileKind::Bin;
            let mut libs = Vec::new();
            let mut seen_libs = HashSet::new();
            while let Some(arg) = it.next() {
                if arg == "--help" || arg == "-h" {
                    return i32::from(writeln!(out, "{}", usage()).is_err());
                } else if arg == "--version" || arg == "-V" {
                    return i32::from(out.write_all(VERSION.as_bytes()).is_err());
                } else if arg == "-o" {
                    if output.is_some() {
                        let _ = writeln!(err, "talc build: -o can only be specified once");
                        return 2;
                    }
                    let Some(p) = it.next().filter(|p| !looks_like_option(p)) else {
                        let _ = writeln!(err, "talc build: missing path after -o");
                        return 2;
                    };
                    output = Some(p);
                } else if arg == "--emit-map" {
                    if emit_map.is_some() {
                        let _ = writeln!(err, "talc build: --emit-map can only be specified once");
                        return 2;
                    }
                    let Some(p) = it.next().filter(|p| !looks_like_option(p)) else {
                        let _ = writeln!(err, "talc build: missing path after --emit-map");
                        return 2;
                    };
                    emit_map = Some(p);
                } else if arg == "--kind" {
                    let Some(val) = it.next().and_then(|s| s.into_string().ok()) else {
                        let _ = writeln!(err, "talc build: --kind requires <bin|lib>");
                        return 2;
                    };
                    match parse_kind(&val) {
                        Ok(k) => kind = k,
                        Err(msg) => {
                            let _ = writeln!(err, "talc build: {msg}\n{}", usage());
                            return 2;
                        }
                    }
                } else if let Some(val) = arg.to_str().and_then(|s| s.strip_prefix("--kind=")) {
                    match parse_kind(val) {
                        Ok(k) => kind = k,
                        Err(msg) => {
                            let _ = writeln!(err, "talc build: {msg}\n{}", usage());
                            return 2;
                        }
                    }
                } else if arg == "--lib" {
                    let Some(spec) = it.next() else {
                        let _ = writeln!(err, "talc build: --lib requires <name>=<dir>");
                        return 2;
                    };
                    match parse_lib_spec(&spec, &mut seen_libs) {
                        Ok(parsed) => libs.push(parsed),
                        Err(msg) => {
                            let _ = writeln!(err, "talc build: {msg}\n{}", usage());
                            return 2;
                        }
                    }
                } else if arg == "--emit=mir" {
                    emit = EmitKind::Mir;
                } else if arg == "--emit=tasm" {
                    emit = EmitKind::Tasm;
                } else if arg == "--emit=tef" {
                    emit = EmitKind::Tef;
                } else if looks_like_option(&arg) {
                    let _ = writeln!(
                        err,
                        "talc build: unknown option {}\n{}",
                        arg.to_string_lossy(),
                        usage()
                    );
                    return 2;
                } else if input.is_none() {
                    input = Some(arg);
                } else {
                    let _ = writeln!(err, "talc build: unexpected argument\n{}", usage());
                    return 2;
                }
            }
            if kind == CompileKind::Lib {
                let _ = writeln!(
                    err,
                    "talc build: precompiled .tlib output via --kind lib is reserved for Phase 2 (see docs/BTVM-Library-Specification.md §3); use `talc check --kind lib` for source libraries"
                );
                return 2;
            }
            if emit != EmitKind::Tef && emit_map.is_some() {
                let _ = writeln!(
                    err,
                    "talc build: --emit-map requires --emit=tef\n{}",
                    usage()
                );
                return 2;
            }
            let Some(in_path) = input else {
                let _ = writeln!(err, "{}", usage());
                return 2;
            };
            let in_file = Path::new(&in_path);
            let pkg_graph = package_graph_for_file(in_file, &libs);
            match emit {
                EmitKind::Mir => match tril::compile_file_to_mir_with_packages(in_file, &pkg_graph)
                {
                    Ok(mir) => write_or_stdout(output, format!("{mir}").as_bytes(), out, err),
                    Err(e) => {
                        report_compile_error(in_file, &e, err);
                        1
                    }
                },
                EmitKind::Tasm => {
                    match tril::compile_file_to_tasm_with_packages(in_file, &pkg_graph) {
                        Ok(tasm) => write_or_stdout(output, tasm.as_bytes(), out, err),
                        Err(e) => {
                            report_compile_error(in_file, &e, err);
                            1
                        }
                    }
                }
                EmitKind::Tef => {
                    let Some(out_path) = output else {
                        let _ = writeln!(err, "talc build: missing -o <output.tef>");
                        return 2;
                    };
                    if let Some(map_path) = emit_map {
                        match tril::compile_file_to_tef_bytes_with_map_and_packages(
                            in_file, &pkg_graph,
                        ) {
                            Ok((bytes, map)) => {
                                if let Err(e) = fs::write(&out_path, bytes) {
                                    let _ = writeln!(
                                        err,
                                        "talc: failed to write '{}': {e}",
                                        out_path.to_string_lossy()
                                    );
                                    return 1;
                                }
                                if let Err(e) = fs::write(&map_path, map) {
                                    let _ = writeln!(
                                        err,
                                        "talc: failed to write '{}': {e}",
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
                        match tril::compile_file_to_tef_bytes_with_packages(in_file, &pkg_graph) {
                            Ok(bytes) => match fs::write(&out_path, bytes) {
                                Ok(()) => 0,
                                Err(e) => {
                                    let _ = writeln!(
                                        err,
                                        "talc: failed to write '{}': {e}",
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
                let _ = writeln!(err, "talc: failed to write '{}': {e}", p.to_string_lossy());
                1
            }
        }
    } else if let Err(e) = out.write_all(bytes) {
        let _ = writeln!(err, "talc: write error: {e}");
        1
    } else {
        0
    }
}

fn main() {
    let builder = std::thread::Builder::new()
        .name("talc".into())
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
                text.contains("--emit-map") && text.contains("--kind") && text.contains("--lib"),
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
}
