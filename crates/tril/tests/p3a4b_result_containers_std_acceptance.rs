use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use btvm::core::H;
use btvm::host::{ClockId, Host, MemoryHost, OpenFlags, SeekWhence, Stat, SysError, Timestamp};
use btvm::vm::{ExecState, ScheduleMode, Vm};

fn execute(src: &str, expected: i64) {
    let tef = tril::compile_to_tef(src).unwrap_or_else(|err| panic!("{err}\n{src}"));
    for mode in [ScheduleMode::RoundRobin, ScheduleMode::BankParallel] {
        let mut vm = Vm::load(&tef).unwrap();
        vm.set_schedule_mode(mode);
        assert_eq!(vm.run(), ExecState::Halted);
        assert_eq!(vm.exit_code(), Some(expected));
    }
}

#[test]
fn projected_assignment_rechecks_root_after_rhs() {
    for op in ["=", "+="] {
        let src = format!(
            "struct Wrap {{ var r: i27, func drop(var self) -> unit {{}} }}
            func consume(move w: Wrap) -> i27 {{ return w.r }}
            func main() -> i27 {{ var w = Wrap {{ r: 4 }}; w.r {op} consume(move w); return 0 }}"
        );
        let err = tril::check(&src).unwrap_err().to_string();
        assert!(err.contains("was moved while evaluating"), "{err}");
    }
    let owned_src = "
        struct Res { val id: i27, func drop(var self) -> unit {} }
        struct Wrap { var r: Res }
        func replace_and_consume(move w: Wrap) -> Res { return Res { id: w.r.id + 1 } }
        func main() -> i27 {
            var w = Wrap { r: Res { id: 1 } }
            w.r = replace_and_consume(move w)
            return 0
        }
    ";
    let err = tril::check(owned_src).unwrap_err().to_string();
    assert!(err.contains("was moved while evaluating"), "{err}");
}

#[test]
fn condition_survives_temporary_drop() {
    execute(
        "struct Probe { var flag: bool
        func drop(var self) -> unit { self.flag = false }
    }
    func probe() -> Probe { return Probe { flag: true } }
    func main() -> i27 {
        var n = 0
        if probe().flag { n += 1 }
        while probe().flag { n += 2; break }
        return n
    }",
        3,
    );
}

#[test]
fn result_context_and_unit_variants() {
    execute(
        "func unit_ok() -> Result<unit, Error> { return Result<unit, Error>.Ok }
    func code(n: i27) -> Result<i27, Error> {
        unit_ok()?
        return if n > 0 { Ok(n) } else { Result.Err(Error { code: 7 }) }
    }
    func main() -> Result<i27, Error> {
        val n = code(31)?
        val extra = match code(0) { Result.Ok(x) -> x, Err(e) -> e.code }
        return Result<i27, Error>.Ok(n + extra)
    }",
        38,
    );
}

#[test]
fn try_unwinds_partial_construction_borrowed_temp_and_local() {
    execute(
        "var log: i27 = 0
    struct Res { val id: i27
        func drop(var self) -> unit { log = log * 10 + self.id }
    }
    struct Pair { val first: Res, val last: i27 }
    func inspect(r: Res) -> i27 { return r.id }
    func fail() -> Result<i27, Error> { return Err(Error { code: 9 }) }
    func work() -> Result<unit, Error> {
        val local = Res { id: 1 }
        val pair = Pair { first: Res { id: 2 }, last: inspect(Res { id: 3 }) + fail()? }
        return Ok
    }
    func main() -> i27 {
        return match work() { Ok -> -2, Result.Err(e) -> log + e.code }
    }",
        330,
    );
}

#[test]
fn string_bytes_ownership_and_formatting() {
    execute(
        r#"func main() -> i27 {
        val a = "é"
        val empty = ""
        if not empty.is_empty() or a.len() != 2 or a.cap() != -1 { return 1 }
        val b = a.concat("!")
        val c = b.clone()
        if b != c or b == a or c.data_addr() == b.data_addr() { return 2 }
        if c.byte_at(0) != 195 or c.byte_at(1) != 169 or c.byte_at(2) != 33 { return 3 }
        val view = unsafe { string.from_raw_parts(a.data_addr(), a.len(), -1) }
        if view != a { return 4 }
        if ((-42) to string) != "-42" or (0 to string) != "0" { return 5 }
        if (true to string) != "true" or (false to string) != "false" { return 6 }
        if (0t+ to string) != "0t+" { return 7 }
        return 42
    }"#,
        42,
    );
}

