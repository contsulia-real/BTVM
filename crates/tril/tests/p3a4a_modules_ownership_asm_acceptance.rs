//! P3-A4a acceptance tests: Multi-module (`use`, `pub use`, `pub`, DAG & topo global init, CLI),
//! Ownership (`Move`/`Borrow`/`Drop`, dynamic drop flags, reassignment order, nested drops),
//! Pointers (`ptr<T>` / `var ptr<T>` / `ptr<T>?` with `-H` null), and `unsafe { asm { ... } }`.

use std::ffi::OsString;
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use btvm::core::H;
use btvm::host::{ClockId, Host, MemoryHost, OpenFlags, SeekWhence, Stat, SysError, Timestamp};
use btvm::vm::{ExecState, ScheduleMode, Vm};
use tasm::{assemble, disassemble};

fn run_modules(entry_src: &str, mods: &[(&str, &str)]) -> (i64, ExecState, String) {
    let tasm = tril::compile_modules_to_tasm(entry_src, mods)
        .unwrap_or_else(|e| panic!("compile failed: {e}\n{entry_src}"));
    let tef = tril::compile_modules_to_tef(entry_src, mods)
        .unwrap_or_else(|e| panic!("assemble failed: {e}\n{tasm}"));
    assert_eq!(assemble(&tasm).unwrap(), tef);
    assert_eq!(assemble(&disassemble(&tef)).unwrap(), tef);

    let mut last_code = None;
    let mut last_state = ExecState::Running;
    for mode in [ScheduleMode::RoundRobin, ScheduleMode::BankParallel] {
        let mut vm = Vm::load(&tef).unwrap();
        vm.set_schedule_mode(mode);
        let state = vm.run();
        if let Some(prev) = last_code {
            assert_eq!(vm.exit_code(), prev, "scheduler mismatch");
        }
        last_code = Some(vm.exit_code());
        last_state = state;
    }
    (last_code.unwrap().unwrap_or(0), last_state, tasm)
}

struct CapturingHost {
    inner: MemoryHost,
    capture_fd: i64,
    output: Arc<Mutex<Vec<u8>>>,
}

impl Host for CapturingHost {
    fn read(&mut self, fd: i64, buf: &mut [u8]) -> Result<usize, SysError> {
        self.inner.read(fd, buf)
    }

    fn write(&mut self, fd: i64, buf: &[u8]) -> Result<usize, SysError> {
        let written = self.inner.write(fd, buf)?;
        if fd == self.capture_fd {
            self.output
                .lock()
                .unwrap()
                .extend_from_slice(&buf[..written]);
        }
        Ok(written)
    }

    fn open(&mut self, dir_id: i64, path: &str, flags: OpenFlags) -> Result<i64, SysError> {
        self.inner.open(dir_id, path, flags)
    }

    fn close(&mut self, fd: i64) -> Result<(), SysError> {
        self.inner.close(fd)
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
        self.inner.args()
    }
}

fn run_tril_with_host(src: &str, capture_fd: i64) -> (i64, Vec<u8>, String) {
    let tasm = tril::compile_to_tasm(src).unwrap_or_else(|e| panic!("compile failed: {e}\n{src}"));
    let tef = tril::compile_to_tef(src).unwrap_or_else(|e| panic!("assemble failed: {e}\n{tasm}"));
    assert_eq!(assemble(&tasm).unwrap(), tef);
    assert_eq!(assemble(&disassemble(&tef)).unwrap(), tef);

    let mut last_code = None;
    let mut last_out = Vec::new();
    for mode in [ScheduleMode::RoundRobin, ScheduleMode::BankParallel] {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let mut vm = Vm::load_with_host(
            &tef,
            Box::new(CapturingHost {
                inner: MemoryHost::new(),
                capture_fd,
                output: Arc::clone(&captured),
            }),
        )
        .unwrap();
        vm.set_schedule_mode(mode);
        let state = vm.run();
        assert_eq!(state, ExecState::Halted, "vm failed: {state:?}\n{tasm}");
        let out = captured.lock().unwrap().clone();
        if let Some(prev) = last_code {
            assert_eq!(vm.exit_code(), prev);
            assert_eq!(out, last_out);
        } else {
            last_out = out;
        }
        last_code = Some(vm.exit_code());
    }
    (last_code.unwrap().unwrap_or(0), last_out, tasm)
}

