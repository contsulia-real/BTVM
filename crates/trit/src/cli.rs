use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::manifest::{discover_manifest, load_project_context};
use crate::pipeline::inspect::{
    cmd_ldd, cmd_store_add, cmd_store_gc, cmd_store_list, cmd_store_path, cmd_store_verify,
};
use crate::pipeline::{
    EmitMode, RunOptions, TargetSelector, build_context, check_context, run_context, test_context,
    update_context,
};
use crate::templates::{create_from_template, list_templates};

const VERSION: &str = concat!("trit ", env!("CARGO_PKG_VERSION"), "\n");

const HELP: &str = "\
Usage:
  trit new <dir> [--template <name> | -t <name>] [--lib | --bin | --dyna] [--name <pkg>]
  trit init [--template <name> | -t <name>] [--lib | --bin | --dyna] [--name <pkg>]
  trit template list
  trit template new <template> <dir> [--name <pkg>]
  trit store path
  trit store list
  trit store add <file.dyna>
  trit store verify
  trit store gc [--manifest-path <path>]... [--lock <trit.lock>]...
  trit ldd <file.tef|file.dyna> [--store <dir>]... [--dyna-dir <dir>]...
  trit update [--manifest-path <path>]
  trit check [--manifest-path <path>] [--lib | --bin | --dyna | --example <name>]
  trit build [--manifest-path <path>] [--lib | --bin | --dyna | --example <name>] [--emit=tef|mir|tasm]
  trit run [--manifest-path <path>] [--example <name>] [--schedule <round-robin|parallel>] [--backend <auto|interp|simd|jit|gpu>] [--no-simd] [--no-jit] [--no-gpu] [--profile] [--trace] [--trace-limit <N>] [--max-steps <N>] [--dir <path>]... [--ro-dir <path>]... [--store <dir>]... [--dyna-dir <path>]... [-- <args>...]
  trit test [<filter>] [--manifest-path <path>] [--schedule <round-robin|parallel>] [--backend <auto|interp|simd|jit|gpu>] [--no-simd] [--no-jit] [--no-gpu] [--max-steps <N>] [--dir <path>]... [--ro-dir <path>]... [--store <dir>]... [--dyna-dir <path>]...
  trit --help | -h
  trit --version | -V
";

fn looks_like_option(arg: &OsStr) -> bool {
    arg.as_encoded_bytes().starts_with(b"-")
}

fn parse_positive_u64(arg: &OsStr, flag: &str) -> Result<u64, String> {
    let text = arg.to_string_lossy();
    let v: u64 = text
        .parse()
        .map_err(|_| format!("{flag} requires a positive integer"))?;
    if v == 0 {
        return Err(format!("{flag} requires a positive integer"));
    }
    Ok(v)
}

fn parse_positive_usize(arg: &OsStr, flag: &str) -> Result<usize, String> {
    let v = parse_positive_u64(arg, flag)?;
    usize::try_from(v).map_err(|_| format!("{flag} value is too large"))
}

fn parse_backend_flag(arg: Option<OsString>) -> Result<String, CliErr> {
    arg.and_then(|s| s.into_string().ok())
        .filter(|s| matches!(s.as_str(), "auto" | "interp" | "simd" | "jit" | "gpu"))
        .ok_or_else(|| usage_err("--backend requires <auto|interp|simd|jit|gpu>"))
}

fn set_target(slot: &mut TargetSelector, next: TargetSelector) -> Result<(), String> {
    if *slot != TargetSelector::Default {
        return Err("conflicting target selectors (--lib / --bin / --dyna / --example)".into());
    }
    *slot = next;
    Ok(())
}

/// Runs the `trit` CLI connected directly to host `stdout`/`stderr`.
pub fn run_cli<I, S>(args: I) -> i32
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut out = io::stdout();
    let mut err = io::stderr();
    run_args(args, &mut out, &mut err, true)
}

