use std::env;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::cache::BuildOptions;
use crate::manifest::{discover_manifest, load_project_context};
use crate::pipeline::inspect::{
    cmd_ldd, cmd_store_add, cmd_store_gc, cmd_store_list, cmd_store_path, cmd_store_sync_official,
    cmd_store_verify,
};
use crate::pipeline::{
    RunOptions, TargetSelector, clean_context, debug_context, precompile_std_command,
};

use super::{CliErr, HELP, has_top_flag, looks_like_option, runtime_err, usage_err};

pub(super) fn handle_store(args: Vec<OsString>, out: &mut dyn Write) -> Result<i32, CliErr> {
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
        Some("sync-official") => {
            if let Some(extra) = it.next() {
                return Err(usage_err(format!(
                    "unexpected argument '{}'",
                    extra.to_string_lossy()
                )));
            }
            cmd_store_sync_official(out).map_err(runtime_err)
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

pub(super) fn handle_ldd(args: Vec<OsString>, out: &mut dyn Write) -> Result<i32, CliErr> {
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

pub(super) fn handle_clean(args: Vec<OsString>, out: &mut dyn Write) -> Result<i32, CliErr> {
    if has_top_flag(&args, "--help", "-h") {
        return Ok(i32::from(out.write_all(HELP.as_bytes()).is_err()));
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
    clean_context(&ctx, out).map_err(runtime_err)?;
    Ok(0)
}

pub(super) fn handle_std(args: Vec<OsString>, out: &mut dyn Write) -> Result<i32, CliErr> {
    if has_top_flag(&args, "--help", "-h") {
        return Ok(i32::from(out.write_all(HELP.as_bytes()).is_err()));
    }
    let mut it = args.into_iter();
    let Some(sub) = it.next() else {
        return Err(usage_err("`trit std` requires `precompile`"));
    };
    if sub != "precompile" {
        return Err(usage_err(format!(
            "unknown std subcommand '{}'",
            sub.to_string_lossy()
        )));
    }
    let mut out_path: Option<PathBuf> = None;
    while let Some(arg) = it.next() {
        match arg.to_str() {
            Some("--out" | "-o") => {
                let p = it
                    .next()
                    .filter(|p| !looks_like_option(p))
                    .ok_or_else(|| usage_err("--out requires an output file path"))?;
                out_path = Some(PathBuf::from(p));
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
    precompile_std_command(out_path.as_deref(), out).map_err(runtime_err)?;
    Ok(0)
}

pub(super) fn handle_fmt(args: Vec<OsString>, out: &mut dyn Write) -> Result<i32, CliErr> {
    if has_top_flag(&args, "--help", "-h") {
        return Ok(i32::from(out.write_all(HELP.as_bytes()).is_err()));
    }
    let mut check_only = false;
    let mut use_stdin = false;
    let mut manifest_path: Option<PathBuf> = None;
    let mut explicit_paths: Vec<PathBuf> = Vec::new();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.to_str() {
            Some("--check") => check_only = true,
            Some("--stdin") => use_stdin = true,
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
            _ => explicit_paths.push(PathBuf::from(arg)),
        }
    }
    crate::fmt_cmd::run_fmt_command(
        &explicit_paths,
        manifest_path.as_deref(),
        check_only,
        use_stdin,
        out,
    )
    .map_err(runtime_err)
}

pub(super) fn handle_debug(
    args: Vec<OsString>,
    out: &mut dyn Write,
    err: &mut dyn Write,
    live_stdio: bool,
) -> Result<i32, CliErr> {
    if has_top_flag(&args, "--help", "-h") {
        return Ok(i32::from(out.write_all(HELP.as_bytes()).is_err()));
    }
    let mut manifest_path: Option<PathBuf> = None;
    let mut sel = TargetSelector::Default;
    let mut opts = RunOptions::default();
    let mut build_opts = BuildOptions::default();
    let mut debug_cmds = Vec::new();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        if arg == "--" {
            for rest in it {
                let s = rest
                    .into_string()
                    .map_err(|_| usage_err("program arguments must be valid UTF-8"))?;
                opts.prog_args.push(s);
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
            Some("--bin") => {
                let _name = it
                    .next()
                    .filter(|p| !looks_like_option(p))
                    .ok_or_else(|| usage_err("--bin requires a binary name"))?;
                sel = TargetSelector::Bin;
            }
            Some("--example") => {
                let name = it
                    .next()
                    .filter(|p| !looks_like_option(p))
                    .ok_or_else(|| usage_err("--example requires a name"))?;
                sel = TargetSelector::Example(name.to_string_lossy().into_owned());
            }
            Some("--cmd") => {
                let c = it
                    .next()
                    .ok_or_else(|| usage_err("--cmd requires a debugger command"))?;
                debug_cmds.push(c.to_string_lossy().into_owned());
            }
            Some("--force" | "--no-cache") => build_opts.use_cache = false,
            Some("--no-std-cache") => build_opts.use_std_cache = false,
            Some("--max-steps") => {
                let raw = it
                    .next()
                    .filter(|p| !looks_like_option(p))
                    .ok_or_else(|| usage_err("--max-steps requires a positive integer"))?;
                let n: u64 = raw
                    .to_string_lossy()
                    .parse()
                    .map_err(|_| usage_err("--max-steps requires a positive integer"))?;
                if n == 0 {
                    return Err(usage_err("--max-steps requires a positive integer"));
                }
                opts.max_steps = Some(n);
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
    debug_context(
        &ctx,
        &sel,
        &opts,
        build_opts,
        &debug_cmds,
        out,
        err,
        live_stdio,
    )
    .map_err(runtime_err)
}