fn run_tril(src: &str) -> (i64, ExecState, String) {
    run_modules(src, &[])
}

#[test]
fn result_main_writes_error_to_stderr() {
    let src = "func main() -> Result<i27, Error> { return Err(Error { code: 42 }) }";
    let (exit, stderr, _) = run_tril_with_host(src, 2);
    assert_eq!(exit, 1);
    assert_eq!(stderr, b"Error: code 42\n");
}

#[test]
fn owned_string_unmapped_on_scope_exit_and_try() {
    let src = r#"
        var saved: i27 = 0
        func probe(addr: i27) -> i27 {
            var request: vec<i27, 5> = [10, 1, addr, 1, 0]
            unsafe { asm { SYSCALL [request], [request] } }
            return request[0]
        }
        func ordinary() -> i27 {
            val text = "a".concat("b")
            saved = text.data_addr()
            return probe(saved)
        }
        func fail() -> Result<i27, Error> { return Err(Error { code: 7 }) }
        func early() -> Result<i27, Error> {
            val text = "c".concat("d")
            saved = text.data_addr()
            val status = probe(saved)
            val value = fail()?
            return Ok(value + status)
        }
        func main() -> i27 {
            val live = ordinary()
            val dead = probe(saved)
            val outcome = early()
            return live + dead + probe(saved)
        }
    "#;
    let (exit, stdout, _) = run_tril_with_host(src, 1);
    assert_eq!(stdout, b"ac");
    assert_eq!(exit, 2 * SysError::Efault.code());
}

#[test]
fn multi_module_use_forms_pub_use_disambiguation_and_dag_global_init() {
    let entry = "
        use core.base
        use core.base as base_alias
        use core.ops.{bump, scale as mul_by}
        use core.facade.*
        use left.dup
        use right.dup as rdup

        val ENTRY_G: i27 = TOP_SEED + facade_val

        func main() -> i27 {
            val box1: Secret = Secret.new(10)
            val s: core.base.Status = core.base.Status.Value(box1.get())
            val from_enum: i27 = match s {
                core.base.Status.Empty -> 0
                core.base.Status.Value(v) -> v
            }
            val a: i27 = bump(from_enum)
            val b: i27 = mul_by(a, 2)
            val c: i27 = (5).ext_double()
            val d: i27 = dup.tag() + rdup.tag()
            val e: i27 = base_alias.get_flag()
            // ENTRY_G = 100 + 33 = 133; from_enum = 10 -> bump = 11 -> mul_by(2) = 22
            // c = 10; d = 7 + 9 = 16; e = 4; ENTRY_G = 133 => total = 185
            return b + c + d + e + ENTRY_G
        }
    ";

    let mods = [
        (
            "core.base",
            "
            pub val BASE_VAL: i27 = 100
            pub enum Status { Empty, Value(val v: i27) }
            pub struct Secret {
                val inner: i27
                pub func new(v: i27) -> Secret {
                    return Secret { inner: v }
                }
                pub func get(self) -> i27 { return self.inner }
            }
            pub func get_flag() -> i27 { return 4 }
        ",
        ),
        (
            "core.ops",
            "
            use core.base.BASE_VAL
            pub val TOP_SEED: i27 = BASE_VAL
            pub func bump(x: i27) -> i27 { return x + 1 }
            pub func scale(x: i27, k: i27) -> i27 { return x * k }
            pub func i27.ext_double(self) -> i27 { return self * 2 }
        ",
        ),
        (
            "core.facade",
            "
            pub use core.base.Secret
            pub use core.ops.TOP_SEED
            pub use core.ops.ext_double
            pub val facade_val: i27 = 33
        ",
        ),
        (
            "left.dup",
            "
            pub func tag() -> i27 { return 7 }
        ",
        ),
        (
            "right.dup",
            "
            pub func tag() -> i27 { return 9 }
        ",
        ),
    ];

    let (code, state, _) = run_modules(entry, &mods);
    assert_eq!(state, ExecState::Halted);
    assert_eq!(code, 185);
}