/// Runs `trit` with explicit writers (captures child `btvm` output when `live_stdio` is false).
pub fn run_args<I, S>(args: I, out: &mut dyn Write, err: &mut dyn Write, live_stdio: bool) -> i32
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    match dispatch(args, out, err, live_stdio) {
        Ok(code) => code,
        Err((usage_err, msg)) => {
            if msg.is_empty() {
                let _ = err.write_all(HELP.as_bytes());
            } else if usage_err {
                let _ = writeln!(err, "trit: {msg}\n{HELP}");
            } else {
                let _ = writeln!(err, "trit: {msg}");
            }
            if usage_err { 2 } else { 1 }
        }
    }
}

type CliErr = (bool, String);

fn usage_err(msg: impl Into<String>) -> CliErr {
    (true, msg.into())
}

fn runtime_err(msg: impl Into<String>) -> CliErr {
    (false, msg.into())
}

fn dispatch<I, S>(
    args: I,
    out: &mut dyn Write,
    err: &mut dyn Write,
    live_stdio: bool,
) -> Result<i32, CliErr>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut it = args.into_iter().map(|s| s.as_ref().to_owned());
    let Some(cmd) = it.next() else {
        return Err(usage_err(""));
    };
    let rest: Vec<OsString> = it.collect();
    match cmd.to_str() {
        Some("--help" | "-h") => Ok(i32::from(out.write_all(HELP.as_bytes()).is_err())),
        Some("--version" | "-V") => Ok(i32::from(out.write_all(VERSION.as_bytes()).is_err())),
        Some("new") => handle_scaffold(rest, true, out),
        Some("init") => handle_scaffold(rest, false, out),
        Some("template") => handle_template(rest, out),
        Some("store") => handle_store(rest, out),
        Some("ldd") => handle_ldd(rest, out),
        Some("update") => handle_update(rest, out),
        Some("check") => handle_check_or_build(rest, false, out, err),
        Some("build") => handle_check_or_build(rest, true, out, err),
        Some("run") => handle_run(rest, out, err, live_stdio),
        Some("test") => handle_test(rest, out, err),
        _ => Err(usage_err(format!(
            "unknown command '{}'",
            cmd.to_string_lossy()
        ))),
    }
}

fn has_top_flag(args: &[OsString], a: &str, b: &str) -> bool {
    let limit = args.iter().position(|x| x == "--").unwrap_or(args.len());
    args[..limit].iter().any(|x| x == a || x == b)
}

fn handle_scaffold(
    args: Vec<OsString>,
    create_dir: bool,
    out: &mut dyn Write,
) -> Result<i32, CliErr> {
    if has_top_flag(&args, "--help", "-h") {
        return Ok(i32::from(out.write_all(HELP.as_bytes()).is_err()));
    }
    if has_top_flag(&args, "--version", "-V") {
        return Ok(i32::from(out.write_all(VERSION.as_bytes()).is_err()));
    }
    let mut dir: Option<PathBuf> = None;
    let mut kind_tmpl: Option<&'static str> = None;
    let mut explicit_tmpl: Option<String> = None;
    let mut pkg_name: Option<String> = None;
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        let s = arg.to_str();
        if s == Some("--lib") {
            if kind_tmpl.is_some() {
                return Err(usage_err("conflicting --lib / --bin / --dyna flags"));
            }
            kind_tmpl = Some("lib");
        } else if s == Some("--bin") {
            if kind_tmpl.is_some() {
                return Err(usage_err("conflicting --lib / --bin / --dyna flags"));
            }
            kind_tmpl = Some("bin");
        } else if s == Some("--dyna") {
            if kind_tmpl.is_some() {
                return Err(usage_err("conflicting --lib / --bin / --dyna flags"));
            }
            kind_tmpl = Some("dyna");
        } else if s == Some("--template") || s == Some("-t") {
            let val = it
                .next()
                .filter(|p| !looks_like_option(p))
                .ok_or_else(|| usage_err("--template requires a template name"))?;
            let utf8 = val
                .into_string()
                .map_err(|_| usage_err("--template must be valid UTF-8"))?;
            explicit_tmpl = Some(utf8);
        } else if let Some(val) = s.and_then(|v| v.strip_prefix("--template=")) {
            if val.is_empty() {
                return Err(usage_err("--template= requires a template name"));
            }
            explicit_tmpl = Some(val.to_string());
        } else if s == Some("--name") {
            let val = it
                .next()
                .filter(|p| !looks_like_option(p))
                .ok_or_else(|| usage_err("--name requires a package name"))?;
            let utf8 = val
                .into_string()
                .map_err(|_| usage_err("--name must be valid UTF-8"))?;
            pkg_name = Some(utf8);
        } else if looks_like_option(&arg) {
            return Err(usage_err(format!(
                "unknown option '{}'",
                arg.to_string_lossy()
            )));
        } else if create_dir && dir.is_none() {
            dir = Some(PathBuf::from(arg));
        } else {
            return Err(usage_err(format!(
                "unexpected argument '{}'",
                arg.to_string_lossy()
            )));
        }
    }
    if explicit_tmpl.is_some() && kind_tmpl.is_some() {
        return Err(usage_err(
            "cannot combine `--template` with `--lib`, `--bin`, or `--dyna`",
        ));
    }
    let tmpl = explicit_tmpl.as_deref().or(kind_tmpl).unwrap_or("bin");
    let target_dir = if create_dir {
        dir.ok_or_else(|| usage_err("`trit new` requires <dir>"))?
    } else {
        env::current_dir().map_err(|e| runtime_err(format!("cannot read current dir: {e}")))?
    };
    create_from_template(tmpl, &target_dir, pkg_name.as_deref(), create_dir)
        .map_err(runtime_err)?;
    let _ = writeln!(
        out,
        "   Created '{}' project at '{}'",
        tmpl,
        target_dir.display()
    );
    Ok(0)
}

