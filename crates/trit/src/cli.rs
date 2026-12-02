use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::path::PathBuf;

use crate::manifest::{discover_manifest, load_project_context};
use crate::pipeline::{
    build_context, check_context, run_context, scaffold_project, test_context, EmitMode,
    RunOptions, TargetSelector,
};

const VERSION: &str = concat!("trit ", env!("CARGO_PKG_VERSION"), "\n");

const HELP: &str = "\
Usage:
  trit new <dir> [--lib | --bin] [--name <pkg>]
  trit init [--lib | --bin] [--name <pkg>]
  trit check [--manifest-path <path>] [--lib | --bin | --example <name>]
  trit build [--manifest-path <path>] [--lib | --bin | --example <name>] [--emit=tef|mir|tasm]
  trit run [--manifest-path <path>] [--example <name>] [--schedule <round-robin|parallel>] [--profile] [--trace] [--trace-limit <N>] [--max-steps <N>] [--dir <path>]... [--ro-dir <path>]... [-- <args>...]
  trit test [<filter>] [--manifest-path <path>] [--schedule <round-robin|parallel>] [--max-steps <N>] [--dir <path>]... [--ro-dir <path>]...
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

fn set_target(slot: &mut TargetSelector, next: TargetSelector) -> Result<(), String> {
    if *slot != TargetSelector::Default {
        return Err("conflicting target selectors (--lib / --bin / --example)".into());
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
            if usage_err {
                2
            } else {
                1
            }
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
    let mut is_lib: Option<bool> = None;
    let mut pkg_name: Option<String> = None;
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.to_str() {
            Some("--lib") => {
                if is_lib == Some(false) {
                    return Err(usage_err("cannot pass both --lib and --bin"));
                }
                is_lib = Some(true);
            }
            Some("--bin") => {
                if is_lib == Some(true) {
                    return Err(usage_err("cannot pass both --lib and --bin"));
                }
                is_lib = Some(false);
            }
            Some("--name") => {
                let val = it
                    .next()
                    .filter(|p| !looks_like_option(p))
                    .ok_or_else(|| usage_err("--name requires a package name"))?;
                let utf8 = val
                    .into_string()
                    .map_err(|_| usage_err("--name must be valid UTF-8"))?;
                pkg_name = Some(utf8);
            }
            _ if looks_like_option(&arg) => {
                return Err(usage_err(format!(
                    "unknown option '{}'",
                    arg.to_string_lossy()
                )));
            }
            _ if create_dir && dir.is_none() => dir = Some(PathBuf::from(arg)),
            _ => {
                return Err(usage_err(format!(
                    "unexpected argument '{}'",
                    arg.to_string_lossy()
                )));
            }
        }
    }
    let target_dir = if create_dir {
        dir.ok_or_else(|| usage_err("`trit new` requires <dir>"))?
    } else {
        env::current_dir().map_err(|e| runtime_err(format!("cannot read current dir: {e}")))?
    };
    let is_lib = is_lib.unwrap_or(false);
    scaffold_project(&target_dir, pkg_name.as_deref(), is_lib, create_dir).map_err(runtime_err)?;
    let _ = writeln!(
        out,
        "   Created {} package at '{}'",
        if is_lib { "library" } else { "binary" },
        target_dir.display()
    );
    Ok(0)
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