#[test]
fn real_filesystem_modules_coexisting_parent_child_and_talc_cli() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("btvm_tril_mod_test_{stamp}"));
    fs::create_dir_all(dir.join("math")).unwrap();

    fs::write(
        dir.join("math").join("vec.tril"),
        "
        pub struct Pair {
            pub val x: i27
            pub val y: i27
            pub func sum(self) -> i27 { return self.x + self.y }
        }
        ",
    )
    .unwrap();
    fs::write(
        dir.join("math.tril"),
        "
        pub use math.vec.Pair
        pub val FACTOR: i27 = 3
        ",
    )
    .unwrap();
    let entry_path = dir.join("main.tril");
    fs::write(
        &entry_path,
        "
        use math
        use math.Pair
        func main() -> i27 {
            val p: Pair = Pair { x: 4, y: 5 }
            return p.sum() * math.FACTOR
        }
        ",
    )
    .unwrap();

    let out_tef = dir.join("app.tef");
    let mut out = Vec::new();
    let mut err = Vec::new();
    let check_rc = talc_run(
        vec!["check".into(), entry_path.as_os_str().to_os_string()],
        &mut out,
        &mut err,
    );
    assert_eq!(
        check_rc,
        0,
        "talc check failed: {}",
        String::from_utf8_lossy(&err)
    );

    let build_rc = talc_run(
        vec![
            "build".into(),
            entry_path.as_os_str().to_os_string(),
            "-o".into(),
            out_tef.as_os_str().to_os_string(),
        ],
        &mut out,
        &mut err,
    );
    assert_eq!(
        build_rc,
        0,
        "talc build failed: {}",
        String::from_utf8_lossy(&err)
    );

    let tef_bytes = fs::read(&out_tef).unwrap();
    let tef = btvm::tef::TefProgram::from_bytes(&tef_bytes).unwrap();
    let mut vm = Vm::load(&tef).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert_eq!(vm.exit_code(), Some(27));

    let _ = fs::remove_dir_all(&dir);
}

fn talc_run(args: Vec<OsString>, out: &mut Vec<u8>, err: &mut Vec<u8>) -> i32 {
    let exe = env!("CARGO_BIN_EXE_talc");
    let status = std::process::Command::new(exe)
        .args(args)
        .output()
        .expect("run talc binary");
    out.extend_from_slice(&status.stdout);
    err.extend_from_slice(&status.stderr);
    status.status.code().unwrap_or(-1)
}