fn handle_template(args: Vec<OsString>, out: &mut dyn Write) -> Result<i32, CliErr> {
    if has_top_flag(&args, "--help", "-h") {
        return Ok(i32::from(out.write_all(HELP.as_bytes()).is_err()));
    }
    let mut it = args.into_iter();
    let Some(sub) = it.next() else {
        return Err(usage_err("`trit template` requires `list` or `new`"));
    };
    match sub.to_str() {
        Some("list") => {
            if let Some(extra) = it.next() {
                return Err(usage_err(format!(
                    "unexpected argument '{}'",
                    extra.to_string_lossy()
                )));
            }
            let _ = writeln!(out, "Available Tril templates:");
            for info in list_templates() {
                let _ = writeln!(out, "  {:<12} {}", info.name, info.description);
            }
            Ok(0)
        }
        Some("new") => {
            let tmpl = it
                .next()
                .filter(|p| !looks_like_option(p))
                .and_then(|s| s.into_string().ok())
                .ok_or_else(|| usage_err("`trit template new` requires <template> <dir>"))?;
            let mut dir: Option<PathBuf> = None;
            let mut pkg_name: Option<String> = None;
            while let Some(arg) = it.next() {
                match arg.to_str() {
                    Some("--name") => {
                        let val = it
                            .next()
                            .filter(|p| !looks_like_option(p))
                            .ok_or_else(|| usage_err("--name requires a package name"))?;
                        pkg_name = Some(
                            val.into_string()
                                .map_err(|_| usage_err("--name must be valid UTF-8"))?,
                        );
                    }
                    _ if looks_like_option(&arg) => {
                        return Err(usage_err(format!(
                            "unknown option '{}'",
                            arg.to_string_lossy()
                        )));
                    }
                    _ if dir.is_none() => dir = Some(PathBuf::from(arg)),
                    _ => {
                        return Err(usage_err(format!(
                            "unexpected argument '{}'",
                            arg.to_string_lossy()
                        )));
                    }
                }
            }
            let target_dir =
                dir.ok_or_else(|| usage_err("`trit template new` requires <template> <dir>"))?;
            create_from_template(&tmpl, &target_dir, pkg_name.as_deref(), true)
                .map_err(runtime_err)?;
            let _ = writeln!(
                out,
                "   Created '{}' project at '{}'",
                tmpl,
                target_dir.display()
            );
            Ok(0)
        }
        _ => Err(usage_err(format!(
            "unknown template subcommand '{}' (expected `list` or `new`)",
            sub.to_string_lossy()
        ))),
    }
}

