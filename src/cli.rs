//! Command-line entry points for the BTVM toolchain.

use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, BufReader, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::backend::{BackendConfig, BackendPolicy};
use crate::host::StdHost;
use crate::tef::TefProgram;
use crate::vm::{ScheduleMode, Vm};

pub mod debug;
mod mount;
mod perm;
mod report;
mod symbols;
#[cfg(test)]
mod tests;

use mount::mount_host_dirs;

use report::{write_diagnostics, write_memory_view, write_profile, write_trace};
use symbols::SymbolMap;

const VERSION: &str = concat!("btvm ", env!("CARGO_PKG_VERSION"), "\n");
const DEFAULT_TRACE_LIMIT: usize = 200;

const HELP: &str = "\
Usage:
  btvm <input.tef> [run options...]
  btvm run <input.tef> [--schedule <round-robin|parallel>] [--backend <auto|interp|simd|jit|gpu>] [--no-simd] [--no-jit] [--no-gpu] [--no-gui] [--sandbox] [--non-interactive] [--net <rule>]... [--profile] [--symbols <file.map>] [--trace] [--trace-limit <N>] [--max-steps <N>] [--dir <path>]... [--ro-dir <path>]... [--dyna-dir <path>]... [--store <path>]... [--no-local-dyna] [--memory <address>:<length>]... [-- <prog_args>...]
  btvm debug <input.tef> [--symbols <file.map> | --map <file.map>] [--cmd <command>]... [--sandbox] [--non-interactive] [--net <rule>]... [--max-steps <N>] [--dir <path>]... [--ro-dir <path>]... [--dyna-dir <path>]... [--store <path>]... [--no-local-dyna] [-- <prog_args>...]
  btvm perm <list | revoke <pkg_or_hash> [perm] | clear>
  btvm --help | -h
  btvm --version | -V
";

enum Command {
    Run,
    Debug,
}

enum CliAction {
    Help,
    Version,
    Run(Command, Box<Options>),
    Perm(perm::PermAction),
}

struct Options {
    input: PathBuf,
    memory: Vec<(i128, usize)>,
    schedule: ScheduleMode,
    backend_config: BackendConfig,
    no_gui: bool,
    sandbox: bool,
    non_interactive: bool,
    net_rules: Vec<String>,
    profile: bool,
    symbols: Option<PathBuf>,
    trace_limit: Option<usize>,
    max_steps: Option<u64>,
    dirs: Vec<(PathBuf, bool)>,
    dyna_dirs: Vec<PathBuf>,
    dyna_stores: Vec<PathBuf>,
    no_local_dyna: bool,
    prog_args: Vec<String>,
    debug_cmds: Vec<String>,
}

#[derive(Clone, Default)]
pub struct SharedBuffer(pub(crate) Arc<Mutex<Vec<u8>>>);

impl Write for SharedBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn parse_positive_u64(arg: &OsStr, flag: &str) -> Result<u64, String> {
    let text = arg.to_string_lossy();
    let value: u64 = text
        .parse()
        .map_err(|_| format!("{flag} requires a positive integer"))?;
    if value == 0 {
        return Err(format!("{flag} requires a positive integer"));
    }
    Ok(value)
}

fn parse_positive_usize(arg: &OsStr, flag: &str) -> Result<usize, String> {
    let value = parse_positive_u64(arg, flag)?;
    usize::try_from(value).map_err(|_| format!("{flag} value is too large"))
}

impl Command {
    fn parse(arg: &OsStr) -> Result<Self, String> {
        match arg.to_str() {
            Some("run") => Ok(Self::Run),
            Some("debug") => Ok(Self::Debug),
            _ => Err(format!("unknown command '{}'", arg.to_string_lossy())),
        }
    }