#[test]
fn rejects_module_visibility_ambiguity_cycles_and_reserved_std() {
    // Private item cannot be imported or called.
    assert!(
        tril::check_modules(
            "use m.hidden\nfunc main() -> i27 { return hidden() }",
            &[("m", "func hidden() -> i27 { return 1 }")]
        )
        .is_err()
    );

    // Private field blocks external struct literal construction & external field read.
    assert!(tril::check_modules(
        "use m.Secret\nfunc main() -> i27 { val s = Secret { x: 1 }; return 0 }",
        &[(
            "m",
            "pub struct Secret { val x: i27, pub func new() -> Secret { return Secret { x: 1 } } }"
        )]
    )
    .is_err());
    assert!(tril::check_modules(
        "use m.Secret\nfunc main() -> i27 { val s = Secret.new(); return s.x }",
        &[(
            "m",
            "pub struct Secret { val x: i27, pub func new() -> Secret { return Secret { x: 1 } } }"
        )]
    )
    .is_err());

    // Private method on pub struct rejected externally.
    assert!(
        tril::check_modules(
            "use m.S\nfunc main() -> i27 { val s = S { x: 2 }; return s.priv_fn() }",
            &[(
                "m",
                "pub struct S { pub val x: i27, func priv_fn(self) -> i27 { return self.x } }"
            )]
        )
        .is_err()
    );

    // Cross-module extension method requires explicit `use`, and ambiguity fails.
    assert!(
        tril::check_modules(
            "use b\nfunc main() -> i27 { return (3).twice() }",
            &[
                ("a", "pub func i27.twice(self) -> i27 { return self * 2 }"),
                ("b", "use a\npub func ok() -> i27 { return 1 }"),
            ]
        )
        .is_err()
    );
    assert!(
        tril::check_modules(
            "use a\nuse b\nfunc main() -> i27 { return (3).twice() }",
            &[
                ("a", "pub func i27.twice(self) -> i27 { return self * 2 }"),
                ("b", "pub func i27.twice(self) -> i27 { return self * 3 }"),
            ]
        )
        .is_err()
    );

    // Name collision on bare module name errors, while full path works.
    assert!(
        tril::check_modules(
            "use left.dup\nuse right.dup\nfunc main() -> i27 { return dup.f() }",
            &[
                ("left.dup", "pub func f() -> i27 { return 1 }"),
                ("right.dup", "pub func f() -> i27 { return 2 }"),
            ]
        )
        .is_err()
    );

    // Circular `use` (2-cycle and 3-cycle) forbidden.
    let err2 = tril::check_modules(
        "use a\nfunc main() -> i27 { return 0 }",
        &[("a", "use b"), ("b", "use a")],
    )
    .unwrap_err();
    assert!(err2.message.contains("circular"), "{err2}");
    let err3 = tril::check_modules(
        "use a\nfunc main() -> i27 { return 0 }",
        &[("a", "use b"), ("b", "use c"), ("c", "use a")],
    )
    .unwrap_err();
    assert!(err3.message.contains("circular"), "{err3}");

    // `std.*` namespace reserved; user file cannot shadow it.
    let err_std = tril::check_modules(
        "use std.fake\nfunc main() -> i27 { return 0 }",
        &[("std.fake", "pub val X: i27 = 1")],
    )
    .unwrap_err();
    assert!(err_std.message.contains("reserved"), "{err_std}");

    // Imported module cannot define `main`.
    assert!(
        tril::check_modules(
            "use m\nfunc main() -> i27 { return 0 }",
            &[("m", "pub func main() -> i27 { return 1 }")]
        )
        .is_err()
    );

    // `pub use` cannot re-export private item.
    assert!(
        tril::check_modules(
            "use b\nfunc main() -> i27 { return 0 }",
            &[
                ("a", "func secret() -> i27 { return 1 }"),
                ("b", "pub use a.secret"),
            ]
        )
        .is_err()
    );
}

#[test]
fn ownership_move_borrow_drop_flags_reassignment_and_reverse_order() {
    let src = "
        var log: i27 = 0

        struct Res {
            pub val id: i27
            pub func new(id: i27) -> Res { return Res { id: id } }
            pub func drop(var self) -> unit {
                log = log * 10 + self.id
            }
        }

        struct Wrapper {
            pub val r: Res
            pub val tag: i27
        }

        enum Choice {
            Keep(val a: Res, val b: Res),
            Single(val x: Res),
        }

        func inspect(r: Res) -> i27 {
            return r.id
        }

        func take_owned(move r: Res) -> i27 {
            val out = r.id
            return out
        }

        func make_from_borrow(r: Res, next_id: i27) -> Res {
            log = log * 10 + 9
            return Res.new(r.id + next_id)
        }

        func pass_through(move r: Res) -> Res {
            return r
        }

        func test_scopes_and_reassign() -> i27 {
            val a = Res.new(1)
            val b = Res.new(2)
            // Borrow repeatedly without moving
            val s1 = inspect(a) + inspect(b)

            // Reassignment §5.1: `make_from_borrow(x, 3)` logs `9` BEFORE dropping old `x` (id=4)!
            var x = Res.new(4)
            x = make_from_borrow(x, 3)   // x.id = 7; log becomes 94

            // Reassignment when RHS already moved `x`: old `x` must NOT be dropped twice!
            x = Res.new(make_from_borrow(pass_through(move x), 1).id - 2) // drops temp(8), drops old nothing -> x.id = 6
            val sum_before_exit = s1 + x.id + take_owned(Res.new(5))
            // Exiting scope drops live vars in reverse order: x(6), b(2), a(1)
            return sum_before_exit
        }

        func test_control_flow_and_containers(cond: bool) -> i27 {
            var total: i27 = 0
            // Loop with continue/break drops local `r` cleanly once per iteration.
            var i: i27 = 0
            while i < 3 {
                val r = Res.new(i + 1)
                i += 1
                if i == 2 { continue }
                total += r.id
            }

            // `if` moves conditionally: drop flag skips moved branch and drops unmoved branch.
            val m = Res.new(5)
            if cond {
                total += take_owned(move m)
            } else {
                total += inspect(m)
            }

            // Nested struct, vector of owned structs (reverse drop 8 then 7), and match move enum.
            val w = Wrapper { r: Res.new(3), tag: 10 }
            total += w.tag
            val ch = Choice.Keep(Res.new(4), Res.new(6))
            match move ch {
                Choice.Keep(kept, _) -> { total += kept.id } // drops wildcard 6, then arm drops kept 4
                Choice.Single(_) -> {}
            }
            val arr: vec<Res, 2> = [Res.new(7), Res.new(8)]
            total += arr[0].id
            // Scope exit drops arr (8, 7) then w (3)
            return total
        }

        func main() -> i27 {
            val r1 = test_scopes_and_reassign()
            val log1 = log
            log = 0
            val r2 = test_control_flow_and_containers(true)
            val log2 = log
            if r1 != 14 { return -1 }
            // log1: make_from_borrow(9), drop old x(4), second make_from_borrow(9), temp Res(8) then temp Res(7) dropped (no double-drop of x), temp Res(5) in take_owned dropped(5), scope exit x(6), b(2), a(1)
            if log1 != 949875621 { return -2 }
            if r2 != 30 { return -3 }
            // log2: while iter0(1), iter1 continue(2), iter2(3), move m inside if(5), Keep wildcard(6), kept(4), arr(8,7), wrapper w(3)
            if log2 != 123564873 { return -4 }
            return 100
        }
    ";
    let (code, state, _) = run_tril(src);
    assert_eq!(state, ExecState::Halted);
    assert_eq!(code, 100);
}