fn handle_check_or_build(
    args: Vec<OsString>,
    is_build: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32, CliErr> {
    if has_top_flag(&args, "--help", "-h") {
        return Ok(i32::from(out.write_all(HELP.as_bytes()).is_err()));
    }
    if has_top_flag(&args, "--version", "-V") {
        return Ok(i32::from(out.write_all(VERSION.as_bytes()).is_err()));
    }
    let mut manifest_path: Option<PathBuf> = None;
    let mut sel = TargetSelector::Default;
    let mut emit = EmitMode::Tef;
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.to_str() {
            Some("--manifest-path") => {
                let p = it
                    .next()
                    .filter(|p| !looks_like_option(p))
                    .ok_or_else(|| usage_err("--manifest-path requires a path"))?;
                manifest_path = Some(PathBuf::from(p));
            }
            Some("--lib") => set_target(&mut sel, TargetSelector::Lib).map_err(usage_err)?,
            Some("--bin") => set_target(&mut sel, TargetSelector::Bin).map_err(usage_err)?,
            Some("--dyna") => set_target(&mut sel, TargetSelector::Dyna).map_err(usage_err)?,
            Some("--example") => {
                let name = it
                    .next()
                    .filter(|p| !looks_like_option(p))
                    .ok_or_else(|| usage_err("--example requires a name"))?
                    .to_string_lossy()
                    .into_owned();
                set_target(&mut sel, TargetSelector::Example(name)).map_err(usage_err)?;
            }
            Some("--emit=tef") if is_build => emit = EmitMode::Tef,
            Some("--emit=mir") => emit = EmitMode::Mir,
            Some("--emit=tasm") if is_build => emit = EmitMode::Tasm,
            Some("--release") if is_build => {}
            _ if looks_like_option(&arg) => {
                return Err(usage_err(format!(
                    "unknown option '{}'",
                    arg.to_string_lossy()
                )));
            }
            _ => {
                return Err(usage_err(format!(
                    "unexpected argument '{}'",
                    arg.to_string_lossy()
                )));
            }
        }
    }
    let cwd =
        env::current_dir().map_err(|e| runtime_err(format!("cannot read current dir: {e}")))?;
    let manifest = discover_manifest(manifest_path.as_deref(), &cwd).map_err(runtime_err)?;
    let ctx = load_project_context(&manifest).map_err(runtime_err)?;
    if is_build {
        build_context(&ctx, &sel, emit, out).map_err(runtime_err)?;
    } else {
        check_context(&ctx, &sel, out, err).map_err(runtime_err)?;
    }
    Ok(0)
}

