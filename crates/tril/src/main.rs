//! `talc` — CLI compiler driver for the Tril programming language.

use std::collections::HashSet;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;

use btvm::pkg_meta::{ContentHash, PackageMeta, SemVer, VersionReq};
use tril::{
    CompileKind, DynaDepSpec, DynaImage, PackageGraph, TlibDepSpec,
    build_simple_package_graph_with_deps,
};

const VERSION: &str = concat!("talc ", env!("CARGO_PKG_VERSION"), "\n");

#[derive(Clone, Copy, Eq, PartialEq)]
enum EmitKind {
    Tef,
    Mir,
    Tasm,
}

fn usage() -> &'static str {
    "usage:\n  talc build <input.tril> -o <output.tef|output.tlib|output.dyna> [--kind bin|lib|dyna] [--pkg-name <name>] [--pkg-version <semver>] [--lib <name>=<dir>]... [--tlib <name>=<file.tlib>]... [--dyna <name>=<file.dyna>[:<ver_req>]]... [--std-tlib <file.tlib>] [--emit=tef|mir|tasm] [--emit-map <output.map>]\n  talc check <input.tril> [--kind bin|lib|dyna] [--lib <name>=<dir>]... [--tlib <name>=<file.tlib>]... [--dyna <name>=<file.dyna>[:<ver_req>]]... [--std-tlib <file.tlib>] [--emit=mir]\n  talc precompile-std -o <output.tlib>\n  talc --help | -h\n  talc --version | -V"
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
        "dyna" => Ok(CompileKind::Dyna),
        other => Err(format!(
            "unknown --kind '{other}', expected 'bin', 'lib', or 'dyna'"
        )),
    }
}

fn parse_tlib_spec(raw: &OsString, seen: &mut HashSet<String>) -> Result<TlibDepSpec, String> {
    let text = raw
        .to_str()
        .ok_or_else(|| "--tlib specification must be valid UTF-8".to_string())?;
    let Some((name, file)) = text.split_once('=') else {
        return Err(format!(
            "invalid --tlib argument '{text}', expected <name>=<file.tlib>"
        ));
    };
    if !is_valid_pkg_alias(name) {
        return Err(format!("invalid library alias '{name}' in --tlib"));
    }
    if name == "std" {
        return Err("cannot bind library alias 'std' (reserved standard library)".into());
    }
    if file.is_empty() {
        return Err(format!("missing file path for --tlib '{name}'"));
    }
    if !seen.insert(name.to_string()) {
        return Err(format!("duplicate library alias '{name}'"));
    }
    let bytes = fs::read(file).map_err(|e| format!("failed to read '{file}': {e}"))?;
    let archive = tasm::tlib::TlibArchive::from_bytes(&bytes)
        .map_err(|e| format!("invalid .tlib archive '{file}': {e}"))?;
    Ok(TlibDepSpec {
        name: name.to_string(),
        archive: Arc::new(archive),
    })
}

fn parse_dyna_spec(raw: &OsString, seen: &mut HashSet<String>) -> Result<DynaDepSpec, String> {
    let text = raw
        .to_str()
        .ok_or_else(|| "--dyna specification must be valid UTF-8".to_string())?;
    let Some((name, rhs)) = text.split_once('=') else {
        return Err(format!(
            "invalid --dyna argument '{text}', expected <name>=<file.dyna>[:<ver_req>]"
        ));
    };
    if !is_valid_pkg_alias(name) {
        return Err(format!("invalid library alias '{name}' in --dyna"));
    }
    if name == "std" {
        return Err("cannot bind library alias 'std' (reserved standard library)".into());
    }
    let (file, version_req) = if let Some(pos) = rhs.rfind(".dyna:") {
        let f = &rhs[..pos + 5];
        let req = rhs[pos + 6..].trim();
        if req.is_empty() {
            return Err(format!(
                "empty version requirement after ':' in --dyna '{name}'"
            ));
        }
        VersionReq::parse(req).map_err(|e| format!("invalid --dyna version req '{req}': {e}"))?;
        (f, Some(req.to_string()))
    } else {
        (rhs, None)
    };
    if file.is_empty() {
        return Err(format!("missing file path for --dyna '{name}'"));
    }
    if !seen.insert(name.to_string()) {
        return Err(format!("duplicate library alias '{name}'"));
    }
    let bytes = fs::read(file).map_err(|e| format!("failed to read '{file}': {e}"))?;
    let image =
        DynaImage::from_bytes(&bytes).map_err(|e| format!("invalid .dyna image '{file}': {e}"))?;
    if let Some(req_str) = &version_req {
        let req =
            VersionReq::parse(req_str).map_err(|e| format!("invalid --dyna version req: {e}"))?;
        if !req.matches(&image.meta.version) {
            return Err(format!(
                "--dyna '{name}' version requirement '{req_str}' does not match '{}' v{}",
                image.meta.name, image.meta.version
            ));
        }
    }
    let runtime_name = Path::new(file)
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| format!("invalid .dyna filename '{file}'"))?
        .to_string();
    Ok(DynaDepSpec {
        name: name.to_string(),
        runtime_name,
        version_req,
        image: Arc::new(image),
    })
}

