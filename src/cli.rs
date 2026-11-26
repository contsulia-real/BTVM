//! Command-line entry points for the BTVM toolchain.

use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::assembler::assemble_to_bytes;
use crate::core::decode_balanced_int;
use crate::disassembler::{disassemble_bytes, trit_chars};
use crate::host::{MountedDir, StdHost};
use crate::tef::TefProgram;
use crate::vm::{ExecState, Fault, FaultDetail, ScheduleMode, Vm};

const HELP: &str = "\
Usage:
  btvm assemble <input.tasm> -o <output.tef>
  btvm disassemble <input.tef> -o <output.tasm>
  btvm run <input.tef> [--schedule <round-robin|parallel>] [--dir <path>]... [--ro-dir <path>]... [--memory <address>:<length>]... [-- <prog_args>...]
  btvm --help
";

enum Command {
    Assemble,
    Disassemble,
    Run,
}

struct Options {
    input: PathBuf,
    output: Option<PathBuf>,
    memory: Vec<(i128, usize)>,
    schedule: ScheduleMode,
    dirs: Vec<(PathBuf, bool)>,
    prog_args: Vec<String>,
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

impl Command {
    fn parse(arg: &OsStr) -> Result<Self, String> {
        match arg.to_str() {
            Some("assemble") => Ok(Self::Assemble),
            Some("disassemble") => Ok(Self::Disassemble),
            Some("run") => Ok(Self::Run),
            _ => Err(format!("unknown command '{}'", arg.to_string_lossy())),
        }
    }

    fn options(&self, mut args: impl Iterator<Item = OsString>) -> Result<Options, String> {
        let mut input = None;
        let mut output = None;
        let mut memory = Vec::new();
        let mut schedule = None;
        let mut dirs = Vec::new();
        let mut prog_args = Vec::new();
        while let Some(arg) = args.next() {
            if matches!(self, Self::Run) && arg == "--" {
                for rest in args {
                    let utf8 = rest
                        .into_string()
                        .map_err(|_| "program arguments must be valid UTF-8".to_string())?;
                    prog_args.push(utf8);
                }
                break;
            }
            match arg.to_str() {
                Some("-o") if !matches!(self, Self::Run) => {
                    if output.is_some() {
                        return Err("-o can only be specified once".into());
                    }
                    let path = args
                        .next()
                        .filter(|path| !looks_like_option(path))
                        .ok_or("-o requires an output file")?;
                    output = Some(PathBuf::from(path));
                }
                Some("--memory") if matches!(self, Self::Run) => {
                    let range = args.next().ok_or("--memory requires <address>:<length>")?;
                    memory.push(parse_range(&range)?);
                }
                Some("--dir") if matches!(self, Self::Run) => {
                    let path = args
                        .next()
                        .filter(|path| !looks_like_option(path))
                        .ok_or("--dir requires a directory path")?;
                    dirs.push((PathBuf::from(path), false));
                }
                Some("--ro-dir") if matches!(self, Self::Run) => {
                    let path = args
                        .next()
                        .filter(|path| !looks_like_option(path))
                        .ok_or("--ro-dir requires a directory path")?;
                    dirs.push((PathBuf::from(path), true));
                }
                Some("--schedule") if matches!(self, Self::Run) => {
                    if schedule.is_some() {
                        return Err("--schedule can only be specified once".into());
                    }
                    schedule = Some(match args.next().as_deref().and_then(OsStr::to_str) {
                        Some("round-robin") => ScheduleMode::RoundRobin,
                        Some("parallel") => ScheduleMode::BankParallel,
                        _ => return Err("--schedule requires <round-robin|parallel>".into()),
                    });
                }
                _ if looks_like_option(&arg) => {
                    return Err(format!("unknown option '{}'", arg.to_string_lossy()));
                }
                _ if input.is_some() => return Err("expected exactly one input file".into()),
                _ => input = Some(PathBuf::from(arg)),
            }
        }
        let input = input.ok_or("missing input file")?;
        if !matches!(self, Self::Run) && output.is_none() {
            return Err("missing -o <output file>".into());
        }
        Ok(Options {
            input,
            output,
            memory,
            schedule: schedule.unwrap_or_default(),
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
            output,
            memory,
            schedule,
            dirs,
            prog_args,
        } = options;
        match self {
            Self::Assemble => {
                let source =
                    fs::read_to_string(&input).map_err(|e| file_error("read", &input, e))?;
                let bytes = assemble_to_bytes(&source)?;
                write_file(&output.unwrap(), bytes)?;
            }
            Self::Disassemble => {
                let source = disassemble_bytes(&read_file(&input)?)?;
                write_file(&output.unwrap(), source)?;
            }
            Self::Run => {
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
                        write_diagnostics(err, &vm, state)?;
                    }
                    for (address, length) in memory {
                        if !write_memory_view(err, None, &vm, address, length)? {
                            memory_failed = true;
                        }
                    }
                } else {
                    write_diagnostics(out, &vm, state)?;
                    for (address, length) in memory {
                        if !write_memory_view(out, Some(err), &vm, address, length)? {
                            memory_failed = true;
                        }
                    }
                }
                if let Some(code) = vm.exit_code() {
                    if code == 0 {
                        return Ok(0);
                    }
                    let mapped = (code & 0xFF) as i32;
                    return Ok(if mapped == 0 { 1 } else { mapped });
                }
                return Ok(i32::from(vm.any_faulted() || memory_failed));
            }
        }
        Ok(0)
    }
}