fn handle_run(
    args: Vec<OsString>,
    out: &mut dyn Write,
    err: &mut dyn Write,
    live_stdio: bool,
) -> Result<i32, CliErr> {
    if has_top_flag(&args, "--help", "-h") {
        return Ok(i32::from(out.write_all(HELP.as_bytes()).is_err()));
    }
    if has_top_flag(&args, "--version", "-V") {
        return Ok(i32::from(out.write_all(VERSION.as_bytes()).is_err()));
    }
    let mut manifest_path: Option<PathBuf> = None;
    let mut sel = TargetSelector::Default;
    let mut opts = RunOptions::default();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        if arg == "--" {
            for rest in it {
                let utf8 = rest
                    .into_string()
                    .map_err(|_| usage_err("program arguments must be valid UTF-8"))?;
                opts.prog_args.push(utf8);
            }
            break;
        }
        match arg.to_str() {
            Some("--manifest-path") => {
                let p = it
                    .next()
                    .filter(|p| !looks_like_option(p))
                    .ok_or_else(|| usage_err("--manifest-path requires a path"))?;
                manifest_path = Some(PathBuf::from(p));
            }
            Some("--example") => {
                let name = it
                    .next()
                    .filter(|p| !looks_like_option(p))
                    .ok_or_else(|| usage_err("--example requires a name"))?
                    .to_string_lossy()
                    .into_owned();
                set_target(&mut sel, TargetSelector::Example(name)).map_err(usage_err)?;
            }
            Some("--schedule") => {
                let val = it
                    .next()
                    .and_then(|s| s.into_string().ok())
                    .filter(|s| s == "round-robin" || s == "parallel")
                    .ok_or_else(|| usage_err("--schedule requires <round-robin|parallel>"))?;
                opts.schedule = Some(val);
            }
            Some("--backend") => opts.backend = Some(parse_backend_flag(it.next())?),
            Some("--no-simd") => opts.no_simd = true,
            Some("--no-jit") => opts.no_jit = true,
            Some("--no-gpu") => opts.no_gpu = true,
            Some("--profile") => opts.profile = true,
            Some("--trace") => opts.trace = true,
            Some("--trace-limit") => {
                let v = it
                    .next()
                    .ok_or_else(|| usage_err("--trace-limit requires a positive integer"))?;
                opts.trace_limit =
                    Some(parse_positive_usize(&v, "--trace-limit").map_err(usage_err)?);
            }
            Some("--max-steps") => {
                let v = it
                    .next()
                    .ok_or_else(|| usage_err("--max-steps requires a positive integer"))?;
                opts.max_steps = Some(parse_positive_u64(&v, "--max-steps").map_err(usage_err)?);
            }
            Some("--dir") => {
                let p = it
                    .next()
                    .filter(|p| !looks_like_option(p))
                    .ok_or_else(|| usage_err("--dir requires a directory path"))?;
                opts.dirs.push((PathBuf::from(p), false));
            }
            Some("--ro-dir") => {
                let p = it
                    .next()
                    .filter(|p| !looks_like_option(p))
                    .ok_or_else(|| usage_err("--ro-dir requires a directory path"))?;
                opts.dirs.push((PathBuf::from(p), true));
            }
            Some("--dyna-dir") => {
                let p = it
                    .next()
                    .filter(|p| !looks_like_option(p))
                    .ok_or_else(|| usage_err("--dyna-dir requires a directory path"))?;
                opts.dyna_dirs.push(PathBuf::from(p));
            }
            Some("--store") => {
                let p = it
                    .next()
                    .filter(|p| !looks_like_option(p))
                    .ok_or_else(|| usage_err("--store requires a directory path"))?;
                opts.stores.push(PathBuf::from(p));
            }
            Some("--release") => {}
            _ if looks_like_option(&arg) => {
                return Err(usage_err(format!(
                    "unknown option '{}'",
                    arg.to_string_lossy()
                )));
            }
            _ => {
                return Err(usage_err(format!(
                    "unexpected argument '{}'",
                    arg.to_string_lossy()
                )));
            }
        }
    }
    let cwd =
        env::current_dir().map_err(|e| runtime_err(format!("cannot read current dir: {e}")))?;
    let manifest = discover_manifest(manifest_path.as_deref(), &cwd).map_err(runtime_err)?;
    let ctx = load_project_context(&manifest).map_err(runtime_err)?;
    run_context(&ctx, &sel, &opts, out, err, live_stdio).map_err(runtime_err)
}

