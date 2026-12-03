//! Command-line entry points for the `tasm` TASM/TEF assembler and disassembler.

use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::assembler::{assemble_to_bytes, assemble_to_bytes_with_map};
use crate::disassembler::disassemble_bytes;
use crate::tlib::TlibArchive;
use btvm::dyna::{DYNA_VERSION, DynaImage};
use btvm::pkg_meta::{DynaImport, DynaNeed, PackageMeta};
use btvm::tef::TefProgram;

const VERSION: &str = concat!("tasm ", env!("CARGO_PKG_VERSION"), "\n");

const HELP: &str = "\
Usage:
  tasm <input.tasm> -o <output.tef> [--emit-map <output.map>]
  tasm -d <input.tef> -o <output.tasm>
  tasm --disassemble <input.tef> -o <output.tasm>
  tasm --inspect <input.tef|input.tlib|input.dyna>
  tasm --help | -h
  tasm --version | -V
";

enum Mode {
    Assemble { emit_map: Option<PathBuf> },
    Disassemble,
    Inspect,
}

struct Options {
    mode: Mode,
    input: PathBuf,
    output: Option<PathBuf>,
}

enum Action {
    Help,
    Version,
    Run(Options),
}

fn looks_like_option(arg: &OsStr) -> bool {
    arg.as_encoded_bytes().starts_with(b"-")
}

fn file_error(action: &str, path: &Path, error: io::Error) -> String {
    format!("could not {action} '{}': {error}", path.display())
}

fn parse_cli<I, S>(args: I) -> Result<Action, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args: Vec<OsString> = args
        .into_iter()
        .map(|arg| arg.as_ref().to_owned())
        .collect();
    if args.is_empty() {
        return Err(String::new());
    }
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        return Ok(Action::Help);
    }
    if args.iter().any(|arg| arg == "--version" || arg == "-V") {
        return Ok(Action::Version);
    }

    let mut disassemble = false;
    let mut inspect = false;
    let mut emit_map = None;
    let mut input = None;
    let mut output = None;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.to_str() {
            Some("-d" | "--disassemble") => {
                if disassemble {
                    return Err("-d/--disassemble can only be specified once".into());
                }
                disassemble = true;
            }
            Some("--inspect") => {
                if inspect {
                    return Err("--inspect can only be specified once".into());
                }
                inspect = true;
            }
            Some("--emit-map") => {
                if emit_map.is_some() {
                    return Err("--emit-map can only be specified once".into());
                }
                let path = iter
                    .next()
                    .filter(|path| !looks_like_option(path))
                    .ok_or("--emit-map requires a map file")?;
                emit_map = Some(PathBuf::from(path));
            }
            Some("-o") => {
                if output.is_some() {
                    return Err("-o can only be specified once".into());
                }
                let path = iter
                    .next()
                    .filter(|path| !looks_like_option(path))
                    .ok_or("-o requires an output file")?;
                output = Some(PathBuf::from(path));
            }
            _ if looks_like_option(&arg) => {
                return Err(format!("unknown option '{}'", arg.to_string_lossy()));
            }
            _ if input.is_some() => return Err("expected exactly one input file".into()),
            _ => input = Some(PathBuf::from(arg)),
        }
    }

    if inspect && disassemble {
        return Err("--inspect cannot be combined with -d/--disassemble".into());
    }
    if inspect && emit_map.is_some() {
        return Err("--inspect cannot be combined with --emit-map".into());
    }
    if inspect && output.is_some() {
        return Err("--inspect does not accept -o".into());
    }
    if disassemble && emit_map.is_some() {
        return Err("--emit-map cannot be combined with -d/--disassemble".into());
    }

    let input = input.ok_or("missing input file")?;
    let mode = if inspect {
        Mode::Inspect
    } else if disassemble {
        if output.is_none() {
            return Err("missing -o <output file>".into());
        }
        Mode::Disassemble
    } else {
        if output.is_none() {
            return Err("missing -o <output file>".into());
        }
        Mode::Assemble { emit_map }
    };

    Ok(Action::Run(Options {
        mode,
        input,
        output,
    }))
}