fn write_diagnostics(out: &mut dyn Write, vm: &Vm, state: ExecState) -> io::Result<()> {
    writeln!(out, "PC={}", vm.pc())?;
    writeln!(out, "EXEC={} ({state:?})", exec_number(state))?;
    if let Some(code) = vm.exit_code() {
        writeln!(out, "ExitCode={code}")?;
    }
    if let Some(fault) = vm.fault() {
        write_fault(out, fault)?;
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
                write_fault(out, fault)?;
            }
            writeln!(out)?;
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

fn write_fault(out: &mut dyn Write, fault: &Fault) -> io::Result<()> {
    write!(out, "Fault={:?} at PC={}", fault.kind, fault.pc)?;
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

fn write_file(path: &Path, data: impl AsRef<[u8]>) -> Result<(), String> {
    fs::write(path, data).map_err(|error| file_error("write", path, error))
}

fn parse_cli<I, S>(args: I) -> Result<Option<(Command, Options)>, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut args = args.into_iter().map(|arg| arg.as_ref().to_owned());
    let Some(first) = args.next() else {
        return Err(String::new());
    };
    if first == "--help" {
        return Ok(None);
    }
    let command = Command::parse(&first)?;
    let rest: Vec<_> = args.collect();
    let check_help_until = if matches!(command, Command::Run) {
        rest.iter()
            .position(|arg| arg == "--")
            .unwrap_or(rest.len())
    } else {
        rest.len()
    };
    if rest[..check_help_until].iter().any(|arg| arg == "--help") {
        return Ok(None);
    }
    command
        .options(rest.into_iter())
        .map(|options| Some((command, options)))
}

/// Runs the CLI binary connected directly to host `stdin`/`stdout`/`stderr`.
pub fn run_cli<I, S>(args: I) -> i32
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut out = io::stdout();
    let mut err = io::stderr();
    match parse_cli(args) {
        Ok(None) => i32::from(out.write_all(HELP.as_bytes()).is_err()),
        Ok(Some((command, options))) => {
            match command.execute(options, None, &mut out, &mut err, true) {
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
    match parse_cli(args) {
        Ok(None) => i32::from(out.write_all(HELP.as_bytes()).is_err()),
        Ok(Some((command, options))) => {
            match command.execute(options, Some(stdin), out, err, false) {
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
    fn assemble_disassemble_and_run_with_multiple_memory_views() {
        let directory = TempDir::new();
        let source = directory.0.join("source file.tasm");
        let image = directory.0.join("program.tef");
        let disassembled = directory.0.join("output.tasm");
        let round_trip = directory.0.join("round-trip.tef");
        fs::write(
            &source,
            ".entry 0\n.segment code, 0, rx\nFILL [value], 12, 1\nHALT\n\
             .segment result, -27, rw\nvalue: .reserve 27\n\
             .segment hidden, 100, none\n.trits \"+-\"",
        )
        .unwrap();
        let (status, _, err) = invoke([
            "assemble".as_ref(),
            source.as_os_str(),
            "-o".as_ref(),
            image.as_os_str(),
        ]);
        assert_eq!(status, 0, "{err}");
        let (status, _, err) = invoke([
            "disassemble".as_ref(),
            "-o".as_ref(),
            disassembled.as_os_str(),
            image.as_os_str(),
        ]);
        assert_eq!(status, 0, "{err}");
        assert!(fs::read_to_string(&disassembled)
            .unwrap()
            .contains("FILL.27 [abs27(-27)], 12, q9(1)"));
        let (status, _, err) = invoke([
            "assemble".as_ref(),
            "-o".as_ref(),
            round_trip.as_os_str(),
            disassembled.as_os_str(),
        ]);
        assert_eq!(status, 0, "{err}");
        assert_eq!(fs::read(&round_trip).unwrap(), fs::read(&image).unwrap());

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
        for args in [
            vec!["--help"],
            vec!["disassemble", "--help"],
            vec!["run", "any.tef", "--help"],
        ] {
            let (status, out, err) = invoke(args);
            assert_eq!(status, 0, "{err}");
            assert!(out.contains("btvm assemble") && out.contains("--memory"));
        }
        for args in [
            vec![],
            vec!["unknown"],
            vec!["assemble", "input.tasm"],
            vec!["assemble", "input.tasm", "-o"],
            vec!["disassemble", "-o", "a.tasm", "-o", "b.tasm", "input.tef"],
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
        let source = directory.0.join("bad.tasm");
        let output = directory.0.join("bad.tef");
        let run = || invoke(["run".as_ref(), output.as_os_str()]);
        let (status, _, err) = run();
        assert_eq!(status, 1);
        assert!(err.contains("could not read"), "{err}");

        fs::write(&source, ".entry PC").unwrap();
        let (status, _, err) = invoke([
            "assemble".as_ref(),
            source.as_os_str(),
            "-o".as_ref(),
            output.as_os_str(),
        ]);
        assert_eq!(status, 1);
        assert!(err.contains("line 1"), "{err}");
        assert!(!output.exists());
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
            let bytes = assemble_to_bytes(&format!(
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
}