fn handle_test(
    args: Vec<OsString>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32, CliErr> {
    if has_top_flag(&args, "--help", "-h") {
        return Ok(i32::from(out.write_all(HELP.as_bytes()).is_err()));
    }
    if has_top_flag(&args, "--version", "-V") {
        return Ok(i32::from(out.write_all(VERSION.as_bytes()).is_err()));
    }
    let mut manifest_path: Option<PathBuf> = None;
    let mut filter: Option<String> = None;
    let mut opts = RunOptions::default();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.to_str() {
            Some("--manifest-path") => {
                let p = it
                    .next()
                    .filter(|p| !looks_like_option(p))
                    .ok_or_else(|| usage_err("--manifest-path requires a path"))?;
                manifest_path = Some(PathBuf::from(p));
            }
            Some("--schedule") => {
                let val = it
                    .next()
                    .and_then(|s| s.into_string().ok())
                    .filter(|s| s == "round-robin" || s == "parallel")
                    .ok_or_else(|| usage_err("--schedule requires <round-robin|parallel>"))?;
                opts.schedule = Some(val);
            }
            Some("--backend") => opts.backend = Some(parse_backend_flag(it.next())?),
            Some("--no-simd") => opts.no_simd = true,
            Some("--no-jit") => opts.no_jit = true,
            Some("--no-gpu") => opts.no_gpu = true,
            Some("--max-steps") => {
                let v = it
                    .next()
                    .ok_or_else(|| usage_err("--max-steps requires a positive integer"))?;
                opts.max_steps = Some(parse_positive_u64(&v, "--max-steps").map_err(usage_err)?);
            }
            Some("--dir") => {
                let p = it
                    .next()
                    .filter(|p| !looks_like_option(p))
                    .ok_or_else(|| usage_err("--dir requires a directory path"))?;
                opts.dirs.push((PathBuf::from(p), false));
            }
            Some("--ro-dir") => {
                let p = it
                    .next()
                    .filter(|p| !looks_like_option(p))
                    .ok_or_else(|| usage_err("--ro-dir requires a directory path"))?;
                opts.dirs.push((PathBuf::from(p), true));
            }
            Some("--dyna-dir") => {
                let p = it
                    .next()
                    .filter(|p| !looks_like_option(p))
                    .ok_or_else(|| usage_err("--dyna-dir requires a directory path"))?;
                opts.dyna_dirs.push(PathBuf::from(p));
            }
            Some("--store") => {
                let p = it
                    .next()
                    .filter(|p| !looks_like_option(p))
                    .ok_or_else(|| usage_err("--store requires a directory path"))?;
                opts.stores.push(PathBuf::from(p));
            }
            _ if looks_like_option(&arg) => {
                return Err(usage_err(format!(
                    "unknown option '{}'",
                    arg.to_string_lossy()
                )));
            }
            _ if filter.is_none() => filter = Some(arg.to_string_lossy().into_owned()),
            _ => {
                return Err(usage_err(format!(
                    "unexpected argument '{}'",
                    arg.to_string_lossy()
                )));
            }
        }
    }
    let cwd =
        env::current_dir().map_err(|e| runtime_err(format!("cannot read current dir: {e}")))?;
    let manifest = discover_manifest(manifest_path.as_deref(), &cwd).map_err(runtime_err)?;
    let ctx = load_project_context(&manifest).map_err(runtime_err)?;
    test_context(&ctx, filter.as_deref(), &opts, out, err).map_err(runtime_err)
}

fn handle_update(args: Vec<OsString>, out: &mut dyn Write) -> Result<i32, CliErr> {
    if has_top_flag(&args, "--help", "-h") {
        return Ok(i32::from(out.write_all(HELP.as_bytes()).is_err()));
    }
    if has_top_flag(&args, "--version", "-V") {
        return Ok(i32::from(out.write_all(VERSION.as_bytes()).is_err()));
    }
    let mut manifest_path: Option<PathBuf> = None;
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.to_str() {
            Some("--manifest-path") => {
                let p = it
                    .next()
                    .filter(|p| !looks_like_option(p))
                    .ok_or_else(|| usage_err("--manifest-path requires a path"))?;
                manifest_path = Some(PathBuf::from(p));
            }
            _ if looks_like_option(&arg) => {
                return Err(usage_err(format!(
                    "unknown option '{}'",
                    arg.to_string_lossy()
                )));
            }
            _ => {
                return Err(usage_err(format!(
                    "unexpected argument '{}'",
                    arg.to_string_lossy()
                )));
            }
        }
    }
    let cwd =
        env::current_dir().map_err(|e| runtime_err(format!("cannot read current dir: {e}")))?;
    let manifest = discover_manifest(manifest_path.as_deref(), &cwd).map_err(runtime_err)?;
    let ctx = load_project_context(&manifest).map_err(runtime_err)?;
    update_context(&ctx, out).map_err(runtime_err)?;
    Ok(0)
}