    fn options(&self, mut args: impl Iterator<Item = OsString>) -> Result<Options, String> {
        let mut input = None;
        let mut memory = Vec::new();
        let mut schedule = None;
        let mut backend_policy = None;
        let mut no_simd = false;
        let mut no_jit = false;
        let mut no_gpu = false;
        let mut no_gui = false;
        let mut sandbox = false;
        let mut non_interactive = false;
        let mut net_rules = Vec::new();
        let mut profile = false;
        let mut symbols = None;
        let mut trace_enabled = false;
        let mut trace_limit = None;
        let mut max_steps = None;
        let mut dirs = Vec::new();
        let mut dyna_dirs = Vec::new();
        let mut dyna_stores = Vec::new();
        let mut no_local_dyna = false;
        let mut prog_args = Vec::new();
        let mut debug_cmds = Vec::new();
        while let Some(arg) = args.next() {
            if arg == "--" {
                for rest in args {
                    let utf8 = rest
                        .into_string()
                        .map_err(|_| "program arguments must be valid UTF-8".to_string())?;
                    prog_args.push(utf8);
                }
                break;
            }
            match arg.to_str() {
                Some("--memory") => {
                    let range = args.next().ok_or("--memory requires <address>:<length>")?;
                    memory.push(parse_range(&range)?);
                }
                Some("--dir") => {
                    let path = args
                        .next()
                        .filter(|path| !looks_like_option(path))
                        .ok_or("--dir requires a directory path")?;
                    dirs.push((PathBuf::from(path), false));
                }
                Some("--ro-dir") => {
                    let path = args
                        .next()
                        .filter(|path| !looks_like_option(path))
                        .ok_or("--ro-dir requires a directory path")?;
                    dirs.push((PathBuf::from(path), true));
                }
                Some("--dyna-dir") => {
                    let path = args
                        .next()
                        .filter(|path| !looks_like_option(path))
                        .ok_or("--dyna-dir requires a directory path")?;
                    dyna_dirs.push(PathBuf::from(path));
                }
                Some("--store") => {
                    let path = args
                        .next()
                        .filter(|path| !looks_like_option(path))
                        .ok_or("--store requires a directory path")?;
                    dyna_stores.push(PathBuf::from(path));
                }
                Some("--no-local-dyna") => no_local_dyna = true,
                Some("--schedule") => {
                    if schedule.is_some() {
                        return Err("--schedule can only be specified once".into());
                    }
                    schedule = Some(match args.next().as_deref().and_then(OsStr::to_str) {
                        Some("round-robin") => ScheduleMode::RoundRobin,
                        Some("parallel") => ScheduleMode::BankParallel,
                        _ => return Err("--schedule requires <round-robin|parallel>".into()),
                    });
                }
                Some("--backend") => {
                    if backend_policy.is_some() {
                        return Err("--backend can only be specified once".into());
                    }
                    backend_policy = Some(match args.next().as_deref().and_then(OsStr::to_str) {
                        Some("auto") => BackendPolicy::Auto,
                        Some("interp") => BackendPolicy::Interp,
                        Some("simd") => BackendPolicy::Simd,
                        Some("jit") => BackendPolicy::Jit,
                        Some("gpu") => BackendPolicy::Gpu,
                        _ => {
                            return Err("--backend requires <auto|interp|simd|jit|gpu>".into());
                        }
                    });
                }
                Some("--no-simd") => no_simd = true,
                Some("--no-jit") => no_jit = true,
                Some("--no-gpu") => no_gpu = true,
                Some("--no-gui") => no_gui = true,
                Some("--sandbox") => sandbox = true,
                Some("--non-interactive") => non_interactive = true,
                Some("--net") => {
                    let raw = args
                        .next()
                        .filter(|p| !looks_like_option(p))
                        .ok_or("--net requires a permission rule")?
                        .into_string()
                        .map_err(|_| "--net rule must be valid UTF-8".to_string())?;
                    let normalized = if raw.starts_with("net:") {
                        raw
                    } else {
                        format!("net:{raw}")
                    };
                    net_rules.push(normalized);
                }
                Some("--profile") => profile = true,
                Some("--symbols" | "--map") => {
                    if symbols.is_some() {
                        return Err("--symbols/--map can only be specified once".into());
                    }
                    let path = args
                        .next()
                        .filter(|path| !looks_like_option(path))
                        .ok_or("--symbols requires a map file path")?;
                    symbols = Some(PathBuf::from(path));
                }
                Some("--cmd") => {
                    if !matches!(self, Self::Debug) {
                        return Err("--cmd is only supported with `btvm debug`".into());
                    }
                    let cmd = args
                        .next()
                        .ok_or("--cmd requires a debugger command string")?
                        .into_string()
                        .map_err(|_| "--cmd command must be valid UTF-8".to_string())?;
                    debug_cmds.push(cmd);
                }
                Some("--trace") => trace_enabled = true,
                Some("--trace-limit") => {
                    if trace_limit.is_some() {
                        return Err("--trace-limit can only be specified once".into());
                    }
                    let val = args
                        .next()
                        .ok_or("--trace-limit requires a positive integer")?;
                    trace_limit = Some(parse_positive_usize(&val, "--trace-limit")?);
                }
                Some("--max-steps") => {
                    if max_steps.is_some() {
                        return Err("--max-steps can only be specified once".into());
                    }
                    let val = args
                        .next()
                        .ok_or("--max-steps requires a positive integer")?;
                    max_steps = Some(parse_positive_u64(&val, "--max-steps")?);
                }
                _ if looks_like_option(&arg) => {
                    return Err(format!("unknown option '{}'", arg.to_string_lossy()));
                }
                _ if input.is_some() => return Err("expected exactly one input file".into()),
                _ => input = Some(PathBuf::from(arg)),
            }
        }
        let input = input.ok_or("missing input file")?;
        let trace_limit = trace_limit.or(trace_enabled.then_some(DEFAULT_TRACE_LIMIT));
        let mut backend_config = BackendConfig::from_policy(backend_policy.unwrap_or_default());
        if no_simd {
            backend_config.enable_simd = false;
        }
        if no_jit {
            backend_config.enable_jit = false;
        }
        if no_gpu {
            backend_config.enable_gpu = false;
        }
        let _ = crate::perm::PermissionManifest::new(net_rules.clone())?;
        Ok(Options {
            input,
            memory,
            schedule: schedule.unwrap_or_default(),
            backend_config,
            no_gui,
            sandbox,
            non_interactive,
            net_rules,
            profile,
            symbols,
            trace_limit,
            max_steps,
            dirs,
            dyna_dirs,
            dyna_stores,
            no_local_dyna,
            prog_args,
            debug_cmds,
        })
    }

