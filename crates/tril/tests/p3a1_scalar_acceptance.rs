//! P3-A1 acceptance tests: Lexer, LL+Pratt Parser, Type/Init Checker, Place-based TCIM-MIR,
//! ATI v1 scalar codegen, BTVM execution, lossless TASM/disassembler round-trip, and `tric` CLI.

use btvm::assembler::assemble;
use btvm::disassembler::disassemble;
use btvm::vm::{ExecState, FaultKind, ScheduleMode, Vm};

fn run_tril(src: &str) -> (i64, ExecState, Vm) {
    let tasm = tril::compile_to_tasm(src).unwrap_or_else(|e| panic!("compile failed: {e}\n{src}"));
    let tef = tril::compile_to_tef(src).unwrap_or_else(|e| panic!("assemble failed: {e}\n{tasm}"));
    // Verify emitted TASM assembles identically and round-trips losslessly through BTVM disassembler.
    assert_eq!(assemble(&tasm).unwrap(), tef);
    assert_eq!(assemble(&disassemble(&tef)).unwrap(), tef);

    let mut last_code = None;
    let mut last_state = ExecState::Running;
    let mut last_vm = None;
    for mode in [ScheduleMode::RoundRobin, ScheduleMode::BankParallel] {
        let mut vm = Vm::load(&tef).unwrap();
        vm.set_schedule_mode(mode);
        let state = vm.run();
        if let Some(prev) = last_code {
            assert_eq!(vm.exit_code(), prev, "scheduler mismatch");
        }
        last_code = Some(vm.exit_code());
        last_state = state;
        last_vm = Some(vm);
    }
    let vm = last_vm.unwrap();
    let code = vm.exit_code().unwrap_or(0);
    (code, last_state, vm)
}

#[test]
fn operand_eval_width_wraparound_and_dual_operators() {
    // 1. i3(13) + i3(1) wraps in i3 -> -13, THEN losslessly widens to i27 = -13 (never 14!).
    // 2. Untyped `1` adopts peer operand `i3`: `a + 1 == -13`.
    // 3. Word operators `add`, `sub`, `mul`, `div`, `mod`, `and`, `or`, `not`, `xor`, `is`, `is_not`.
    let src = "
        func main() -> i27 {
            val a: i3 = 13
            val b: i3 = 1
            val wrapped_vars: i27 = a + b
            val wrapped_lit: i27 = a + 1

            val q1: i27 = 29 / 4
            val q2: i27 = 29 div 4
            val r1: i27 = -29 % 4
            val r2: i27 = -29 mod 4

            val ok: bool = (q1 is q2) and (r1 is r2) and (not (q1 is_not 7))
            val check: i27 = if (ok is true) && !(wrapped_vars != wrapped_lit) {
                wrapped_lit + q2 + r2
            } else {
                999
            }
            // -13 + 7 + (-1) = -7
            return check
        }
    ";
    let (code, state, vm) = run_tril(src);
    assert_eq!(state, ExecState::Halted);
    assert!(!vm.any_faulted());
    assert_eq!(code, -7);
}

#[test]
fn trit_logic_and_exhaustive_three_way_match_stmt_and_expr() {
    let src = "
        func eval_trit(s: trit) -> i27 {
            val res: i27 = match s {
                0t- -> -100
                0t0 -> 0
                0t+ -> 100
            }
            return res
        }

        func main() -> i27 {
            val p: i1 = 0t+
            val q: trit = 0t0
            val k_and: trit = p & q         // min(+, 0) = 0
            val k_or: trit = p | q          // max(+, 0) = +
            val k_not: trit = ~p            // -
            val k_xor: trit = p ^ 0t+       // +1 + +1 = -1 (bmod 3)

            var acc: i27 = 0
            match k_and {
                0t- -> acc -= 1, 0t0 -> acc += 10, _ -> acc += 100
            }
            match k_or { 0t- -> acc += 1, 0t+ -> acc += 20, _ -> acc += 3 }

            return acc + eval_trit(k_not) + eval_trit(k_xor) + (true to trit)
        }
    ";
    // acc = 10 + 20 = 30; eval_trit(-) = -100; eval_trit(-) = -100; true to trit = +1 => -169
    let (code, state, _) = run_tril(src);
    assert_eq!(state, ExecState::Halted);
    assert_eq!(code, -169);
}