fn handle_store(args: Vec<OsString>, out: &mut dyn Write) -> Result<i32, CliErr> {
    if has_top_flag(&args, "--help", "-h") {
        return Ok(i32::from(out.write_all(HELP.as_bytes()).is_err()));
    }
    let mut it = args.into_iter();
    let Some(sub) = it.next() else {
        return Err(usage_err(
            "store requires a subcommand (path | list | add | verify | gc)",
        ));
    };
    match sub.to_str() {
        Some("path") => {
            if let Some(extra) = it.next() {
                return Err(usage_err(format!(
                    "unexpected argument '{}'",
                    extra.to_string_lossy()
                )));
            }
            cmd_store_path(out).map_err(runtime_err)
        }
        Some("list") => {
            if let Some(extra) = it.next() {
                return Err(usage_err(format!(
                    "unexpected argument '{}'",
                    extra.to_string_lossy()
                )));
            }
            cmd_store_list(out).map_err(runtime_err)
        }
        Some("add") => {
            let Some(file) = it.next().filter(|p| !looks_like_option(p)) else {
                return Err(usage_err("store add requires <file.dyna>"));
            };
            if let Some(extra) = it.next() {
                return Err(usage_err(format!(
                    "unexpected argument '{}'",
                    extra.to_string_lossy()
                )));
            }
            cmd_store_add(Path::new(&file), out).map_err(runtime_err)
        }
        Some("verify") => {
            if let Some(extra) = it.next() {
                return Err(usage_err(format!(
                    "unexpected argument '{}'",
                    extra.to_string_lossy()
                )));
            }
            cmd_store_verify(out).map_err(runtime_err)
        }
        Some("gc") => {
            let mut manifests = Vec::new();
            let mut locks = Vec::new();
            while let Some(arg) = it.next() {
                match arg.to_str() {
                    Some("--manifest-path") => {
                        let p = it
                            .next()
                            .filter(|p| !looks_like_option(p))
                            .ok_or_else(|| usage_err("--manifest-path requires a path"))?;
                        manifests.push(PathBuf::from(p));
                    }
                    Some("--lock") => {
                        let p = it
                            .next()
                            .filter(|p| !looks_like_option(p))
                            .ok_or_else(|| usage_err("--lock requires a path"))?;
                        locks.push(PathBuf::from(p));
                    }
                    _ if looks_like_option(&arg) => {
                        return Err(usage_err(format!(
                            "unknown option '{}'",
                            arg.to_string_lossy()
                        )));
                    }
                    _ => {
                        return Err(usage_err(format!(
                            "unexpected argument '{}'",
                            arg.to_string_lossy()
                        )));
                    }
                }
            }
            cmd_store_gc(&manifests, &locks, out).map_err(runtime_err)
        }
        _ => Err(usage_err(format!(
            "unknown store subcommand '{}'",
            sub.to_string_lossy()
        ))),
    }
}

fn handle_ldd(args: Vec<OsString>, out: &mut dyn Write) -> Result<i32, CliErr> {
    if has_top_flag(&args, "--help", "-h") {
        return Ok(i32::from(out.write_all(HELP.as_bytes()).is_err()));
    }
    let mut input: Option<PathBuf> = None;
    let mut stores = Vec::new();
    let mut dyna_dirs = Vec::new();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.to_str() {
            Some("--store") => {
                let p = it
                    .next()
                    .filter(|p| !looks_like_option(p))
                    .ok_or_else(|| usage_err("--store requires a directory path"))?;
                stores.push(PathBuf::from(p));
            }
            Some("--dyna-dir") => {
                let p = it
                    .next()
                    .filter(|p| !looks_like_option(p))
                    .ok_or_else(|| usage_err("--dyna-dir requires a directory path"))?;
                dyna_dirs.push(PathBuf::from(p));
            }
            _ if looks_like_option(&arg) => {
                return Err(usage_err(format!(
                    "unknown option '{}'",
                    arg.to_string_lossy()
                )));
            }
            _ if input.is_none() => input = Some(PathBuf::from(arg)),
            _ => {
                return Err(usage_err(format!(
                    "unexpected argument '{}'",
                    arg.to_string_lossy()
                )));
            }
        }
    }
    let Some(file) = input else {
        return Err(usage_err("ldd requires <file.tef|file.dyna>"));
    };
    cmd_ldd(&file, &stores, &dyna_dirs, out).map_err(runtime_err)
}