#[derive(Default)]
struct RecordedHostState {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    open_fds: BTreeSet<i64>,
    closed_fds: Vec<i64>,
    written_files: BTreeMap<String, Vec<u8>>,
}

struct RecordingHost {
    inner: MemoryHost,
    args: Vec<String>,
    state: Arc<Mutex<RecordedHostState>>,
    open_paths: BTreeMap<i64, String>,
}

impl RecordingHost {
    fn new(inner: MemoryHost) -> (Self, Arc<Mutex<RecordedHostState>>) {
        let args = inner.args().to_vec();
        let state = Arc::new(Mutex::new(RecordedHostState::default()));
        (
            Self {
                inner,
                args,
                state: Arc::clone(&state),
                open_paths: BTreeMap::new(),
            },
            state,
        )
    }
}

impl Host for RecordingHost {
    fn read(&mut self, fd: i64, buf: &mut [u8]) -> Result<usize, SysError> {
        self.inner.read(fd, buf)
    }

    fn write(&mut self, fd: i64, buf: &[u8]) -> Result<usize, SysError> {
        let n = self.inner.write(fd, buf)?;
        let mut st = self.state.lock().unwrap();
        if fd == 1 {
            st.stdout.extend_from_slice(&buf[..n]);
        } else if fd == 2 {
            st.stderr.extend_from_slice(&buf[..n]);
        } else if let Some(path) = self.open_paths.get(&fd) {
            st.written_files
                .entry(path.clone())
                .or_default()
                .extend_from_slice(&buf[..n]);
        }
        Ok(n)
    }

    fn open(&mut self, dir_id: i64, path: &str, flags: OpenFlags) -> Result<i64, SysError> {
        let fd = self.inner.open(dir_id, path, flags)?;
        self.state.lock().unwrap().open_fds.insert(fd);
        self.open_paths.insert(fd, path.to_string());
        Ok(fd)
    }

    fn close(&mut self, fd: i64) -> Result<(), SysError> {
        let res = self.inner.close(fd);
        if res.is_ok() {
            let mut st = self.state.lock().unwrap();
            st.open_fds.remove(&fd);
            st.closed_fds.push(fd);
            self.open_paths.remove(&fd);
        }
        res
    }

    fn seek(&mut self, fd: i64, offset: i64, whence: SeekWhence) -> Result<i64, SysError> {
        self.inner.seek(fd, offset, whence)
    }

    fn stat(&mut self, fd: i64) -> Result<Stat, SysError> {
        self.inner.stat(fd)
    }

    fn clock(&mut self, id: ClockId) -> Result<Timestamp, SysError> {
        self.inner.clock(id)
    }

    fn args(&self) -> &[String] {
        &self.args
    }
}

fn execute_with_mem(
    src: &str,
    mut make_host: impl FnMut() -> MemoryHost,
) -> (i64, ExecState, RecordedHostState, String) {
    let tasm = tril::compile_to_tasm(src).unwrap_or_else(|e| panic!("{e}\n{src}"));
    let tef = tril::compile_to_tef(src).unwrap_or_else(|e| panic!("{e}\n{tasm}"));
    let mut last = None;
    for mode in [ScheduleMode::RoundRobin, ScheduleMode::BankParallel] {
        let mem = make_host();
        let (host, state) = RecordingHost::new(mem);
        let mut vm = Vm::load_with_host(&tef, Box::new(host)).unwrap();
        vm.set_schedule_mode(mode);
        let exec = vm.run();
        let code = vm.exit_code().unwrap_or(0);
        let snap = std::mem::take(&mut *state.lock().unwrap());
        if let Some((prev_code, prev_exec, ref prev_out, ref prev_err)) = last {
            assert_eq!(code, prev_code, "scheduler exit mismatch");
            assert_eq!(exec, prev_exec, "scheduler exec state mismatch");
            assert_eq!(snap.stdout, *prev_out, "scheduler stdout mismatch");
            assert_eq!(snap.stderr, *prev_err, "scheduler stderr mismatch");
        }
        last = Some((code, exec, snap.stdout.clone(), snap.stderr.clone()));
        if mode == ScheduleMode::BankParallel {
            return (code, exec, snap, tasm);
        }
    }
    unreachable!()
}