fn execute(options: Options, out: &mut dyn Write) -> Result<(), Box<dyn Error>> {
    match options.mode {
        Mode::Disassemble => {
            let output = options.output.expect("checked in parse_cli");
            let bytes =
                fs::read(&options.input).map_err(|e| file_error("read", &options.input, e))?;
            let source = disassemble_bytes(&bytes)?;
            fs::write(&output, source).map_err(|e| file_error("write", &output, e))?;
        }
        Mode::Assemble { emit_map } => {
            let output = options.output.expect("checked in parse_cli");
            let source = fs::read_to_string(&options.input)
                .map_err(|e| file_error("read", &options.input, e))?;
            if let Some(map_path) = emit_map {
                let (bytes, map) = assemble_to_bytes_with_map(&source)?;
                fs::write(&output, bytes).map_err(|e| file_error("write", &output, e))?;
                fs::write(&map_path, map).map_err(|e| file_error("write", &map_path, e))?;
            } else {
                let bytes = assemble_to_bytes(&source)?;
                fs::write(&output, bytes).map_err(|e| file_error("write", &output, e))?;
            }
        }
        Mode::Inspect => {
            let bytes =
                fs::read(&options.input).map_err(|e| file_error("read", &options.input, e))?;
            if DynaImage::is_dyna_bytes(&bytes) {
                let image = DynaImage::from_bytes(&bytes)?;
                writeln!(out, "DYNA v{DYNA_VERSION}")?;
                writeln!(out, "File size: {} bytes", bytes.len())?;
                write_pkg_meta(out, &image.meta)?;
                writeln!(out, "Segments: {}", image.segments.len())?;
                for (idx, seg) in image.segments.iter().enumerate() {
                    writeln!(
                        out,
                        "  [{idx}] rel_addr={} size={} init={} perms={}{}{}",
                        seg.rel_addr,
                        seg.memory_size,
                        seg.data.len(),
                        if seg.perms.read { 'r' } else { '-' },
                        if seg.perms.write { 'w' } else { '-' },
                        if seg.perms.exec { 'x' } else { '-' },
                    )?;
                }
                writeln!(out, "Exports: {}", image.exports.len())?;
                for exp in &image.exports {
                    writeln!(
                        out,
                        "  {} seg={} off={} abi={}",
                        exp.name, exp.seg_idx, exp.offset, exp.abi_fingerprint
                    )?;
                }
                write_dyna_tables(out, &image.dyna_needs, &image.dyna_imports)?;
                writeln!(out, "Relocs: {}", image.relocs.len())?;
                writeln!(out, "Stubs: {}", image.stubs.len())?;
                writeln!(
                    out,
                    "Hooks: init={} fini={}",
                    image.init.is_some(),
                    image.fini.is_some()
                )?;
                return Ok(());
            }
            if TlibArchive::is_tlib_bytes(&bytes) {
                let archive = TlibArchive::from_bytes(&bytes)?;
                writeln!(out, "TLIB v{}", archive.format_version())?;
                writeln!(out, "File size: {} bytes", bytes.len())?;
                write_pkg_meta(out, &archive.meta)?;
                writeln!(out, "Sections: {}", archive.sections.len())?;
                for (idx, sec) in archive.sections.iter().enumerate() {
                    writeln!(
                        out,
                        "  [{idx}] name={} kind={} size={} init={}",
                        sec.name,
                        sec.kind.tag_str(),
                        sec.memory_size,
                        sec.data.len()
                    )?;
                }
                writeln!(out, "Exports: {}", archive.exports.len())?;
                for exp in &archive.exports {
                    writeln!(
                        out,
                        "  {} sec={} off={} abi={}",
                        exp.name, exp.section, exp.offset, exp.abi_fingerprint
                    )?;
                }
                writeln!(out, "Imports: {}", archive.imports.len())?;
                writeln!(out, "Dynamic Needs: {}", archive.dyna_needs.len())?;
                for (idx, need) in archive.dyna_needs.iter().enumerate() {
                    writeln!(
                        out,
                        "  [{idx}] {} {} [{}]",
                        need.name,
                        need.version_req,
                        need.preferred_hash.short_hex()
                    )?;
                }
                writeln!(out, "Dynamic Imports: {}", archive.dyna_imports.len())?;
                for imp in &archive.dyna_imports {
                    writeln!(
                        out,
                        "  {} (need={} abi={} sec={} off={})",
                        imp.symbol, imp.need_idx, imp.abi_fingerprint, imp.section, imp.offset
                    )?;
                }
                writeln!(out, "Relocs: {}", archive.relocs.len())?;
                writeln!(out, "Stubs: {}", archive.stubs.len())?;
                return Ok(());
            }
            let program = TefProgram::from_bytes(&bytes)?;
            writeln!(out, "TEF v{}", program.format_version())?;
            writeln!(out, "File size: {} bytes", bytes.len())?;
            if let Some(meta) = &program.meta {
                write_pkg_meta(out, meta)?;
            }
            writeln!(out, "Entry PC: {}", program.entry)?;
            writeln!(out, "Segments: {}", program.segments.len())?;
            for (idx, seg) in program.segments.iter().enumerate() {
                writeln!(
                    out,
                    "  [{idx}] addr={} size={} init={} perms={}{}{}",
                    seg.address,
                    seg.memory_size,
                    seg.data.len(),
                    if seg.perms.read { 'r' } else { '-' },
                    if seg.perms.write { 'w' } else { '-' },
                    if seg.perms.exec { 'x' } else { '-' },
                )?;
            }
            write_dyna_tables(out, &program.dyna_needs, &program.dyna_imports)?;
        }
    }
    Ok(())
}

