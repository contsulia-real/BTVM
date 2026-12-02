//! Command-line entry points for the BTVM toolchain.

use std::collections::HashMap;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::core::{decode_balanced_int, trit_chars};
use crate::host::{MountedDir, StdHost};
use crate::tef::TefProgram;
use crate::vm::{ExecState, Fault, FaultDetail, ScheduleMode, Vm};

const VERSION: &str = concat!("btvm ", env!("CARGO_PKG_VERSION"), "\n");
const DEFAULT_TRACE_LIMIT: usize = 200;

const HELP: &str = "\
Usage:
  btvm run <input.tef> [--schedule <round-robin|parallel>] [--profile] [--symbols <file.map>] [--trace] [--trace-limit <N>] [--max-steps <N>] [--dir <path>]... [--ro-dir <path>]... [--memory <address>:<length>]... [-- <prog_args>...]
  btvm --help | -h
  btvm --version | -V
";

enum Command {
    Run,
}

enum CliAction {
    Help,
    Version,
    Run(Command, Options),
}

struct Options {
    input: PathBuf,
    memory: Vec<(i128, usize)>,
    schedule: ScheduleMode,
    profile: bool,
    symbols: Option<PathBuf>,
    trace_limit: Option<usize>,
    max_steps: Option<u64>,
    dirs: Vec<(PathBuf, bool)>,
    prog_args: Vec<String>,
}

struct SymbolMap {
    func_labels: Vec<(i64, String)>,
    all_labels: Vec<(i64, String)>,
    source_lines: Vec<(i64, String, u32)>,
}

impl SymbolMap {
    fn is_internal_label(name: &str) -> bool {
        name.starts_with("__L_")
            || name.starts_with("cmp_")
            || name.starts_with("fcmp_")
            || name.rsplit_once("_bb").is_some_and(|(prefix, suffix)| {
                !prefix.is_empty()
                    && !suffix.is_empty()
                    && suffix.chars().all(|c| c.is_ascii_digit())
            })
    }

    fn parse(text: &str) -> Result<Self, String> {
        let mut all_labels = Vec::new();
        let mut func_labels = Vec::new();
        let mut source_lines = Vec::new();
        for (idx, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (kind, rest) = line
                .split_once(char::is_whitespace)
                .ok_or_else(|| format!("invalid symbol map entry at line {}", idx + 1))?;
            let rest = rest.trim_start();
            let (pc_str, payload) = rest
                .split_once(char::is_whitespace)
                .ok_or_else(|| format!("invalid symbol map entry at line {}", idx + 1))?;
            let pc: i64 = pc_str
                .parse()
                .map_err(|_| format!("invalid PC '{}' at line {}", pc_str, idx + 1))?;
            let payload = payload.trim();
            match kind {
                "L" => {
                    if payload.is_empty() {
                        return Err(format!("empty label at line {}", idx + 1));
                    }
                    if !Self::is_internal_label(payload) {
                        func_labels.push((pc, payload.to_string()));
                    }
                    all_labels.push((pc, payload.to_string()));
                }
                "S" => {
                    let (file, ln_str) = payload
                        .rsplit_once(':')
                        .ok_or_else(|| format!("invalid source location at line {}", idx + 1))?;
                    let ln: u32 = ln_str.parse().map_err(|_| {
                        format!("invalid line number '{}' at line {}", ln_str, idx + 1)
                    })?;
                    source_lines.push((pc, file.to_string(), ln));
                }
                _ => {
                    return Err(format!(
                        "unknown symbol map record '{}' at line {}",
                        kind,
                        idx + 1
                    ));
                }
            }
        }
        all_labels.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        all_labels.dedup();
        func_labels.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        func_labels.dedup();
        source_lines.sort_by_key(|a| a.0);
        source_lines.dedup_by_key(|(pc, _, _)| *pc);
        Ok(Self {
            func_labels,
            all_labels,
            source_lines,
        })
    }