#[test]
fn rejects_invalid_ownership_moves_and_manual_drop() {
    let res_def = "
        struct Res {
            pub val id: i27
            pub func drop(var self) -> unit {}
        }
        enum E { A(val r: Res), B }
    ";

    // Use after implicit move and moving out of a borrowed `val` param are forbidden.
    assert!(tril::check(&format!(
        "{res_def}\nfunc main() -> i27 {{ val a = Res {{ id: 1 }}; val b = a; return a.id + b.id }}"
    ))
    .is_err());
    assert!(tril::check(&format!(
        "{res_def}\nfunc bad(a: Res) -> i27 {{ val b = a; return b.id }}\nfunc main() -> i27 {{ val a = Res {{ id: 1 }}; return bad(a) }}"
    ))
    .is_err());

    // Use after move forbidden.
    assert!(tril::check(&format!(
        "{res_def}\nfunc main() -> i27 {{ val a = Res {{ id: 1 }}; val b = move a; return a.id + b.id }}"
    ))
    .is_err());

    // Conditional move makes variable unusable afterward & cannot reassign moved `val`.
    assert!(tril::check(&format!(
        "{res_def}\nfunc take(move r: Res) -> unit {{}}\nfunc main() -> i27 {{ val a = Res {{ id: 1 }}; if true {{ take(move a) }}; return a.id }}"
    ))
    .is_err());
    assert!(tril::check(&format!(
        "{res_def}\nfunc main() -> i27 {{ val a = Res {{ id: 1 }}; val b = move a; a = b; return 0 }}"
    ))
    .is_err());

    // Move inside loop caught by fixed-point analysis.
    assert!(tril::check(&format!(
        "{res_def}\nfunc main() -> i27 {{ val a = Res {{ id: 1 }}; var i = 0; while i < 2 {{ val b = move a; i += 1 }}; return 0 }}"
    ))
    .is_err());

    // Moving payload out of borrowed enum forbidden.
    assert!(tril::check(&format!(
        "{res_def}\nfunc main() -> i27 {{ val e = E.A(Res {{ id: 1 }}); match e {{ E.A(r) -> return r.id, E.B -> return 0 }} }}"
    ))
    .is_err());

    // Direct `.drop()` forbidden.
    assert!(
        tril::check(&format!(
            "{res_def}\nfunc main() -> i27 {{ var a = Res {{ id: 1 }}; a.drop(); return 0 }}"
        ))
        .is_err()
    );

    // Same call overlap `(a, move a)` forbidden.
    assert!(tril::check(&format!(
        "{res_def}\nfunc f(a: Res, move b: Res) -> i27 {{ return a.id + b.id }}\nfunc main() -> i27 {{ val a = Res {{ id: 1 }}; return f(a, move a) }}"
    ))
    .is_err());

    // `[Res; 2]` repeat forbidden for Move type.
    assert!(tril::check(&format!(
        "{res_def}\nfunc main() -> i27 {{ val v: vec<Res, 2> = [Res {{ id: 1 }}; 2]; return 0 }}"
    ))
    .is_err());
}