fn write_pkg_meta(out: &mut (impl Write + ?Sized), meta: &PackageMeta) -> io::Result<()> {
    writeln!(
        out,
        "Package: {} v{} (sha256:{})",
        meta.name,
        meta.version,
        meta.content_hash.short_hex()
    )
}

fn write_dyna_tables(
    out: &mut (impl Write + ?Sized),
    needs: &[DynaNeed],
    imports: &[DynaImport],
) -> io::Result<()> {
    writeln!(out, "Dynamic Needs: {}", needs.len())?;
    for (idx, need) in needs.iter().enumerate() {
        writeln!(
            out,
            "  [{idx}] {} {} [{}]",
            need.name,
            need.version_req,
            need.preferred_hash.short_hex()
        )?;
    }
    writeln!(out, "Dynamic Imports: {}", imports.len())?;
    for imp in imports {
        writeln!(
            out,
            "  {} (need={} abi={} seg={} off={})",
            imp.symbol, imp.need_idx, imp.abi_fingerprint, imp.slot_seg_idx, imp.slot_offset
        )?;
    }
    Ok(())
}

/// Runs the `tasm` CLI binary connected directly to host `stdout`/`stderr`.
pub fn run_cli<I, S>(args: I) -> i32
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut out = io::stdout();
    let mut err = io::stderr();
    run_args(args, &mut out, &mut err)
}