#[test]
fn list_ownership_growth_ops_and_rejections() {
    // Reject zero-width element types & global Move variables in P3-A.
    assert!(tril::check("func main() -> i27 { val xs = list<unit>.new(); return 0 }").is_err());
    assert!(
        tril::check("func main() -> i27 { val xs = list<vec<i27, 0>>.new(); return 0 }").is_err()
    );
    assert!(tril::check("val g: string = \"hi\"\nfunc main() -> i27 { return 0 }").is_err());
    assert!(tril::check(
        "func make() -> list<i27> { return list<i27>.new() }\nvar g: list<i27> = make()\nfunc main() -> i27 { return 0 }"
    )
    .is_err());

    let src = format!(
        r#"
        var log: i27 = 0

        struct Res {{
            val id: i27
            func drop(var self) -> unit {{
                log = log * 10 + self.id
            }}
        }}

        func test_scalar_list() -> Result<i27, Error> {{
            // with_capacity error checks
            match list<i27>.with_capacity(-1) {{
                Ok(_) -> return Ok(-1)
                Err(e) -> {{ if e.code != -2 {{ return Ok(-2) }} }}
            }}
            match list<i27>.with_capacity({h}) {{
                Ok(_) -> return Ok(-3)
                Err(e) -> {{ if e.code != -8 {{ return Ok(-4) }} }}
            }}
            var empty = list<i27>.with_capacity(0)?
            if not empty.is_empty() or empty.len() != 0 or empty.cap() != 0 {{ return Ok(-5) }}
            if empty.sum() != 0 {{ return Ok(-6) }}
            match empty.pop() {{
                Ok(_) -> return Ok(-7)
                Err(e) -> {{ if e.code != -2 {{ return Ok(-8) }} }}
            }}

            var xs = list<i27>.new()
            var i: i27 = 1
            while i <= 10 {{
                if i <= 5 {{
                    xs.push(i)
                }} else {{
                    xs.try_push(i)?
                }}
                i += 1
            }}
            if xs.len() != 10 or xs.cap() < 16 {{ return Ok(-9) }}
            if xs.sum() != 55 {{ return Ok(-10) }}
            xs[0] = 100
            if xs[0] != 100 or xs.sum() != 154 {{ return Ok(-11) }}
            val popped = xs.pop()?
            if popped != 10 or xs.len() != 9 {{ return Ok(-12) }}
            val old_cap = xs.cap()
            xs.clear()
            if not xs.is_empty() or xs.len() != 0 or xs.cap() != old_cap or xs.sum() != 0 {{
                return Ok(-13)
            }}
            return Ok(1)
        }}

        func test_owned_list() -> Result<i27, Error> {{
            log = 0
            if true {{
                var rs = list<Res>.with_capacity(2)?
                rs.push(Res {{ id: 1 }})
                rs.push(Res {{ id: 2 }})
                rs.push(Res {{ id: 3 }})
                rs[1] = Res {{ id: 8 }} // drops 2 -> log = 2
                if log != 2 {{ return Ok(-20) }}
                val tail = rs.pop()? // moves 3 out without dropping
                if tail.id != 3 or log != 2 {{ return Ok(-21) }}
                // end of scope drops tail (3), then rs in reverse: index 1 (8), index 0 (1)
            }}
            if log != 2381 {{ return Ok(-22) }}
            log = 0
            if true {{
                var rs = list<Res>.new()
                rs.push(Res {{ id: 4 }})
                rs.push(Res {{ id: 5 }})
                rs.clear() // drops 5, 4 -> 54
                if log != 54 {{ return Ok(-23) }}
            }}
            if log != 54 {{ return Ok(-24) }}

            var ss = list<string>.with_capacity(1)?
            ss.push("alpha")
            ss.push("beta")
            ss.push("gamma")
            if ss.len() != 3 or ss[0] != "alpha" or ss[2] != "gamma" {{ return Ok(-25) }}
            ss[1] = "BETA"
            if ss[1] != "BETA" {{ return Ok(-26) }}
            return Ok(1)
        }}

        func main() -> Result<i27, Error> {{
            if test_scalar_list()? != 1 {{ return Ok(-100) }}
            if test_owned_list()? != 1 {{ return Ok(-200) }}
            return Ok(77)
        }}
        "#,
        h = H,
    );
    let tasm = tril::compile_to_tasm(&src).unwrap_or_else(|e| panic!("{e}\n{src}"));
    assert!(tasm.contains("SUM.27"), "expected native SUM.27:\n{tasm}");
    execute(&src, 77);

    // Out-of-bounds list read & write trap cleanly.
    let oob_read = "
        func main() -> Result<i27, Error> {
            val xs = list<i27>.new()
            return Ok(xs[0])
        }
    ";
    let tef_r = tril::compile_to_tef(oob_read).unwrap();
    let mut vm_r = Vm::load(&tef_r).unwrap();
    assert_eq!(vm_r.run(), ExecState::Faulted);

    let oob_write = "
        func main() -> Result<i27, Error> {
            var xs = list<i27>.new()
            xs[0] = 1
            return Ok(0)
        }
    ";
    let tef_w = tril::compile_to_tef(oob_write).unwrap();
    let mut vm_w = Vm::load(&tef_w).unwrap();
    assert_eq!(vm_w.run(), ExecState::Faulted);
}