#[test]
fn pointers_nullable_linked_list_offset_casts_and_unsafe_rules() {
    let src = format!(
        "
        struct Node {{
            pub val value: i27
            pub var next: ptr<Node>?
        }}

        func sum_list(start: ptr<Node>?) -> i27 {{
            var cur: ptr<Node>? = start
            var acc: i27 = 0
            while !cur.is_null() {{
                unsafe {{
                    val p: ptr<Node> = cur as ptr<Node>
                    acc += (*p).value
                    cur = (*p).next
                }}
            }}
            return acc
        }}

        func main() -> i27 {{
            val n3 = Node {{ value: 30, next: null }}
            val n2 = Node {{ value: 20, next: unsafe {{ ptr_of(n3) }} }}
            val n1 = Node {{ value: 10, next: unsafe {{ ptr_of(n2) }} }}
            val list_sum = sum_list(unsafe {{ ptr_of(n1) }})

            var buf: vec<i27, 4> = [1, 2, 3, 4]
            var vec_sum: i27 = 0
            unsafe {{
                val p0: var ptr<i27> = var_ptr_of(buf[0])
                *(p0.offset(2)) = 50
                vec_sum = *p0 + *p0.offset(1) + *p0.offset(2) + *p0.offset(3)
            }}
            val empty_p: ptr<i27>? = null
            if empty_p != null {{ return -1 }}
            if !(empty_p == null) {{ return -2 }}
            if empty_p.addr() != {} {{ return -3 }}
            return list_sum + vec_sum // 60 + (1 + 2 + 50 + 4) = 117
        }}
        ",
        -H
    );
    let (code, state, _) = run_tril(&src);
    assert_eq!(state, ExecState::Halted);
    assert_eq!(code, 117);

    // Deref, ptr_of, offset, pointer cast rejected outside `unsafe` & write through read-only `ptr<T>` rejected.
    assert!(tril::check("func main() -> i27 { val x = 1; val p = ptr_of(x); return 0 }").is_err());
    assert!(
        tril::check("func f(p: ptr<i27>) -> i27 { return *p }\nfunc main() -> i27 { return 0 }")
            .is_err()
    );
    assert!(tril::check(
        "func f(p: ptr<i27>) -> ptr<i27> { return p.offset(1) }\nfunc main() -> i27 { return 0 }"
    )
    .is_err());
    assert!(
        tril::check(
            "func f(p: ptr<i27>?) -> i27 { unsafe { return *p } }\nfunc main() -> i27 { return 0 }"
        )
        .is_err()
    );
    assert!(
        tril::check(
            "func f(p: ptr<i27>) -> unit { unsafe { *p = 5 } }\nfunc main() -> i27 { return 0 }"
        )
        .is_err()
    );
}