/// Runs with command-line arguments after the executable name.
/// Returns 0 on success, 1 on assembly/disassembly or I/O failure, and 2 on usage errors.
pub fn run_args<I, S>(args: I, out: &mut dyn Write, err: &mut dyn Write) -> i32
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    match parse_cli(args) {
        Ok(Action::Help) => i32::from(out.write_all(HELP.as_bytes()).is_err()),
        Ok(Action::Version) => i32::from(out.write_all(VERSION.as_bytes()).is_err()),
        Ok(Action::Run(options)) => match execute(options, out) {
            Ok(()) => 0,
            Err(error) => {
                let _ = writeln!(err, "tasm: {error}");
                1
            }
        },
        Err(error) => {
            if error.is_empty() {
                let _ = err.write_all(HELP.as_bytes());
            } else {
                let _ = writeln!(err, "tasm: {error}\n{HELP}");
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
                "tasm-cli-{}-{}",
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
    fn assemble_and_disassemble_round_trip_with_flexible_flag_order() {
        let directory = TempDir::new();
        let source = directory.0.join("source file.tasm");
        let image = directory.0.join("program.tef");
        let dis_short = directory.0.join("short.tasm");
        let dis_long = directory.0.join("long.tasm");
        let round_trip = directory.0.join("round-trip.tef");
        fs::write(
            &source,
            ".entry 0\n.segment code, 0, rx\nFILL [value], 12, 1\nHALT\n\
             .segment result, -27, rw\nvalue: .reserve 27\n\
             .segment hidden, 100, none\n.trits \"+-\"",
        )
        .unwrap();

        let (status, out, err) = invoke([source.as_os_str(), "-o".as_ref(), image.as_os_str()]);
        assert_eq!(status, 0, "{err}");
        assert!(out.is_empty());
        assert!(err.is_empty());

        let (status, _, err) = invoke([
            "-d".as_ref(),
            "-o".as_ref(),
            dis_short.as_os_str(),
            image.as_os_str(),
        ]);
        assert_eq!(status, 0, "{err}");

        let (status, _, err) = invoke([
            image.as_os_str(),
            "-o".as_ref(),
            dis_long.as_os_str(),
            "--disassemble".as_ref(),
        ]);
        assert_eq!(status, 0, "{err}");

        let short_text = fs::read_to_string(&dis_short).unwrap();
        let long_text = fs::read_to_string(&dis_long).unwrap();
        assert_eq!(short_text, long_text);
        assert!(short_text.contains("FILL.27 [abs27(-27)], 12, q9(1)"));

        let (status, _, err) =
            invoke(["-o".as_ref(), round_trip.as_os_str(), dis_short.as_os_str()]);
        assert_eq!(status, 0, "{err}");
        assert_eq!(fs::read(&round_trip).unwrap(), fs::read(&image).unwrap());
    }

    #[test]
    fn help_usage_errors_and_processing_failures_return_expected_exit_codes() {
        for args in [
            vec!["--help"],
            vec!["-h"],
            vec!["-d", "--help"],
            vec!["program.tasm", "--help"],
        ] {
            let (status, out, err) = invoke(args);
            assert_eq!(status, 0, "{err}");
            assert!(out.contains("tasm <input.tasm> -o <output.tef>"));
            assert!(out.contains("--disassemble"));
            assert!(err.is_empty());
        }

        for args in [
            vec![],
            vec!["input.tasm"],
            vec!["-d", "input.tef"],
            vec!["-o", "out.tef"],
            vec!["input.tasm", "-o"],
            vec!["input.tasm", "-o", "-d"],
            vec!["input.tasm", "-o", "a.tef", "-o", "b.tef"],
            vec!["-d", "--disassemble", "input.tef", "-o", "out.tasm"],
            vec!["--unknown", "input.tasm", "-o", "out.tef"],
            vec!["a.tasm", "b.tasm", "-o", "out.tef"],
        ] {
            let (status, out, err) = invoke(args);
            assert_eq!(status, 2, "{err}");
            assert!(out.is_empty());
            assert!(err.contains("Usage:"));
        }

        let directory = TempDir::new();
        let missing = directory.0.join("missing.tasm");
        let bad_source = directory.0.join("bad.tasm");
        let bad_tef = directory.0.join("bad.tef");
        let output = directory.0.join("out.bin");

        let (status, _, err) = invoke([missing.as_os_str(), "-o".as_ref(), output.as_os_str()]);
        assert_eq!(status, 1);
        assert!(err.contains("could not read"), "{err}");
        assert!(!output.exists());

        fs::write(&bad_source, ".entry PC").unwrap();
        let (status, _, err) = invoke([bad_source.as_os_str(), "-o".as_ref(), output.as_os_str()]);
        assert_eq!(status, 1);
        assert!(err.contains("line 1"), "{err}");
        assert!(!output.exists());

        fs::write(&bad_tef, [121]).unwrap();
        let (status, _, err) = invoke([
            "-d".as_ref(),
            bad_tef.as_os_str(),
            "-o".as_ref(),
            output.as_os_str(),
        ]);
        assert_eq!(status, 1);
        assert!(err.contains("truncated TEF"), "{err}");
        assert!(!output.exists());
    }

    #[test]
    fn version_emit_map_and_inspect_work_and_reject_conflicts() {
        for flag in ["--version", "-V"] {
            let (status, out, err) = invoke([flag]);
            assert_eq!(status, 0, "{err}");
            assert_eq!(out, format!("tasm {}\n", env!("CARGO_PKG_VERSION")));
            assert!(err.is_empty());
        }

        let directory = TempDir::new();
        let source = directory.0.join("app.tasm");
        let tef = directory.0.join("app.tef");
        let map = directory.0.join("app.map");
        fs::write(
            &source,
            ".entry 0\n.segment code, 0, rx\n; app.tril:7\n__fn_main:\n    HALT\n\
             .segment data, 500, rw\nbuf: .reserve 9\n",
        )
        .unwrap();

        let (status, out, err) = invoke([
            source.as_os_str(),
            "-o".as_ref(),
            tef.as_os_str(),
            "--emit-map".as_ref(),
            map.as_os_str(),
        ]);
        assert_eq!(status, 0, "{err}");
        assert!(out.is_empty());
        let map_text = fs::read_to_string(&map).unwrap();
        assert!(map_text.contains("L 0 __fn_main\n"), "{map_text}");
        assert!(map_text.contains("S 0 app.tril:7\n"), "{map_text}");

        let (status, out, err) = invoke(["--inspect".as_ref(), tef.as_os_str()]);
        assert_eq!(status, 0, "{err}");
        assert!(err.is_empty());
        assert!(out.contains("TEF v1\n"), "{out}");
        assert!(out.contains("Entry PC: 0\n"), "{out}");
        assert!(out.contains("Segments: 2\n"), "{out}");
        assert!(out.contains("[0] addr=0 size="), "{out}");
        assert!(out.contains("perms=r-x\n"), "{out}");
        assert!(
            out.contains("[1] addr=500 size=9 init=0 perms=rw-\n"),
            "{out}"
        );

        for args in [
            vec!["--inspect", "-d", "a.tef"],
            vec!["--inspect", "a.tef", "-o", "b.txt"],
            vec!["--inspect", "a.tef", "--emit-map", "a.map"],
            vec!["-d", "a.tef", "-o", "a.tasm", "--emit-map", "a.map"],
            vec!["a.tasm", "-o", "a.tef", "--emit-map"],
        ] {
            let (status, out, err) = invoke(args);
            assert_eq!(status, 2, "{err}");
            assert!(out.is_empty());
            assert!(err.contains("Usage:"));
        }
    }
}