    fn execute(
        &self,
        options: Options,
        stdin: Option<Box<dyn Read>>,
        out: &mut dyn Write,
        err: &mut dyn Write,
        live_stdio: bool,
    ) -> Result<i32, Box<dyn Error>> {
        let Options {
            input,
            memory,
            schedule,
            backend_config,
            no_gui,
            sandbox,
            non_interactive,
            net_rules,
            profile,
            symbols,
            trace_limit,
            max_steps,
            dirs,
            dyna_dirs,
            dyna_stores,
            no_local_dyna,
            prog_args,
            debug_cmds,
        } = options;
        let auto_map = symbols.or_else(|| {
            let candidate = input.with_extension("map");
            candidate.is_file().then_some(candidate)
        });
        let symbols = match auto_map {
            Some(path) => {
                let text = fs::read_to_string(&path).map_err(|e| file_error("read", &path, e))?;
                Some(SymbolMap::parse(&text)?)
            }
            None => None,
        };
        let program = TefProgram::from_bytes(&read_file(&input)?)?;

        let interactive = live_stdio && !non_interactive && io::stdin().is_terminal();
        let net_manifest = crate::perm::PermissionManifest::new(net_rules)?;

        match self {
            Self::Run => {
                #[cfg(feature = "gui")]
                if live_stdio && !no_gui && program.permissions.has_gui() {
                    let gui_interactive = !non_interactive && !sandbox;
                    let net_manifest_gui = net_manifest.clone();
                    let code = btvm_gui::run_gui_main_thread(move |gui_handle| {
                        let mut stdout = io::stdout();
                        let mut stderr = io::stderr();
                        let res = (|| -> Result<i32, Box<dyn Error>> {
                            let (mounted, mounted_dyna, mounted_stores) = mount_host_dirs(
                                &input,
                                dirs,
                                dyna_dirs,
                                dyna_stores,
                                no_local_dyna,
                            )?;
                            let mut host = StdHost::stdio(mounted, prog_args)
                                .with_dyna_dirs(mounted_dyna)
                                .with_dyna_stores(mounted_stores)
                                .with_default_permission_store()
                                .with_sandbox_only(sandbox)
                                .with_interactive(gui_interactive)
                                .with_cli_net_permissions(net_manifest_gui)
                                .with_gui(crate::host::GuiBridge::new(gui_handle));
                            let _ = host.set_manifest_fs_root(Path::new("."));
                            run_vm_session(
                                &program,
                                host,
                                schedule,
                                backend_config,
                                profile,
                                trace_limit,
                                max_steps,
                                &memory,
                                symbols.as_ref(),
                                None,
                                &mut stdout,
                                &mut stderr,
                                true,
                            )
                        })();
                        match res {
                            Ok(c) => c,
                            Err(e) => {
                                let _ = writeln!(stderr, "btvm: {e}");
                                1
                            }
                        }
                    })?;
                    return Ok(code);
                }
                let _ = no_gui;
                let (mounted, mounted_dyna, mounted_stores) =
                    mount_host_dirs(&input, dirs, dyna_dirs, dyna_stores, no_local_dyna)?;
                let guest_out = SharedBuffer::default();
                let guest_err = SharedBuffer::default();
                let mut host = if live_stdio {
                    StdHost::stdio(mounted, prog_args)
                } else {
                    StdHost::new(
                        stdin.unwrap_or_else(|| Box::new(io::empty())),
                        Box::new(guest_out.clone()),
                        Box::new(guest_err.clone()),
                        mounted,
                        prog_args,
                    )
                }
                .with_dyna_dirs(mounted_dyna)
                .with_dyna_stores(mounted_stores)
                .with_default_permission_store()
                .with_sandbox_only(sandbox)
                .with_interactive(interactive)
                .with_cli_net_permissions(net_manifest);
                let _ = host.set_manifest_fs_root(Path::new("."));
                run_vm_session(
                    &program,
                    host,
                    schedule,
                    backend_config,
                    profile,
                    trace_limit,
                    max_steps,
                    &memory,
                    symbols.as_ref(),
                    (!live_stdio).then_some((&guest_out, &guest_err)),
                    out,
                    err,
                    live_stdio,
                )
            }
            Self::Debug => {
                let (mounted, mounted_dyna, mounted_stores) =
                    mount_host_dirs(&input, dirs, dyna_dirs, dyna_stores, no_local_dyna)?;
                let guest_out = SharedBuffer::default();
                let guest_err = SharedBuffer::default();
                let mut host = StdHost::new(
                    Box::new(io::empty()),
                    Box::new(guest_out.clone()),
                    Box::new(guest_err.clone()),
                    mounted,
                    prog_args,
                )
                .with_dyna_dirs(mounted_dyna)
                .with_dyna_stores(mounted_stores)
                .with_default_permission_store()
                .with_sandbox_only(sandbox)
                .with_interactive(interactive)
                .with_cli_net_permissions(net_manifest);
                let _ = host.set_manifest_fs_root(Path::new("."));
                let mut vm = Vm::load_with_host(&program, Box::new(host))?;
                vm.set_schedule_mode(ScheduleMode::RoundRobin);
                vm.set_backend_config(backend_config);
                if let Some(limit) = max_steps {
                    vm.set_max_steps(Some(limit));
                }
                let code = if live_stdio {
                    let stdin_lock = io::stdin();
                    let mut reader = BufReader::new(stdin_lock.lock());
                    debug::run_debug_session(
                        vm,
                        symbols,
                        guest_out,
                        guest_err,
                        &debug_cmds,
                        &mut reader,
                        out,
                        true,
                    )?
                } else {
                    let mut reader = BufReader::new(stdin.unwrap_or_else(|| Box::new(io::empty())));
                    debug::run_debug_session(
                        vm,
                        symbols,
                        guest_out,
                        guest_err,
                        &debug_cmds,
                        &mut reader,
                        out,
                        false,
                    )?
                };
                Ok(code)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_vm_session(
    program: &TefProgram,
    host: StdHost,
    schedule: ScheduleMode,
    backend_config: BackendConfig,
    profile: bool,
    trace_limit: Option<usize>,
    max_steps: Option<u64>,
    memory: &[(i128, usize)],
    symbols: Option<&SymbolMap>,
    buffered_stdio: Option<(&SharedBuffer, &SharedBuffer)>,
    out: &mut dyn Write,
    err: &mut dyn Write,
    live_stdio: bool,
) -> Result<i32, Box<dyn Error>> {
    let mut vm = Vm::load_with_host(program, Box::new(host))?;
    vm.set_schedule_mode(schedule);
    vm.set_backend_config(backend_config);
    if profile {
        vm.enable_profiling(true);
    }
    if let Some(limit) = trace_limit {
        vm.enable_tracing(limit);
    }
    if let Some(limit) = max_steps {
        vm.set_max_steps(Some(limit));
    }
    let state = vm.run();
    if !live_stdio && let Some((guest_out, guest_err)) = buffered_stdio {
        out.write_all(&guest_out.0.lock().unwrap())?;
        err.write_all(&guest_err.0.lock().unwrap())?;
    }
    let used_syscall = vm.syscalls_executed() > 0;
    let mut memory_failed = false;
    if used_syscall {
        if vm.any_faulted() {
            write_diagnostics(err, &vm, state, symbols)?;
        }
        for &(address, length) in memory {
            if !write_memory_view(err, None, &vm, address, length)? {
                memory_failed = true;
            }
        }
    } else {
        write_diagnostics(out, &vm, state, symbols)?;
        for &(address, length) in memory {
            if !write_memory_view(out, Some(err), &vm, address, length)? {
                memory_failed = true;
            }
        }
    }
    if let Some(prof) = vm.profile() {
        write_profile(err, &vm, prof, symbols)?;
    }
    if trace_limit.is_some() {
        write_trace(err, &vm, symbols)?;
    }
    if vm.step_limit_reached() {
        writeln!(
            err,
            "btvm: step limit exceeded after {} instructions",
            vm.executed_steps()
        )?;
    }
    if let Some(code) = vm.exit_code() {
        if code == 0 {
            return Ok(0);
        }
        let mapped = (code & 0xFF) as i32;
        return Ok(if mapped == 0 { 1 } else { mapped });
    }
    Ok(i32::from(
        vm.any_faulted() || vm.step_limit_reached() || memory_failed,
    ))
}

fn looks_like_option(arg: &OsStr) -> bool {
    arg.as_encoded_bytes().starts_with(b"-")
}

fn is_direct_run_target(arg: &OsStr) -> bool {
    if looks_like_option(arg) {
        return false;
    }
    let path = Path::new(arg);
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("tef"))
        || path.is_file()
}

fn parse_range(arg: &OsStr) -> Result<(i128, usize), String> {
    let range = arg.to_string_lossy();
    let invalid =
        || format!("invalid memory range '{range}', expected <address>:<positive length>");
    let (address, length) = range.split_once(':').ok_or_else(invalid)?;
    let address = address.parse().map_err(|_| invalid())?;
    let length = length.parse().map_err(|_| invalid())?;
    if length == 0 {
        return Err(invalid());
    }
    Ok((address, length))
}

pub(super) fn file_error(action: &str, path: &Path, error: io::Error) -> String {
    format!("could not {action} '{}': {error}", path.display())
}

fn read_file(path: &Path) -> Result<Vec<u8>, String> {
    fs::read(path).map_err(|error| file_error("read", path, error))
}

fn parse_cli<I, S>(args: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut args = args.into_iter().map(|arg| arg.as_ref().to_owned());
    let Some(first) = args.next() else {
        return Err(String::new());
    };
    if first == "--help" || first == "-h" {
        return Ok(CliAction::Help);
    }
    if first == "--version" || first == "-V" {
        return Ok(CliAction::Version);
    }
    if first == "perm" {
        let rest: Vec<_> = args.collect();
        if rest.iter().any(|arg| arg == "--help" || arg == "-h") {
            return Ok(CliAction::Help);
        }
        return perm::parse_perm_args(rest).map(CliAction::Perm);
    }
    let (command, rest) = match Command::parse(&first) {
        Ok(cmd) => (cmd, args.collect::<Vec<_>>()),
        Err(_) if is_direct_run_target(&first) => {
            let mut direct_args = vec![first];
            direct_args.extend(args);
            (Command::Run, direct_args)
        }
        Err(err) => return Err(err),
    };
    let check_until = rest
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(rest.len());
    if rest[..check_until]
        .iter()
        .any(|arg| arg == "--help" || arg == "-h")
    {
        return Ok(CliAction::Help);
    }
    if rest[..check_until]
        .iter()
        .any(|arg| arg == "--version" || arg == "-V")
    {
        return Ok(CliAction::Version);
    }
    command
        .options(rest.into_iter())
        .map(|options| CliAction::Run(command, Box::new(options)))
}

fn run_internal<I, S>(
    args: I,
    stdin: Option<Box<dyn Read>>,
    out: &mut dyn Write,
    err: &mut dyn Write,
    live_stdio: bool,
) -> i32
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    match parse_cli(args) {
        Ok(CliAction::Help) => i32::from(out.write_all(HELP.as_bytes()).is_err()),
        Ok(CliAction::Version) => i32::from(out.write_all(VERSION.as_bytes()).is_err()),
        Ok(CliAction::Run(command, options)) => {
            match command.execute(*options, stdin, out, err, live_stdio) {
                Ok(status) => status,
                Err(error) => {
                    let _ = writeln!(err, "btvm: {error}");
                    1
                }
            }
        }
        Ok(CliAction::Perm(action)) => match perm::run_perm_command(action, out) {
            Ok(status) => status,
            Err(error) => {
                let _ = writeln!(err, "btvm: {error}");
                1
            }
        },
        Err(error) => {
            if error.is_empty() {
                let _ = err.write_all(HELP.as_bytes());
            } else {
                let _ = writeln!(err, "btvm: {error}\n{HELP}");
            }
            2
        }
    }
}

/// Runs the CLI binary connected directly to host `stdin`/`stdout`/`stderr`.
pub fn run_cli<I, S>(args: I) -> i32
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut out = io::stdout();
    let mut err = io::stderr();
    run_internal(args, None, &mut out, &mut err, true)
}

/// Runs with command-line arguments after the executable name.
/// Returns 0 on success, 1 on execution or I/O failure, and 2 on usage errors.
pub fn run_args<I, S>(args: I, out: &mut dyn Write, err: &mut dyn Write) -> i32
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_args_with_stdin(args, Box::new(io::empty()), out, err)
}

/// Runs with custom injected stdin bytes in addition to output writers.
pub fn run_args_with_stdin<I, S>(
    args: I,
    stdin: Box<dyn Read>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_internal(args, Some(stdin), out, err, false)
}