#[test]
fn for_loops_vec_list_and_borrow_locking() {
    let src = "
        var drop_acc: i27 = 0

        struct Token {
            val v: i27
            func drop(var self) -> unit {
                drop_acc = drop_acc * 10 + self.v
            }
        }

        func main() -> Result<i27, Error> {
            var vec_vals: vec<i27, 4> = [1, 2, 3, 4]
            for var x in vec_vals {
                if x == 2 { continue }
                x *= 10
            }
            var vec_sum: i27 = 0
            for x in vec_vals {
                if x == 40 { break }
                vec_sum += x
            }
            if vec_sum != 42 { return Ok(-1) } // 10 + 2 + 30

            var xs = list<i27>.new()
            xs.push(1)
            xs.push(2)
            xs.push(3)
            for var x in xs {
                if x == 1 { continue }
                x += 5
            }
            if xs[0] != 1 or xs[1] != 7 or xs[2] != 8 { return Ok(-2) }

            drop_acc = 0
            var total_tok: i27 = 0
            if true {
                var toks = list<Token>.new()
                toks.push(Token { v: 3 })
                toks.push(Token { v: 4 })
                for t in toks {
                    total_tok += t.v
                }
                if drop_acc != 0 { return Ok(-3) }
            }
            if total_tok != 7 or drop_acc != 43 { return Ok(-4) }

            return Ok(99)
        }
    ";
    execute(src, 99);

    // Reject mutating, clearing, reassigning, or moving the iterated container inside `for`.
    for bad in [
        "func main() -> Result<i27, Error> { var xs = list<i27>.new(); xs.push(1); for x in xs { xs.push(x) }; return Ok(0) }",
        "func main() -> Result<i27, Error> { var xs = list<i27>.new(); xs.push(1); for x in xs { xs.clear() }; return Ok(0) }",
        "func main() -> Result<i27, Error> { var xs = list<i27>.new(); var ys = list<i27>.new(); for x in xs { xs = move ys }; return Ok(0) }",
        "func take(move xs: list<i27>) -> i27 { return xs.len() }\nfunc main() -> Result<i27, Error> { var xs = list<i27>.new(); xs.push(1); for x in xs { val _n = take(move xs) }; return Ok(0) }",
        "func main() -> Result<i27, Error> { var v: vec<i27, 2> = [1, 2]; for x in v { unsafe { val p = var_ptr_of(v) } }; return Ok(0) }",
    ] {
        assert!(tril::check(bad).is_err(), "expected rejection for:\n{bad}");
    }
}