#[test]
fn inline_asm_indirect_field_preaddressing_syscall_and_barrier() {
    let src = "
        struct Pair {
            pub val a: i27
            pub var b: i27
            pub func add_to_b(var self, delta: i27) -> unit {
                unsafe {
                    asm {
                        ; Indirect composite `var self` field `[self.b]` requires §6.4 pre-addressing!
                        ADD.27 [self.b], [self.b], [delta], 1
                    }
                }
            }
        }

        var g_acc: i27 = 5

        func add_pair_fields(p: Pair) -> i27 {
            var out: i27 = 0
            unsafe {
                asm {
                    ADD.27 [out], [p.a], [p.b], 1
                }
            }
            return out
        }

        func write_stdout_hi() -> i27 {
            // Write \"OK\\n\" (bytes 79, 75, 10) via real BTVM SYS_WRITE (10, fd=1, buf, count=3, mode=0).
            var msg: vec<i9, 3> = [79, 75, 10]
            var resp_req: vec<i27, 5> = [10, 1, unsafe { ptr_of(msg[0]).addr() }, 3, 0]
            unsafe {
                asm {
                    ADD.27 [g_acc], [g_acc], [resp_req + 81], 1
                    SYSCALL [resp_req], [resp_req]
                }
            }
            return resp_req[0] // status == 0 on success
        }

        func main() -> i27 {
            var p = Pair { a: 10, b: 20 }
            p.add_to_b(7) // b = 27
            val sum = add_pair_fields(p) // 10 + 27 = 37
            val rc = write_stdout_hi()   // status = 0, g_acc = 5 + 3 = 8
            return sum + g_acc + rc      // 37 + 8 + 0 = 45
        }
    ";

    let (code, stdout, tasm) = run_tril_with_host(src, 1);
    assert_eq!(code, 45);
    assert_eq!(stdout, b"OK\n");
    assert!(
        tasm.contains("[[FP-"),
        "expected §6.4 indirect parameter field pre-addressing `[[FP-...]]` in TASM:\n{tasm}"
    );

    // Reject `asm` outside unsafe, unknown variable in `[...]`, and `[[indirect_param.field]]`.
    assert!(tril::check("func main() -> i27 { asm { NOP }; return 0 }").is_err());
    assert!(
        tril::check(
            "func main() -> i27 { unsafe { asm { ADD.27 [nope], [nope], [nope], 1 } }; return 0 }"
        )
        .is_err()
    );
    assert!(tril::check("struct P { pub val a: i27, pub val b: i27 }\nfunc f(p: P) -> i27 { var r: i27 = 0; unsafe { asm { COPY [r], [[p.b]], 27 } }; return r }\nfunc main() -> i27 { return 0 }").is_err());
}

fn assert_ownership_program(program: &str, expected: i64) {
    let source = format!(
        "var log: i27 = 0
         struct Res {{
             val id: i27
             func drop(var self) -> unit {{ log = log * 10 + self.id }}
         }}
         {program}"
    );
    let (code, state, _) = run_tril(&source);
    assert_eq!(state, ExecState::Halted);
    assert_eq!(code, expected, "{program}");
}

#[test]
fn ownership_short_circuit_and_vector_receiver_temporaries() {
    assert_ownership_program(
        "
        val initial_len: i27 = [Res { id: 5 }, Res { id: 6 }].len()
        val initial_log: i27 = log
        func inspect(r: Res) -> bool { return r.id > 0 }
        func main() -> i27 {
            if initial_len != 2 or initial_log != 65 { return -3 }
            log = 0
            val a = false and inspect(Res { id: 7 })
            val b = true and inspect(Res { id: 7 })
            val c = true or inspect(Res { id: 8 })
            val d = false or inspect(Res { id: 8 })
            if a or not b or not c or not d or log != 78 { return -1 }
            log = 0
            var i = 0
            while i < 3 {
                val x = (i != 1) and inspect(Res { id: 7 })
                val y = (i != 1) or inspect(Res { id: 8 })
                i += 1
            }
            val n = [Res { id: 3 }, Res { id: 4 }].len()
            if n != 2 { return -2 }
            return log
        }
        ",
        78743,
    );
}

#[test]
fn ownership_return_unwinds_temporaries_and_partial_construction() {
    assert_ownership_program(
        "
        struct Pair { val first: Res, val second: Res }
        struct Nested { val first: Res, val pair: Pair }
        enum Choice { Pair(val a: Res, val b: Res) }
        func read(r: Res) -> i27 { return r.id }
        func take(move a: Res, move b: Res) -> i27 { log = 9; return 9 }
        func binary() -> i27 {
            val local = Res { id: 1 }
            return read(Res { id: 2 }) + (if true { return 0; 9 } else { 9 })
        }
        func nested() -> i27 {
            val outer = Nested {
                first: Res { id: 1 },
                pair: Pair {
                    first: Res { id: 2 },
                    second: Res { id: if true { return 0; 9 } else { 9 } }
                }
            }
            return -1
        }
        func variant() -> i27 {
            val c = Choice.Pair(Res { id: 3 }, Res { id: if true { return 0; 9 } else { 9 } })
            return -1
        }
        func vector() -> i27 {
            val v = [Res { id: 4 }, Res { id: 5 }, Res { id: if true { return 0; 9 } else { 9 } }]
            return -1
        }
        func call_args() -> i27 {
            return take(Res { id: 6 }, Res { id: if true { return 0; 9 } else { 9 } })
        }
        func main() -> i27 {
            if binary() != 0 or log != 21 { return -1 }
            log = 0
            if nested() != 0 or log != 21 { return -2 }
            log = 0
            if variant() != 0 or log != 3 { return -3 }
            log = 0
            if vector() != 0 or log != 54 { return -4 }
            log = 0
            if call_args() != 0 or log != 6 { return -5 }
            return 100
        }
        ",
        100,
    );
}