#[test]
fn float_btf_exact_literals_conversions_and_nan_ordering() {
    let src = "
        func main() -> i27 {
            val a: f27 = 1.5
            val b: f54 = a as f54
            val c: f54 = b + 2.25       // 3.75 -> trunc 3
            val back27: f27 = c to f27
            val from_int: f27 = 5 to f27
            val neg_val: f27 = -from_int

            // Division by 0.0 yields +Inf in BTF (trap-free!)
            val inf: f54 = 1.0 / 0.0
            val nan_val: f54 = 0.0 / 0.0
            val ord_ok: bool = (inf > 1000.0) and not (nan_val == nan_val) and (nan_val != nan_val) and not (nan_val < 1.0) and not (nan_val >= 0.0)

            val small: i9 = 27
            val wide: i27 = small as i27
            val narrowed: i3 = 14 to i3 // 14 = 27 - 13 -> bmod(27) = -13

            val t_sum: i27 = (back27 to i27) + (neg_val to i9) + (wide to i27) + narrowed
            if ord_ok is true {
                return t_sum // 3 + (-5) + 27 + (-13) = 12
            }
            return -1
        }
    ";
    let (code, state, vm) = run_tril(src);
    assert_eq!(state, ExecState::Halted);
    assert!(!vm.any_faulted());
    assert_eq!(code, 12);
}

#[test]
fn bool_short_circuit_avoids_divide_by_zero_and_loops_control_flow() {
    // 1. Short-circuit `false and (1 / 0 == 0)` and `true or (1 / 0 == 0)` MUST NOT divide by zero!
    // 2. Integer division by zero triggers hardware `DivisionByZero` Fault cleanly.
    let src = "
        var global_acc: i27 = 10

        func bump(delta: i27) -> unit {
            global_acc += delta
        }

        func main() -> i27 {
            val safe_a: bool = false and ((1 / 0) == 0)
            val safe_b: bool = true || ((1 % 0) == 0)
            if safe_a || not safe_b {
                return 999
            }

            var i: i9 = 0
            while i < 6 {
                i += 1
                if i == 2 {
                    continue
                }
                if i == 5 {
                    break
                }
                bump i // prefix call (1 arg)
            }
            // Adds 1 + 3 + 4 = 8 to global_acc(10) = 18; loop with break adds 2
            var k: i27 = 0
            loop {
                k += 1
                if k is 2 {
                    break
                }
            }
            return global_acc + k
        }
    ";
    let (code, state, vm) = run_tril(src);
    assert_eq!(state, ExecState::Halted);
    assert!(!vm.any_faulted());
    assert_eq!(code, 20);

    // Verify integer division by zero triggers precise DivisionByZero Fault.
    let div0 = "func main() -> i27 { return 10 / (2 - 2) }";
    let (_, fault_state, fault_vm) = run_tril(div0);
    assert_eq!(fault_state, ExecState::Faulted);
    assert_eq!(fault_vm.fault().unwrap().kind, FaultKind::DivisionByZero);
}

#[test]
fn ati_recursion_nested_local_funcs_and_multi_width_params() {
    let src = "
        func fib(n: i27) -> i27 {
            if n <= 1 {
                return n
            }
            return fib(n - 1) + fib(n - 2)
        }

        func gcd(a: i27, b: i27) -> i27 {
            if b is 0 {
                return a
            }
            return gcd(b, a % b)
        }

        func pack_test(t: trit, s: i3, m: i9, flag: bool) -> i27 {
            func helper(x: i9) -> i9 {
                return x * 2
            }
            val base: i9 = helper m
            return (t as i27) + (s as i27) + base + (if flag is true { 1 } else { -1 })
        }

        func main() -> i27 {
            // fib(10) = 55, gcd(48, 18) = 6, pack_test(0t-, 2, 10, true) = -1 + 2 + 20 + 1 = 22
            return fib(10) + gcd(48, 18) + pack_test(0t-, 2, 10, true)
        }
    ";
    let (code, state, vm) = run_tril(src);
    assert_eq!(state, ExecState::Halted);
    assert!(!vm.any_faulted());
    assert_eq!(code, 83);
}