fn load_std_tlib_file(path: &Path) -> Result<Arc<tasm::tlib::TlibArchive>, String> {
    let bytes = fs::read(path).map_err(|e| format!("failed to read '{}': {e}", path.display()))?;
    let archive = tasm::tlib::TlibArchive::from_bytes(&bytes)
        .map_err(|e| format!("invalid .tlib archive '{}': {e}", path.display()))?;
    Ok(Arc::new(archive))
}

fn package_graph_for_file(
    entry: &Path,
    libs: &[(String, PathBuf)],
    tlibs: &[TlibDepSpec],
    dynas: &[DynaDepSpec],
    std_tlib: Option<Arc<tasm::tlib::TlibArchive>>,
) -> PackageGraph {
    let root_dir = entry
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let mut graph = build_simple_package_graph_with_deps(root_dir, libs, tlibs, dynas);
    if let Some(arc) = std_tlib {
        graph = graph.with_std_tlib(arc);
    }
    graph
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
        "precompile-std" => {
            let mut output: Option<OsString> = None;
            while let Some(arg) = it.next() {
                if arg == "--help" || arg == "-h" {
                    return i32::from(writeln!(out, "{}", usage()).is_err());
                } else if arg == "-o" {
                    let Some(p) = it.next().filter(|p| !looks_like_option(p)) else {
                        let _ = writeln!(err, "talc precompile-std: missing path after -o");
                        return 2;
                    };
                    output = Some(p);
                } else {
                    let _ = writeln!(
                        err,
                        "talc precompile-std: unexpected argument '{}'\n{}",
                        arg.to_string_lossy(),
                        usage()
                    );
                    return 2;
                }
            }
            let Some(out_path) = output else {
                let _ = writeln!(err, "talc precompile-std: missing -o <output.tlib>");
                return 2;
            };
            let archive = match tril::stdlib::build_std_tlib() {
                Ok(a) => a,
                Err(e) => {
                    let _ = writeln!(err, "{}", e.render());
                    return 1;
                }
            };
            match archive.to_bytes().map_err(|e| e.to_string()).and_then(|b| {
                fs::write(&out_path, b)
                    .map_err(|e| format!("failed to write '{}': {e}", out_path.to_string_lossy()))
            }) {
                Ok(()) => 0,
                Err(msg) => {
                    let _ = writeln!(err, "talc precompile-std: {msg}");
                    1
                }
            }
        }
        "check" => {
            let mut input: Option<OsString> = None;
            let mut emit = EmitKind::Tef;
            let mut kind = CompileKind::Bin;
            let mut pkg_name_opt: Option<String> = None;
            let mut pkg_version_opt: Option<SemVer> = None;
            let mut libs = Vec::new();
            let mut tlibs = Vec::new();
            let mut dynas = Vec::new();
            let mut std_tlib_path: Option<PathBuf> = None;
            let mut seen_libs = HashSet::new();
            while let Some(arg) = it.next() {
                if arg == "--help" || arg == "-h" {
                    return i32::from(writeln!(out, "{}", usage()).is_err());
                } else if arg == "--version" || arg == "-V" {
                    return i32::from(out.write_all(VERSION.as_bytes()).is_err());
                } else if arg == "--pkg-name" {
                    let Some(val) = it.next().and_then(|s| s.into_string().ok()) else {
                        let _ = writeln!(err, "talc build: --pkg-name requires <name>");
                        return 2;
                    };
                    let tmp_meta = PackageMeta::new(&val, SemVer::ZERO_ONE_ZERO, ContentHash::ZERO);
                    if let Err(msg) = tmp_meta.validate() {
                        let _ = writeln!(err, "talc build: {msg}");
                        return 2;
                    }
                    pkg_name_opt = Some(val);
                } else if arg == "--pkg-version" {
                    let Some(val) = it.next().and_then(|s| s.into_string().ok()) else {
                        let _ = writeln!(
                            err,
                            "talc build: --pkg-version requires <MAJOR.MINOR.PATCH>"
                        );
                        return 2;
                    };
                    match SemVer::parse(&val) {
                        Ok(v) => pkg_version_opt = Some(v),
                        Err(msg) => {
                            let _ = writeln!(err, "talc build: {msg}");
                            return 2;
                        }
                    }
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
                } else if arg == "--tlib" {
                    let Some(spec) = it.next() else {
                        let _ = writeln!(err, "talc check: --tlib requires <name>=<file.tlib>");
                        return 2;
                    };
                    match parse_tlib_spec(&spec, &mut seen_libs) {
                        Ok(parsed) => tlibs.push(parsed),
                        Err(msg) => {
                            let _ = writeln!(err, "talc check: {msg}\n{}", usage());
                            return 2;
                        }
                    }
                } else if arg == "--dyna" {
                    let Some(spec) = it.next() else {
                        let _ = writeln!(err, "talc check: --dyna requires <name>=<file.dyna>");
                        return 2;
                    };
                    match parse_dyna_spec(&spec, &mut seen_libs) {
                        Ok(parsed) => dynas.push(parsed),
                        Err(msg) => {
                            let _ = writeln!(err, "talc check: {msg}\n{}", usage());
                            return 2;
                        }
                    }
                } else if arg == "--std-tlib" {
                    let Some(p) = it.next().filter(|p| !looks_like_option(p)) else {
                        let _ = writeln!(err, "talc check: --std-tlib requires <file.tlib>");
                        return 2;
                    };
                    std_tlib_path = Some(PathBuf::from(p));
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
            let _ = (&pkg_name_opt, &pkg_version_opt);
            if kind != CompileKind::Bin && emit == EmitKind::Mir {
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
            let std_tlib = match std_tlib_path.as_deref().map(load_std_tlib_file).transpose() {
                Ok(v) => v,
                Err(msg) => {
                    let _ = writeln!(err, "talc check: {msg}");
                    return 1;
                }
            };
            let pkg_graph = package_graph_for_file(in_file, &libs, &tlibs, &dynas, std_tlib);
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
            let mut pkg_name_opt: Option<String> = None;
            let mut pkg_version_opt: Option<SemVer> = None;
            let mut libs = Vec::new();
            let mut tlibs = Vec::new();
            let mut dynas = Vec::new();
            let mut std_tlib_path: Option<PathBuf> = None;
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
                } else if arg == "--tlib" {
                    let Some(spec) = it.next() else {
                        let _ = writeln!(err, "talc build: --tlib requires <name>=<file.tlib>");
                        return 2;
                    };
                    match parse_tlib_spec(&spec, &mut seen_libs) {
                        Ok(parsed) => tlibs.push(parsed),
                        Err(msg) => {
                            let _ = writeln!(err, "talc build: {msg}\n{}", usage());
                            return 2;
                        }
                    }
                } else if arg == "--dyna" {
                    let Some(spec) = it.next() else {
                        let _ = writeln!(err, "talc build: --dyna requires <name>=<file.dyna>");
                        return 2;
                    };
                    match parse_dyna_spec(&spec, &mut seen_libs) {
                        Ok(parsed) => dynas.push(parsed),
                        Err(msg) => {
                            let _ = writeln!(err, "talc build: {msg}\n{}", usage());
                            return 2;
                        }
                    }
                } else if arg == "--std-tlib" {
                    let Some(p) = it.next().filter(|p| !looks_like_option(p)) else {
                        let _ = writeln!(err, "talc build: --std-tlib requires <file.tlib>");
                        return 2;
                    };
                    std_tlib_path = Some(PathBuf::from(p));
                } else if arg == "--pkg-name" {
                    let Some(val) = it.next().and_then(|s| s.into_string().ok()) else {
                        let _ = writeln!(err, "talc build: --pkg-name requires <name>");
                        return 2;
                    };
                    let tmp_meta = PackageMeta::new(&val, SemVer::ZERO_ONE_ZERO, ContentHash::ZERO);
                    if let Err(msg) = tmp_meta.validate() {
                        let _ = writeln!(err, "talc build: {msg}");
                        return 2;
                    }
                    pkg_name_opt = Some(val);
                } else if arg == "--pkg-version" {
                    let Some(val) = it.next().and_then(|s| s.into_string().ok()) else {
                        let _ = writeln!(
                            err,
                            "talc build: --pkg-version requires <MAJOR.MINOR.PATCH>"
                        );
                        return 2;
                    };
                    match SemVer::parse(&val) {
                        Ok(v) => pkg_version_opt = Some(v),
                        Err(msg) => {
                            let _ = writeln!(err, "talc build: {msg}");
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
            let std_tlib = match std_tlib_path.as_deref().map(load_std_tlib_file).transpose() {
                Ok(v) => v,
                Err(msg) => {
                    let _ = writeln!(err, "talc build: {msg}");
                    return 1;
                }
            };
            let pkg_graph = package_graph_for_file(in_file, &libs, &tlibs, &dynas, std_tlib);
            if kind == CompileKind::Lib || kind == CompileKind::Dyna {
                if emit != EmitKind::Tef {
                    let _ = writeln!(
                        err,
                        "talc build: --kind lib/dyna produces binary archives and cannot be combined with --emit=mir or --emit=tasm"
                    );
                    return 2;
                }
                let Some(out_path) = output else {
                    let msg = if kind == CompileKind::Lib {
                        "talc build: missing -o <output.tlib>"
                    } else {
                        "talc build: missing -o <output.dyna>"
                    };
                    let _ = writeln!(err, "{msg}");
                    return 2;
                };
                let default_name = Path::new(&out_path)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .or_else(|| in_file.file_stem().and_then(|s| s.to_str()))
                    .unwrap_or("lib");
                let pkg_name = pkg_name_opt.as_deref().unwrap_or(default_name);
                let meta = PackageMeta::new(
                    pkg_name,
                    pkg_version_opt.unwrap_or(SemVer::ZERO_ONE_ZERO),
                    ContentHash::ZERO,
                );
                let res = if kind == CompileKind::Lib {
                    tril::compile_file_to_tlib_bytes_with_meta_and_packages(
                        in_file, meta, &pkg_graph,
                    )
                } else {
                    tril::compile_file_to_dyna_bytes_with_meta_and_packages(
                        in_file, meta, &pkg_graph,
                    )
                };
                return match res {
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
                };
            }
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
                    let bin_meta = if pkg_name_opt.is_some() || pkg_version_opt.is_some() {
                        let default_name = Path::new(&out_path)
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .or_else(|| in_file.file_stem().and_then(|s| s.to_str()))
                            .unwrap_or("app");
                        Some(PackageMeta::new(
                            pkg_name_opt.as_deref().unwrap_or(default_name),
                            pkg_version_opt.unwrap_or(SemVer::ZERO_ONE_ZERO),
                            ContentHash::ZERO,
                        ))
                    } else {
                        None
                    };
                    if let Some(map_path) = emit_map {
                        match tril::compile_file_to_tef_bytes_with_map_meta_and_packages(
                            in_file, bin_meta, &pkg_graph,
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
                        match tril::compile_file_to_tef_bytes_with_meta_and_packages(
                            in_file, bin_meta, &pkg_graph,
                        ) {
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
mod talc_tests;