    fn resolve_function(&self, pc: i64) -> Option<(&str, i64)> {
        let idx = self.func_labels.partition_point(|(addr, _)| *addr <= pc);
        if idx > 0 {
            let (addr, ref name) = self.func_labels[idx - 1];
            return Some((name.as_str(), pc - addr));
        }
        let idx = self.all_labels.partition_point(|(addr, _)| *addr <= pc);
        if idx > 0 {
            let (addr, ref name) = self.all_labels[idx - 1];
            return Some((name.as_str(), pc - addr));
        }
        None
    }

    fn resolve_source(&self, pc: i64) -> Option<(&str, u32)> {
        let idx = self
            .source_lines
            .partition_point(|(addr, _, _)| *addr <= pc);
        if idx == 0 {
            return None;
        }
        let (s_pc, ref file, line) = self.source_lines[idx - 1];
        if let Some((_, off)) = self.resolve_function(pc) {
            let fn_start = pc - off;
            if s_pc < fn_start {
                return None;
            }
        }
        Some((file.as_str(), line))
    }

    fn format_location(&self, pc: i64) -> Option<String> {
        let func = self.resolve_function(pc);
        let src = self.resolve_source(pc);
        match (func, src) {
            (Some((name, 0)), Some((file, line))) => Some(format!("{name} @ {file}:{line}")),
            (Some((name, off)), Some((file, line))) => {
                Some(format!("{name}+{off} @ {file}:{line}"))
            }
            (Some((name, 0)), None) => Some(name.to_string()),
            (Some((name, off)), None) => Some(format!("{name}+{off}")),
            (None, Some((file, line))) => Some(format!("{file}:{line}")),
            (None, None) => None,
        }
    }
}