#[test]
fn rejects_type_init_isolation_and_syntax_violations() {
    let invalid_cases = [
        // bool != trit isolation
        "func main() -> i27 { val b: bool = true; if b is -1 { return 1 }; return 0 }",
        "func main() -> i27 { val t: trit = 0t+; if t { return 1 }; return 0 }",
        "func main() -> i27 { val b: bool = true; val t: trit = b as trit; return 0 }",
        "func main() -> i27 { val t: trit = 0t0; val b: bool = t to bool; return 0 }",
        // float `%` disallowed
        "func main() -> i27 { val x: f54 = 5.0 % 2.0; return 0 }",
        // `and`/`or`/`not` disallowed on trit; `&`/`|` disallowed on bool
        "func main() -> i27 { val t: trit = 0t+ and 0t0; return 0 }",
        "func main() -> i27 { val b: bool = true & false; return 0 }",
        // non-exhaustive trit match
        "func main() -> i27 { val t: trit = 0t0; match t { 0t- -> return 1, 0t+ -> return 2 }; return 0 }",
        // immutable val reassignment & uninitialized read & branch-partial init & missing return
        "func main() -> i27 { val x: i27 = 1; x = 2; return x }",
        "func main() -> i27 { var x: i27; return x }",
        "func main() -> i27 { var x: i27; if true { x = 1 }; return x }",
        "func main() -> i27 { val x: i27; if true { x = 1 } else { x = 2 }; x = 3; return x }",
        "func f(a: i27) -> i27 { if a > 0 { return 1 } }\nfunc main() -> i27 { return f(1) }",
        // explicit `val` in function params forbidden
        "func f(val a: i27) -> i27 { return a }\nfunc main() -> i27 { return f(1) }",
        // reserved word operator cannot be a variable
        "func main() -> i27 { val div: i27 = 1; return div }",
        // chained comparisons forbidden
        "func main() -> i27 { if 1 < 2 < 3 { return 1 }; return 0 }",
        // lossy narrowing without `to`
        "func main() -> i27 { val big: i27 = 100; val small: i9 = big; return 0 }",
        // `i27` into `f27` requires `to` (lossy)
        "func main() -> i27 { val x: i27 = 5; val f: f27 = x as f27; return 0 }",
    ];
    for bad in invalid_cases {
        assert!(tril::check(bad).is_err(), "expected error for:\n{bad}");
    }
}

#[test]
fn tric_cli_binary_builds_emits_and_executes() {
    use std::fs;
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("btvm-tril-p3a1-{}-{stamp}", std::process::id()));
    fs::create_dir_all(&root).unwrap();

    let src_path = root.join("fib.tril");
    let tef_path = root.join("fib.tef");
    let src = "
        func step(a: i27, b: i27) -> i27 {
            return (a * 2) + b
        }
        func main() -> i27 {
            val picked: i3
            if true {
                picked = 1
            } else {
                picked = 2
            }
            val a: i3 = 13
            val w: i27 = a + picked // 13 + 1 = -13 in i3!
            return step(w, 68) // -26 + 68 = 42
        }
    ";
    fs::write(&src_path, src).unwrap();

    let tric = env!("CARGO_BIN_EXE_tric");

    let chk = Command::new(tric)
        .arg("check")
        .arg(&src_path)
        .output()
        .unwrap();
    assert!(
        chk.status.success(),
        "{}",
        String::from_utf8_lossy(&chk.stderr)
    );

    let mir_out = Command::new(tric)
        .arg("check")
        .arg(&src_path)
        .arg("--emit=mir")
        .output()
        .unwrap();
    assert!(mir_out.status.success());
    let mir_text = String::from_utf8(mir_out.stdout).unwrap();
    assert!(mir_text.contains("func main"));
    assert!(mir_text.contains("Call"));

    let tasm_out = Command::new(tric)
        .arg("build")
        .arg(&src_path)
        .arg("--emit=tasm")
        .output()
        .unwrap();
    assert!(tasm_out.status.success());
    let tasm_text = String::from_utf8(tasm_out.stdout).unwrap();
    assert!(tasm_text.contains("JAL [FP+0], __fn_main"));

    let build_out = Command::new(tric)
        .arg("build")
        .arg(&src_path)
        .arg("-o")
        .arg(&tef_path)
        .output()
        .unwrap();
    assert!(
        build_out.status.success(),
        "{}",
        String::from_utf8_lossy(&build_out.stderr)
    );

    let bytes = fs::read(&tef_path).unwrap();
    let loaded = btvm::tef::TefProgram::from_bytes(&bytes).unwrap();
    let mut vm = Vm::load(&loaded).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert_eq!(vm.exit_code(), Some(42));

    let _ = fs::remove_dir_all(&root);
}