#[test]
fn ownership_loop_exits_unwind_partial_values_and_outer_temporaries() {
    assert_ownership_program(
        "
        struct Pair { val first: Res, val second: Res }
        func read(r: Res) -> i27 { return r.id }
        func run() -> i27 {
            val keep = Res { id: 9 }
            var i = 0
            loop {
                i += 1
                val x = read(Res { id: 1 }) + Pair {
                    first: Res { id: 2 },
                    second: Res { id: if i == 1 { continue; 0 } else { break; 0 } }
                }.first.id
            }
            if log != 2121 { return -1 }
            return 0
        }
        func main() -> i27 {
            if run() != 0 { return -2 }
            return log
        }
        ",
        21219,
    );
}

#[test]
fn ownership_match_arm_results_precede_body_and_pattern_drops() {
    assert_ownership_program(
        "
        enum Choice { Some(val a: Res, val b: Res), Empty }
        func moved() -> i27 {
            val saved = match true {
                true -> { val r = Res { id: 8 }; move r }
                false -> Res { id: 9 }
            }
            if log != 0 { return -1 }
            return saved.id
        }
        func main() -> i27 {
            val b = match true {
                true -> { val r = Res { id: 7 }; log }
                false -> 0
            }
            if b != 0 or log != 7 { return -1 }
            log = 0
            val t = match 0t+ {
                0t- -> 0
                0t0 -> 0
                0t+ -> { val r = Res { id: 6 }; log }
            }
            if t != 0 or log != 6 { return -2 }
            log = 0
            val choice = Choice.Some(Res { id: 1 }, Res { id: 2 })
            val e = match move choice {
                Choice.Some(bound, _) -> { val r = Res { id: 3 }; log }
                Choice.Empty -> 0
            }
            if e != 2 or log != 231 { return -3 }
            log = 0
            if moved() != 8 or log != 8 { return -4 }
            return 100
        }
        ",
        100,
    );
}

#[test]
fn ownership_replacement_through_var_parameters_projections_and_pointers() {
    assert_ownership_program(
        "
        struct Wrap { var r: Res }
        func replace(var r: Res) -> unit { r = Res { id: 2 } }
        func make_from_borrow(r: Res, n: i27) -> Res {
            log = log * 10 + 9
            return Res { id: r.id + n }
        }
        func replace_from_borrow(var r: Res) -> unit { r = make_from_borrow(r, 3) }
        func borrowed() -> i27 {
            var r = Res { id: 1 }
            replace(r)
            if log != 1 or r.id != 2 { return -1 }
            replace_from_borrow(r)
            if log != 192 { return -2 }
            return r.id
        }
        func pointers() -> i27 {
            var r = Res { id: 3 }
            var w = Wrap { r: Res { id: 4 } }
            unsafe {
                val p = var_ptr_of(r)
                *p = Res { id: 2 }
                val wp = var_ptr_of(w)
                (*wp).r = Res { id: 2 }
            }
            if log != 34 { return -1 }
            return r.id + w.r.id
        }
        func index_from(r: Res) -> i27 { return r.id - 8 }
        func projections() -> i27 {
            var w = Wrap { r: Res { id: 6 } }
            var v = [Res { id: 7 }]
            w.r = Res { id: 1 }
            v[index_from(Res { id: 8 })] = Res { id: 2 }
            if log != 678 { return -1 }
            return w.r.id + v[0].id
        }
        func main() -> i27 {
            if borrowed() != 5 or log != 1925 { return -1 }
            log = 0
            if pointers() != 4 or log != 3422 { return -2 }
            log = 0
            if projections() != 3 or log != 67821 { return -3 }
            return 100
        }
        ",
        100,
    );
}