#[derive(Clone, Default)]
struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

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
            _ => Err(format!("unknown command '{}'", arg.to_string_lossy())),
        }
    }

    fn options(&self, mut args: impl Iterator<Item = OsString>) -> Result<Options, String> {
        let mut input = None;
        let mut memory = Vec::new();
        let mut schedule = None;
        let mut profile = false;
        let mut symbols = None;
        let mut trace_enabled = false;
        let mut trace_limit = None;
        let mut max_steps = None;
        let mut dirs = Vec::new();
        let mut prog_args = Vec::new();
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
                Some("--profile") => profile = true,
                Some("--symbols") => {
                    if symbols.is_some() {
                        return Err("--symbols can only be specified once".into());
                    }
                    let path = args
                        .next()
                        .filter(|path| !looks_like_option(path))
                        .ok_or("--symbols requires a map file path")?;
                    symbols = Some(PathBuf::from(path));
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
        Ok(Options {
            input,
            memory,
            schedule: schedule.unwrap_or_default(),
            profile,
            symbols,
            trace_limit,
            max_steps,
            dirs,
            prog_args,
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
            profile,
            symbols,
            trace_limit,
            max_steps,
            dirs,
            prog_args,
        } = options;
        match self {
            Self::Run => {
                let symbols = match symbols {
                    Some(path) => {
                        let text =
                            fs::read_to_string(&path).map_err(|e| file_error("read", &path, e))?;
                        Some(SymbolMap::parse(&text)?)
                    }
                    None => None,
                };
                let program = TefProgram::from_bytes(&read_file(&input)?)?;
                let mut mounted = Vec::with_capacity(dirs.len());
                for (path, read_only) in dirs {
                    let dir = MountedDir::open(&path, read_only)
                        .map_err(|e| file_error("open directory", &path, e))?;
                    mounted.push(dir);
                }
                let guest_out = SharedBuffer::default();
                let guest_err = SharedBuffer::default();
                let host = if live_stdio {
                    StdHost::stdio(mounted, prog_args)
                } else {
                    StdHost::new(
                        stdin.unwrap_or_else(|| Box::new(io::empty())),
                        Box::new(guest_out.clone()),
                        Box::new(guest_err.clone()),
                        mounted,
                        prog_args,
                    )
                };
                let mut vm = Vm::load_with_host(&program, Box::new(host))?;
                vm.set_schedule_mode(schedule);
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
                if !live_stdio {
                    out.write_all(&guest_out.0.lock().unwrap())?;
                    err.write_all(&guest_err.0.lock().unwrap())?;
                }
                let used_syscall = vm.syscalls_executed() > 0;
                // Keep Guest stdout strictly free of VM diagnostics when SYSCALL is used.
                let mut memory_failed = false;
                if used_syscall {
                    if vm.any_faulted() {
                        write_diagnostics(err, &vm, state, symbols.as_ref())?;
                    }
                    for (address, length) in memory {
                        if !write_memory_view(err, None, &vm, address, length)? {
                            memory_failed = true;
                        }
                    }
                } else {
                    write_diagnostics(out, &vm, state, symbols.as_ref())?;
                    for (address, length) in memory {
                        if !write_memory_view(out, Some(err), &vm, address, length)? {
                            memory_failed = true;
                        }
                    }
                }
                if let Some(prof) = vm.profile() {
                    write_profile(err, &vm, prof, symbols.as_ref())?;
                }
                if trace_limit.is_some() {
                    write_trace(err, &vm, symbols.as_ref())?;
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
        }
    }
}

fn write_diagnostics(
    out: &mut dyn Write,
    vm: &Vm,
    state: ExecState,
    symbols: Option<&SymbolMap>,
) -> io::Result<()> {
    writeln!(out, "PC={}", vm.pc())?;
    writeln!(out, "EXEC={} ({state:?})", exec_number(state))?;
    if let Some(code) = vm.exit_code() {
        writeln!(out, "ExitCode={code}")?;
    }
    if let Some(fault) = vm.fault() {
        write_fault(out, fault, symbols)?;
        writeln!(out)?;
    }
    if vm.controllers().len() > 1 {
        for controller in vm.controllers() {
            let state = controller.exec_state();
            write!(
                out,
                "Controller {}: PC={} EXEC={} ({state:?})",
                controller.id(),
                controller.pc(),
                exec_number(state)
            )?;
            if let Some(fault) = controller.fault() {
                write!(out, " ")?;
                write_fault(out, fault, symbols)?;
            }
            writeln!(out)?;
        }
    }
    Ok(())
}

fn write_profile(
    out: &mut dyn Write,
    vm: &Vm,
    prof: &crate::vm::ExecutionProfile,
    symbols: Option<&SymbolMap>,
) -> io::Result<()> {
    writeln!(
        out,
        "Profile: instructions={}, syscalls={}, controllers={}, schedule={:?}, parallel_batches={}, single_parallel_runs={}",
        prof.total_instructions,
        vm.syscalls_executed(),
        vm.controllers().len(),
        vm.schedule_mode(),
        vm.parallel_batches_executed(),
        vm.single_instruction_parallel_runs()
    )?;
    if prof.total_instructions > 0 {
        writeln!(out, "Top opcodes:")?;
        for (opcode, count) in prof.top_opcodes(10) {
            let pct = (count as f64) * 100.0 / (prof.total_instructions as f64);
            writeln!(out, "  {}: {count} ({pct:.1}%)", opcode.spec().mnemonic)?;
        }
        if let Some(sym) = symbols {
            let mut func_counts: HashMap<&str, u64> = HashMap::new();
            for (&pc, &cnt) in &prof.pc_counts {
                let name = sym.resolve_function(pc).map_or("<unknown>", |(n, _)| n);
                *func_counts.entry(name).or_insert(0) += cnt;
            }
            let mut funcs: Vec<(&str, u64)> = func_counts.into_iter().collect();
            funcs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
            funcs.truncate(10);
            writeln!(out, "Top functions:")?;
            for (name, count) in funcs {
                let pct = (count as f64) * 100.0 / (prof.total_instructions as f64);
                writeln!(out, "  {name}: {count} ({pct:.1}%)")?;
            }
        }
        writeln!(out, "Top PCs:")?;
        for (pc, count) in prof.top_pcs(10) {
            let pct = (count as f64) * 100.0 / (prof.total_instructions as f64);
            if let Some(loc) = symbols.and_then(|sym| sym.format_location(pc)) {
                writeln!(out, "  PC {pc} ({loc}): {count} ({pct:.1}%)")?;
            } else {
                writeln!(out, "  PC {pc}: {count} ({pct:.1}%)")?;
            }
        }
    }
    Ok(())
}

fn write_trace(out: &mut dyn Write, vm: &Vm, symbols: Option<&SymbolMap>) -> io::Result<()> {
    let events = vm.trace_events();
    writeln!(
        out,
        "Trace (showing {} of {} instructions):",
        events.len(),
        vm.trace_total()
    )?;
    for ev in events {
        if let Some(loc) = symbols.and_then(|sym| sym.format_location(ev.pc)) {
            writeln!(
                out,
                "  [{}] C{} PC={} ({loc}) {}",
                ev.step,
                ev.controller_id,
                ev.pc,
                ev.opcode.spec().mnemonic
            )?;
        } else {
            writeln!(
                out,
                "  [{}] C{} PC={} {}",
                ev.step,
                ev.controller_id,
                ev.pc,
                ev.opcode.spec().mnemonic
            )?;
        }
    }
    Ok(())
}

fn write_memory_view(
    out: &mut dyn Write,
    err: Option<&mut dyn Write>,
    vm: &Vm,
    address: i128,
    length: usize,
) -> io::Result<bool> {
    match vm.inspect_memory(address, length) {
        Ok(trits) => {
            let end = address + length as i128 - 1;
            let sequence: String = trit_chars(&trits).collect();
            write!(out, "Memory [{address}..={end}]: {sequence}")?;
            if let Ok(value) = decode_balanced_int(&trits) {
                write!(out, " (value={value})")?;
            }
            writeln!(out)?;
            Ok(true)
        }
        Err(error) => {
            if let Some(target) = err {
                writeln!(target, "btvm: --memory {address}:{length}: {error}")?;
            } else {
                writeln!(out, "btvm: --memory {address}:{length}: {error}")?;
            }
            Ok(false)
        }
    }
}

fn looks_like_option(arg: &OsStr) -> bool {
    arg.as_encoded_bytes().starts_with(b"-")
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

fn exec_number(state: ExecState) -> &'static str {
    match state {
        ExecState::Faulted => "-1",
        ExecState::Halted => "0",
        ExecState::Running => "+1",
    }
}

fn write_fault(out: &mut dyn Write, fault: &Fault, symbols: Option<&SymbolMap>) -> io::Result<()> {
    write!(out, "Fault={:?} at PC={}", fault.kind, fault.pc)?;
    if let Some(loc) = symbols.and_then(|sym| sym.format_location(fault.pc)) {
        write!(out, " ({loc})")?;
    }
    match fault.detail {
        Some(FaultDetail::Address(value)) => write!(out, " address={value}"),
        Some(FaultDetail::ElementIndex(value)) => write!(out, " element index={value}"),
        Some(FaultDetail::TrapCode(value)) => write!(out, " trap code={value}"),
        None => Ok(()),
    }
}

fn file_error(action: &str, path: &Path, error: io::Error) -> String {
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
    let command = Command::parse(&first)?;
    let rest: Vec<_> = args.collect();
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
        .map(|options| CliAction::Run(command, options))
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
            match command.execute(options, stdin, out, err, live_stdio) {
                Ok(status) => status,
                Err(error) => {
                    let _ = writeln!(err, "btvm: {error}");
                    1
                }
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            let path = std::env::temp_dir().join(format!(
                "btvm-cli-{}-{}",
                std::process::id(),
                time.as_nanos()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn invoke<I, S>(args: I) -> (i32, String, String)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let status = run_args(args, &mut out, &mut err);
        (
            status,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn run_prints_diagnostics_and_multiple_memory_views() {
        let directory = TempDir::new();
        let image = directory.0.join("program.tef");
        let bytes = tasm::assemble_to_bytes(
            ".entry 0\n.segment code, 0, rx\nFILL [value], 12, 1\nHALT\n\
             .segment result, -27, rw\nvalue: .reserve 27\n\
             .segment hidden, 100, none\n.trits \"+-\"",
        )
        .unwrap();
        fs::write(&image, bytes).unwrap();

        let (status, out, err) = invoke([
            "run".as_ref(),
            "--memory".as_ref(),
            "-27:27".as_ref(),
            image.as_os_str(),
            "--memory".as_ref(),
            "100:2".as_ref(),
        ]);
        assert_eq!(status, 0, "{err}");
        assert!(err.is_empty());
        assert!(out.contains("PC=72\nEXEC=0 (Halted)\n"));
        assert!(out.contains(&format!(
            "Memory [-27..=-1]: 0++{} (value=12)",
            "0".repeat(24)
        )));
        assert!(out.contains("Memory [100..=101]: +- (value=-2)"));

        let (status, out, err) = invoke([
            "run".as_ref(),
            image.as_os_str(),
            "--memory".as_ref(),
            "200:1".as_ref(),
            "--memory".as_ref(),
            "100:2".as_ref(),
        ]);
        assert_eq!(status, 1);
        assert!(err.contains("--memory 200:1"), "{err}");
        assert!(out.contains("Memory [100..=101]: +- (value=-2)"));
    }

    #[test]
    fn help_usage_errors_and_runtime_failures_return_status_codes() {
        for args in [vec!["--help"], vec!["run", "any.tef", "--help"]] {
            let (status, out, err) = invoke(args);
            assert_eq!(status, 0, "{err}");
            assert!(
                out.contains("btvm run") && out.contains("--memory") && out.contains("--profile")
            );
            assert!(!out.contains("btvm assemble"));
        }
        for args in [
            vec![],
            vec!["unknown"],
            vec!["assemble", "input.tasm", "-o", "out.tef"],
            vec!["disassemble", "input.tef", "-o", "out.tasm"],
            vec!["run", "input.tef", "-o", "out"],
            vec!["run", "input.tef", "--memory"],
            vec!["run", "input.tef", "--memory", "one:3"],
            vec!["run", "input.tef", "--memory", "1:0"],
            vec!["run", "input.tef", "--memory", "1:-2"],
            vec!["run", "input.tef", "--dir"],
            vec!["run", "input.tef", "--ro-dir"],
            vec!["run", "a.tef", "b.tef"],
        ] {
            let (status, out, err) = invoke(args);
            assert_eq!(status, 2, "{err}");
            assert!(out.is_empty());
            assert!(err.contains("Usage:"));
        }

        let directory = TempDir::new();
        let output = directory.0.join("bad.tef");
        let run = || invoke(["run".as_ref(), output.as_os_str()]);
        let (status, _, err) = run();
        assert_eq!(status, 1);
        assert!(err.contains("could not read"), "{err}");

        fs::write(&output, [121]).unwrap();
        let (status, _, err) = run();
        assert_eq!(status, 1);
        assert!(err.contains("truncated TEF"), "{err}");

        for (instruction, detail) in [
            ("TRAP -7", "SoftwareTrap at PC=0 trap code=-7"),
            (
                "DIV.1 [100], [101], [102], 1",
                "DivisionByZero at PC=0 element index=0",
            ),
            ("JMP 1000", "UnmappedMemory at PC=1000 address=1000"),
        ] {
            let bytes = tasm::assemble_to_bytes(&format!(
                ".entry 0\n.segment code, 0, rx\n{instruction}\n\
                 .segment data, 100, rw\n.reserve 3"
            ))
            .unwrap();
            fs::write(&output, bytes).unwrap();
            let (status, out, err) = run();
            assert_eq!(status, 1);
            assert!(err.is_empty(), "{err}");
            assert!(out.contains("EXEC=-1 (Faulted)"), "{out}");
            assert!(out.contains(&format!("Fault={detail}")), "{out}");
        }
    }

    #[test]
    fn run_with_profile_reports_counts_to_stderr_without_polluting_stdout() {
        let directory = TempDir::new();
        let tef_path = directory.0.join("prof.tef");
        let bytes = tasm::assemble_to_bytes(
            ".entry 0\n\
             .segment code, 0, rx\n\
             FILL.27 [req], 10, 1\n\
             FILL.27 [req+27], 1, 1\n\
             FILL.27 [req+54], msg, 1\n\
             FILL.27 [req+81], 9, 1\n\
             FILL.27 [req+108], 0, 1\n\
             SYSCALL [req], [req]\n\
             FILL.27 [req], 0, 1\n\
             FILL.27 [req+27], 0, 1\n\
             SYSCALL [req], [req]\n\
             HALT\n\
             .segment ro, 2000, r\n\
             msg: .utf8 \"guest-ok\\n\"\n\
             .segment data, 4000, rw\n\
             req: .reserve 135\n",
        )
        .unwrap();
        fs::write(&tef_path, bytes).unwrap();

        let (status, out, err) = invoke([
            "run".as_ref(),
            tef_path.as_os_str(),
            "--schedule".as_ref(),
            "parallel".as_ref(),
            "--profile".as_ref(),
        ]);
        assert_eq!(status, 0, "{err}");
        assert_eq!(out, "guest-ok\n");
        assert!(err.contains("Profile: instructions=9,"), "{err}");
        assert!(err.contains("syscalls=2,"), "{err}");
        assert!(err.contains("Top opcodes:"), "{err}");
        assert!(err.contains("FILL: 7"), "{err}");
        assert!(err.contains("SYSCALL: 2"), "{err}");
        assert!(err.contains("Top PCs:"), "{err}");
    }

    #[test]
    fn help_version_symbols_trace_and_max_steps_work() {
        for args in [vec!["-h"], vec!["run", "any.tef", "-h"]] {
            let (status, out, err) = invoke(args);
            assert_eq!(status, 0, "{err}");
            assert!(out.contains("--symbols") && out.contains("--max-steps"));
            assert!(err.is_empty());
        }
        for args in [vec!["--version"], vec!["-V"], vec!["run", "any.tef", "-V"]] {
            let (status, out, err) = invoke(args);
            assert_eq!(status, 0, "{err}");
            assert_eq!(out, format!("btvm {}\n", env!("CARGO_PKG_VERSION")));
            assert!(err.is_empty());
        }
        for args in [
            vec!["run", "a.tef", "--symbols"],
            vec!["run", "a.tef", "--trace-limit", "0"],
            vec!["run", "a.tef", "--max-steps", "0"],
            vec!["run", "a.tef", "--max-steps", "nope"],
        ] {
            let (status, out, err) = invoke(args);
            assert_eq!(status, 2, "{err}");
            assert!(out.is_empty());
            assert!(err.contains("Usage:"));
        }

        let directory = TempDir::new();
        let tef_path = directory.0.join("traced.tef");
        let map_path = directory.0.join("traced.map");
        let (bytes, map) = tasm::assemble_to_bytes_with_map(
            ".entry 0\n\
             .segment code, 0, rx\n\
             ; demo.tril:10\n\
             __fn_main:\n\
             __fn_main_bb0:\n\
             FILL.27 [req], 10, 1\n\
             FILL.27 [req+27], 1, 1\n\
             FILL.27 [req+54], msg, 1\n\
             FILL.27 [req+81], 4, 1\n\
             FILL.27 [req+108], 0, 1\n\
             SYSCALL [req], [req]\n\
             ; demo.tril:12\n\
             HALT\n\
             .segment ro, 2000, r\n\
             msg: .utf8 \"ok!\\n\"\n\
             .segment data, 4000, rw\n\
             req: .reserve 135\n",
        )
        .unwrap();
        fs::write(&tef_path, bytes).unwrap();
        fs::write(&map_path, map).unwrap();

        let (status, out, err) = invoke([
            "run".as_ref(),
            tef_path.as_os_str(),
            "--symbols".as_ref(),
            map_path.as_os_str(),
            "--profile".as_ref(),
            "--trace-limit".as_ref(),
            "3".as_ref(),
        ]);
        assert_eq!(status, 0, "{err}");
        assert_eq!(out, "ok!\n");
        assert!(err.contains("Top functions:\n  __fn_main: 7"), "{err}");
        assert!(err.contains("(__fn_main"), "{err}");
        assert!(err.contains("@ demo.tril:10"), "{err}");
        assert!(
            err.contains("Trace (showing 3 of 7 instructions):"),
            "{err}"
        );
        assert!(
            err.contains("  [1] C0 PC=0 (__fn_main @ demo.tril:10) FILL"),
            "{err}"
        );

        // Infinite loop stopped cleanly by --max-steps
        let loop_tef = directory.0.join("loop.tef");
        let loop_bytes =
            tasm::assemble_to_bytes(".entry 0\n.segment code, 0, rx\nloop: JMP rel(0)\n").unwrap();
        fs::write(&loop_tef, loop_bytes).unwrap();
        let (status, _, err) = invoke([
            "run".as_ref(),
            loop_tef.as_os_str(),
            "--max-steps".as_ref(),
            "5".as_ref(),
        ]);
        assert_eq!(status, 1);
        assert!(
            err.contains("step limit exceeded after 5 instructions"),
            "{err}"
        );

        // Symbolicated fault reporting
        let fault_tef = directory.0.join("fault.tef");
        let fault_map = directory.0.join("fault.map");
        let (f_bytes, f_map) = tasm::assemble_to_bytes_with_map(
            ".entry 0\n.segment code, 0, rx\n; err.tril:42\n__fn_fail:\n    TRAP -5\n",
        )
        .unwrap();
        fs::write(&fault_tef, f_bytes).unwrap();
        fs::write(&fault_map, f_map).unwrap();
        let (status, out, _) = invoke([
            "run".as_ref(),
            fault_tef.as_os_str(),
            "--symbols".as_ref(),
            fault_map.as_os_str(),
        ]);
        assert_eq!(status, 1);
        assert!(
            out.contains("Fault=SoftwareTrap at PC=0 (__fn_fail @ err.tril:42) trap code=-5"),
            "{out}"
        );
    }

    #[test]
    fn tril_example_end_to_end_symbolicated_profile_and_trace() {
        let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/tril/expr_eval.tril");
        let (bytes, map) = tril::compile_file_to_tef_bytes_with_map(&example).unwrap();
        let directory = TempDir::new();
        let tef_path = directory.0.join("expr_eval.tef");
        let map_path = directory.0.join("expr_eval.map");
        fs::write(&tef_path, bytes).unwrap();
        fs::write(&map_path, map).unwrap();

        let (status, out, err) = invoke([
            "run".as_ref(),
            tef_path.as_os_str(),
            "--symbols".as_ref(),
            map_path.as_os_str(),
            "--profile".as_ref(),
            "--trace-limit".as_ref(),
            "25".as_ref(),
        ]);
        assert_eq!(status, 0, "{err}");
        assert!(
            out.contains("a=7(0t+-+) b=34(0t++-+) c=24(0t+0-0) d=-12(0t--0)"),
            "{out}"
        );
        assert!(!out.contains("Top functions:"));
        assert!(err.contains("Top functions:"), "{err}");
        assert!(err.contains("__fn_"), "{err}");
        assert!(err.contains(".tril:"), "{err}");
        assert!(err.contains("Trace (showing 25 of "), "{err}");
    }
}
