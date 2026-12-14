#![forbid(unsafe_code)]
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use std::env;
#[cfg(target_os = "windows")]
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use btvm::tef::TefProgram;

fn is_value_option(opt: &str) -> bool {
    matches!(
        opt,
        "--memory"
            | "--dir"
            | "--ro-dir"
            | "--dyna-dir"
            | "--store"
            | "--schedule"
            | "--backend"
            | "--symbols"
            | "--map"
            | "--cmd"
            | "--trace-limit"
            | "--max-steps"
    )
}

fn find_gui_run_target(args: &[OsString]) -> Option<PathBuf> {
    let mut iter = args.iter().peekable();
    let first = iter.next()?;
    let first_str = first.to_str();
    if matches!(
        first_str,
        Some("debug" | "perm" | "--help" | "-h" | "--version" | "-V")
    ) {
        return None;
    }

    let mut input: Option<PathBuf> = None;
    let skip_first = first_str == Some("run");
    let rest: Vec<&OsString> = if skip_first {
        iter.collect()
    } else {
        std::iter::once(first).chain(iter).collect()
    };

    let mut idx = 0;
    while idx < rest.len() {
        let arg = rest[idx];
        if arg == "--" {
            break;
        }
        let s = arg.to_str();
        if matches!(s, Some("--no-gui" | "--help" | "-h" | "--version" | "-V")) {
            return None;
        }
        if let Some(opt) = s
            && is_value_option(opt)
        {
            idx += 2;
            continue;
        }
        if !arg.as_encoded_bytes().starts_with(b"-") && input.is_none() {
            input = Some(PathBuf::from(arg));
        }
        idx += 1;
    }
    input
}

fn should_launch_gui_directly(args: &[OsString]) -> bool {
    let Some(path) = find_gui_run_target(args) else {
        return false;
    };
    let Ok(bytes) = fs::read(&path) else {
        return false;
    };
    let Ok(prog) = TefProgram::from_bytes(&bytes) else {
        return false;
    };
    prog.permissions.has_gui()
}

fn sibling_btvm_binary() -> PathBuf {
    let exe_name = format!("btvm{}", env::consts::EXE_SUFFIX);
    if let Ok(self_exe) = env::current_exe()
        && let Some(dir) = self_exe.parent()
    {
        let cand = dir.join(&exe_name);
        if cand.is_file() {
            return cand;
        }
    }
    PathBuf::from(exe_name)
}

#[cfg(target_os = "windows")]
fn quote_windows_cmd_arg(arg: &OsStr) -> String {
    let text = arg.to_string_lossy();
    let escaped = text.replace('"', "\"\"");
    format!("\"{escaped}\"")
}

#[cfg(target_os = "windows")]
fn run_in_console(btvm_exe: &Path, args: &[OsString]) -> i32 {
    use std::os::windows::process::CommandExt;

    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push(quote_windows_cmd_arg(btvm_exe.as_os_str()));
    for arg in args {
        parts.push(quote_windows_cmd_arg(arg));
    }
    let inner = format!("{} & echo. & pause", parts.join(" "));
    let mut cmd = Command::new("cmd.exe");
    cmd.args(["/d", "/s", "/c"]).raw_arg(format!("\"{inner}\""));
    match cmd.status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(_) => 1,
    }
}

#[cfg(not(target_os = "windows"))]
fn run_in_console(btvm_exe: &Path, args: &[OsString]) -> i32 {
    match Command::new(btvm_exe).args(args).status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(_) => 1,
    }
}

fn main() {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    let status = if should_launch_gui_directly(&args) {
        btvm::cli::run_cli(args)
    } else {
        let btvm_exe = sibling_btvm_binary();
        run_in_console(&btvm_exe, &args)
    };
    std::process::exit(status);
}