#[test]
fn std_io_env_fs_and_file_raii() {
    let src = "
        use std.io
        use std.fs
        use std.env

        func trigger_raii_on_err() -> Result<unit, Error> {
            val f = fs.File.open_write(\"early.txt\")?
            f.write_str(\"saved\")?
            val _missing = fs.File.open_read(\"does_not_exist.txt\")?
            return Ok
        }

        func main() -> Result<i27, Error> {
            if env.argc() != 2 { return Ok(-1) }
            val a0 = env.arg(0)?
            val a1 = env.arg(1)?
            if a0 != \"alpha\" or not a1.is_empty() { return Ok(-2) }
            match env.arg(2) {
                Ok(_) -> return Ok(-3)
                Err(e) -> { if e.code != -2 { return Ok(-4) } }
            }
            val all = env.args()?
            if all.len() != 2 or all[0] != \"alpha\" or all[1] != \"\" { return Ok(-5) }

            io.print_str(\"v=\")?
            io.println_i27(-17)?
            io.eprintln_str(\"diag\")?

            if true {
                var f = fs.File.open_write(\"note.txt\")?
                f.write_str(\"hello \")?
                f.write_str(\"tril\")?
                f.close()?
                match f.close() {
                    Ok -> return Ok(-6)
                    Err(e) -> { if e.code != -4 { return Ok(-7) } }
                }
            }

            if true {
                val r = fs.File.open_read(\"note.txt\")?
                if r.size()? != 10 { return Ok(-8) }
                val pos = r.seek(6, 0)?
                if pos != 6 { return Ok(-9) }
                val tail = r.read_to_string()?
                if tail != \"tril\" { return Ok(-10) }
                // RAII auto-closes `r` here!
            }

            match trigger_raii_on_err() {
                Ok -> return Ok(-11)
                Err(_) -> {}
            }

            val empty_text = fs.read_to_string(\"empty.txt\")?
            if not empty_text.is_empty() { return Ok(-12) }

            val big_text = fs.read_to_string(\"big.txt\")?
            if big_text.len() != 300 { return Ok(-13) }

            return Ok(55)
        }
    ";

    let big_payload = "ABCDEFGHIJ".repeat(30);
    let (code, exec, state, _) = execute_with_mem(src, || {
        let mut host = MemoryHost::new();
        host.set_args(vec!["alpha".into(), "".into()]);
        let dir = host.mount_dir(false);
        host.insert_file(dir, "empty.txt", b"").unwrap();
        host.insert_file(dir, "big.txt", big_payload.as_bytes().to_vec())
            .unwrap();
        host
    });
    assert_eq!(exec, ExecState::Halted);
    assert_eq!(code, 55);
    assert_eq!(state.stdout, b"v=-17\n");
    assert_eq!(state.stderr, b"diag\n");
    assert!(
        state.open_fds.is_empty(),
        "leaked open FDs: {:?}",
        state.open_fds
    );
    assert_eq!(
        state.written_files.get("note.txt").map(Vec::as_slice),
        Some(b"hello tril".as_slice())
    );
    assert_eq!(
        state.written_files.get("early.txt").map(Vec::as_slice),
        Some(b"saved".as_slice())
    );
}

#[test]
fn p3a_full_vertical_slice_memory_host_and_cli_stdhost() {
    let program = r#"
        use std.fs
        use std.io
        use std.env

        func parse_rows(text: string) -> Result<list<vec<i27, 4>>, Error> {
            var rows = list<vec<i27, 4>>.new()
            val n = text.len()
            var i: i27 = 0
            while i < n {
                var row: vec<i27, 4> = [0, 0, 0, 0]
                var col: i27 = 0
                while col < 4 and i < n {
                    while i < n and (text.byte_at(i) == 32 or text.byte_at(i) == 44 or text.byte_at(i) == 10 or text.byte_at(i) == 13) {
                        i += 1
                    }
                    if i >= n { break }
                    var sign: i27 = 1
                    if text.byte_at(i) == 45 {
                        sign = -1
                        i += 1
                    }
                    var num: i27 = 0
                    var saw_digit: bool = false
                    while i < n and text.byte_at(i) >= 48 and text.byte_at(i) <= 57 {
                        num = num * 10 + (text.byte_at(i) - 48)
                        saw_digit = true
                        i += 1
                    }
                    if saw_digit {
                        row[col] = num * sign
                        col += 1
                    } else {
                        i += 1
                    }
                }
                if col == 4 {
                    rows.try_push(row)?
                }
            }
            return Ok(move rows)
        }

        func main() -> Result<i27, Error> {
            val in_path = env.arg(0)?
            val out_path = env.arg(1)?
            val content = fs.read_to_string(in_path)?
            val rows = parse_rows(content)?

            val weights: vec<trit, 4> = [0t+, 0t-, 0t+, 0t0]
            var scores = list<i27>.with_capacity(rows.len())?
            for row in rows {
                scores.try_push(row.tdot(weights))?
            }
            val total = scores.sum()

            val report = "rows=" .concat(rows.len() to string) .concat(" sum=").concat(total to string).concat("\n")
            fs.write_string(out_path, report)?
            io.print_str(report)?
            return Ok(0)
        }
    "#;

    let input_data = b"10 3 5 99\n-2, 4, 8, 123\n7 7 1 0\n";
    // row0 tdot = 10 - 3 + 5 = 12
    // row1 tdot = -2 - 4 + 8 = 2
    // row2 tdot = 7 - 7 + 1 = 1
    // sum = 15, rows = 3 -> "rows=3 sum=15\n"
    let expected_out = b"rows=3 sum=15\n";

    let (code, exec, state, tasm) = execute_with_mem(program, || {
        let mut host = MemoryHost::new();
        host.set_args(vec!["matrix.txt".into(), "result.txt".into()]);
        let dir = host.mount_dir(false);
        host.insert_file(dir, "matrix.txt", input_data.to_vec())
            .unwrap();
        host
    });
    assert_eq!(exec, ExecState::Halted);
    assert_eq!(code, 0);
    assert_eq!(state.stdout, expected_out);
    assert!(state.stderr.is_empty());
    assert!(state.open_fds.is_empty());
    assert_eq!(
        state.written_files.get("result.txt").map(Vec::as_slice),
        Some(expected_out.as_slice())
    );
    assert!(tasm.contains("TDOT.27"), "expected TDOT.27:\n{tasm}");
    assert!(tasm.contains("SUM.27"), "expected SUM.27:\n{tasm}");

    // Verify `?` error propagation path writes `"Error\n"` to stderr, exits `1`, and leaks 0 FDs.
    let (err_code, err_exec, err_state, _) = execute_with_mem(program, || {
        let mut host = MemoryHost::new();
        host.set_args(vec!["missing.txt".into(), "result.txt".into()]);
        host.mount_dir(false);
        host
    });
    assert_eq!(err_exec, ExecState::Halted);
    assert_eq!(err_code, 1);
    assert_eq!(err_state.stderr, b"Error\n");
    assert!(err_state.open_fds.is_empty());

    // End-to-end real `tric` + `btvm --schedule parallel --dir <tmp>` subprocess verification with StdHost.
    let tric_exe = std::path::PathBuf::from(env!("CARGO_BIN_EXE_tric"));
    let btvm_name = if cfg!(windows) { "btvm.exe" } else { "btvm" };
    let btvm_exe = tric_exe.with_file_name(btvm_name);
    if btvm_exe.exists() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("btvm_p3a_vertical_{stamp}"));
        let data_dir = dir.join("sandbox");
        fs::create_dir_all(&data_dir).unwrap();
        let src_path = dir.join("pipeline.tril");
        let tef_path = dir.join("pipeline.tef");
        fs::write(&src_path, program).unwrap();
        fs::write(data_dir.join("matrix.txt"), input_data).unwrap();

        let build_out = std::process::Command::new(&tric_exe)
            .args([
                OsString::from("build"),
                src_path.as_os_str().to_os_string(),
                OsString::from("-o"),
                tef_path.as_os_str().to_os_string(),
            ])
            .output()
            .expect("run tric build");
        assert!(
            build_out.status.success(),
            "tric build failed: {}",
            String::from_utf8_lossy(&build_out.stderr)
        );

        let run_ok = std::process::Command::new(&btvm_exe)
            .args([
                OsString::from("run"),
                OsString::from("--schedule"),
                OsString::from("parallel"),
                OsString::from("--dir"),
                data_dir.as_os_str().to_os_string(),
                tef_path.as_os_str().to_os_string(),
                OsString::from("--"),
                OsString::from("matrix.txt"),
                OsString::from("result.txt"),
            ])
            .output()
            .expect("run btvm ok");
        assert_eq!(
            run_ok.status.code(),
            Some(0),
            "btvm failed: {}",
            String::from_utf8_lossy(&run_ok.stderr)
        );
        assert_eq!(run_ok.stdout, expected_out);
        assert_eq!(fs::read(data_dir.join("result.txt")).unwrap(), expected_out);

        let run_err = std::process::Command::new(&btvm_exe)
            .args([
                OsString::from("run"),
                OsString::from("--dir"),
                data_dir.as_os_str().to_os_string(),
                tef_path.as_os_str().to_os_string(),
                OsString::from("--"),
                OsString::from("missing.txt"),
                OsString::from("result.txt"),
            ])
            .output()
            .expect("run btvm err");
        assert_eq!(run_err.status.code(), Some(1));
        assert_eq!(run_err.stderr, b"Error\n");

        let _ = fs::remove_dir_all(&dir);
    }
}

#[test]
fn p3a4b_review_list_borrow_and_receiver_invalidation() {
    let helpers = "
        func grow(var xs: list<i27>) -> i27 {
            xs.push(20)
            return 30
        }
        func consume(move xs: list<i27>) -> i27 {
            return xs.len()
        }
        func take_mut(var a: i27, b: i27) -> unit {
            a = b
        }
        func read_list(xs: list<i27>, n: i27) -> i27 {
            return xs.len() + n
        }
        func grow_matrix(var m: list<list<i27>>) -> i27 {
            m.push(list<i27>.new())
            return 7
        }
    ";

    let bad_programs = [
        // Exact review repro: list reallocation while assignment destination address is held.
        "var xs = list<i27>.with_capacity(1)?; xs.push(10); xs[0] = grow(xs)",
        "var xs = list<i27>.with_capacity(1)?; xs.push(10); xs[0] += grow(xs)",
        "var xs = list<i27>.with_capacity(1)?; xs.push(10); xs[0] = if true { xs.push(20); 1 } else { 0 }",
        "var xs = list<i27>.with_capacity(1)?; xs.push(10); xs[0] = consume(move xs)",
        "var xs = list<i27>.with_capacity(1)?; xs.push(10); xs[grow(xs)] = 10",
        "var xs = list<i27>.with_capacity(1)?; xs.push(10); xs[consume(move xs)] = 10",
        "var xs = list<i27>.with_capacity(1)?; xs.push(consume(move xs))",
        "var xs = list<i27>.with_capacity(1)?; xs.try_push(consume(move xs))?",
        "var xs = list<i27>.with_capacity(1)?; xs.push(grow(xs))",
        "var xs = list<i27>.with_capacity(1)?; xs.try_push(if true { xs.clear(); 1 } else { 0 })?",
        "var xs = list<i27>.with_capacity(1)?; xs.push(10); take_mut(xs[0], grow(xs))",
        "var xs = list<i27>.with_capacity(1)?; xs.push(10); val _r = read_list(xs, consume(move xs))",
        "var matrix = list<list<i27>>.new(); matrix.push(list<i27>.new()); matrix[0].push(grow_matrix(matrix))",
    ];
    for body in bad_programs {
        let src =
            format!("{helpers}\nfunc main() -> Result<i27, Error> {{\n{body}\nreturn Ok(0)\n}}");
        assert!(
            tril::check(&src).is_err(),
            "expected borrow/invalidation error for:\n{src}"
        );
    }

    let valid = "
        struct Box {
            var xs: list<i27>
            var other: i27
        }
        func bump(var n: i27) -> i27 {
            n += 5
            return n
        }
        func main() -> Result<i27, Error> {
            var xs = list<i27>.with_capacity(2)?
            xs.push(10)
            xs.push(4)
            xs[0] = xs[1] + 1
            xs[0] = xs.len()
            xs.push(xs.len())
            xs.push(xs[0])

            var s = Box { xs: list<i27>.with_capacity(1)?, other: 10 }
            s.xs.push(1)
            s.xs[0] = bump(s.other)

            // xs = [2, 4, 2, 2], sum = 10; s.xs[0] = 15; s.other = 15 -> 40
            return Ok(xs.sum() + s.xs[0] + s.other)
        }
    ";
    execute(valid, 40);
}

#[test]
fn p3a4b_review_mir_list_side_effects_and_no_shallow_pin() {
    let exact_repro = "
        func main() -> Result<i27, Error> {
            var xs = list<i27>.with_capacity(1)?
            xs.push(10)

            val result = xs[0] + (if true {
                xs.push(20);
                1
            } else {
                0
            })

            return Ok(result)
        }
    ";
    execute(exact_repro, 11);

    let pop_and_clear = "
        func test_pop() -> Result<i27, Error> {
            var xs = list<i27>.with_capacity(1)?
            xs.push(10)
            return Ok(xs[0] + (if true {
                val _p = xs.pop()?;
                5
            } else {
                0
            }))
        }

        func test_clear() -> Result<i27, Error> {
            var xs = list<i27>.with_capacity(1)?
            xs.push(10)
            return Ok(xs[0] + (if true {
                xs.clear();
                7
            } else {
                0
            }))
        }

        func main() -> Result<i27, Error> {
            if test_pop()? != 15 { return Ok(-1) }
            if test_clear()? != 17 { return Ok(-2) }
            return Ok(32)
        }
    ";
    execute(pop_and_clear, 32);

    let list_string_concat_realloc = "
        func main() -> Result<i27, Error> {
            var ss = list<string>.with_capacity(1)?
            ss.push(\"alpha\")
            val joined = ss[0].concat(if true {
                ss.push(\"beta\");
                \"!\"
            } else {
                \"?\"
            })
            if joined != \"alpha!\" or ss.len() != 2 or ss[1] != \"beta\" {
                return Ok(-1)
            }
            return Ok(66)
        }
    ";
    execute(list_string_concat_realloc, 66);

    let drop_side_effect_pin = "
        var g: i27 = 10

        struct Res {
            val id: i27
            func drop(var self) -> unit {
                g += 100
            }
        }

        func main() -> i27 {
            val r = g + (if true {
                val t = Res { id: 1 };
                2
            } else {
                0
            })
            // r must be 10 + 2 = 12, then Res.drop leaves g == 110 -> 122
            return r + g
        }
    ";
    execute(drop_side_effect_pin, 122);
}

#[test]
fn p3a4b_review_for_shared_vs_exclusive_locks() {
    let bad_loops = [
        // Exact review repro: exclusive outer `for var` cannot overlap with inner shared `for`.
        "for var x in xs { for y in xs { x += y } }",
        "for var x in xs { for var y in xs { x += y } }",
        "for x in xs { for var y in xs { y += x } }",
        "for var x in xs { val n = xs.len() }",
        "for var x in xs { val v = xs[0] }",
        "for var x in xs { unsafe { val p = ptr_of(xs) } }",
    ];
    for body in bad_loops {
        let src = format!(
            "func main() -> Result<i27, Error> {{\nvar xs = list<i27>.new()\nxs.push(1)\nxs.push(2)\n{body}\nreturn Ok(0)\n}}"
        );
        assert!(
            tril::check(&src).is_err(),
            "expected shared/exclusive lock rejection for:\n{src}"
        );
    }

    let valid_loops = "
        struct PairBox {
            var xs: list<i27>
            val other: i27
        }

        func main() -> Result<i27, Error> {
            var xs = list<i27>.new()
            xs.push(2)
            xs.push(3)
            var acc: i27 = 0
            for x in xs {
                for y in xs {
                    acc += x * y
                }
            }
            // (2+3)*(2+3) = 25

            var s = PairBox { xs: list<i27>.new(), other: 10 }
            s.xs.push(1)
            s.xs.push(4)
            for var x in s.xs {
                x += s.other
            }
            // s.xs = [11, 14] -> sum = 25; total = 50
            return Ok(acc + s.xs.sum())
        }
    ";
    execute(valid_loops, 50);
}
