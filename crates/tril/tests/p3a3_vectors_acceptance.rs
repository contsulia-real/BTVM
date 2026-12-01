//! P3-A3 acceptance tests: fixed vectors `vec<T, N>`, destination-driven zero-temp fusion,
//! static temp-slot liveness reuse, native TCIM arithmetic/reductions/`select3`, `N=0` safety,
//! indexing with bounds checking, and vector borrow/type validation.

use btvm::vm::{ExecState, FaultKind, ScheduleMode, Vm};
use tasm::assemble;
use tasm::disassemble;
use tril::mir::MirStmt;
use tril::types::Type;

fn run_tril(src: &str) -> (i64, ExecState, Vm, String) {
    let tasm = tril::compile_to_tasm(src).unwrap_or_else(|e| panic!("compile failed: {e}\n{src}"));
    let tef = tril::compile_to_tef(src).unwrap_or_else(|e| panic!("assemble failed: {e}\n{tasm}"));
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
    (code, last_state, vm, tasm)
}

#[test]
fn destination_driven_zero_temp_vec_fusion_and_showcase_demo() {
    let fusion_src = "
        func fuse_left(a: vec<i27, 4>, b: vec<i27, 4>, c: vec<i27, 4>) -> i27 {
            var fused: vec<i27, 4> = (a + b) * c
            fused += a
            return fused.sum()
        }

        func fuse_right(a: vec<i27, 4>, b: vec<i27, 4>, c: vec<i27, 4>) -> i27 {
            val res: vec<i27, 4> = a + (b * c)
            return res.sum()
        }

        func main() -> i27 {
            val a: vec<i27, 4> = [1, 2, 3, 4]
            val b: vec<i27, 4> = [5, 6, 7, 8]
            val c: vec<i27, 4> = [2, 2, 2, 2]
            val mask: vec<trit, 4> = [0t-, 0t0, 0t+, 0t+]

            var fused: vec<i27, 4> = (a + b) * c
            fused += a
            val picked: vec<i27, 4> = select3(mask, a, b, fused)
            val total: i27 = picked dot fused
            // total = 1434, fuse_left = 13+18+23+28 = 82, fuse_right = 11+14+17+20 = 62 -> 1578
            return total + fuse_left(a, b, c) + fuse_right(a, b, c)
        }
    ";
    let mir = tril::compile_to_mir(fusion_src).unwrap();
    for sym in ["fuse_left", "fuse_right"] {
        let f = mir.funcs.iter().find(|f| f.symbol == sym).unwrap();
        let has_vec_temp = f
            .locals
            .iter()
            .any(|l| l.name.starts_with("__t") && matches!(l.ty, Type::Vec(_)));
        assert!(
            !has_vec_temp,
            "expected zero vector temporary slots in `{sym}`, got:\n{mir}"
        );
        let has_vec_copy = f.blocks.iter().any(|bb| {
            bb.stmts
                .iter()
                .any(|s| matches!(s, MirStmt::Copy { dst, .. } if matches!(dst.ty, Type::Vec(_))))
        });
        assert!(
            !has_vec_copy,
            "expected zero redundant vector COPY in `{sym}`, got:\n{mir}"
        );
    }

    let (code, state, vm, tasm) = run_tril(fusion_src);
    assert_eq!(state, ExecState::Halted);
    assert!(!vm.any_faulted());
    assert_eq!(code, 1578);
    assert!(tasm.contains("SEL3.27"));
    assert!(tasm.contains("DOT.27"));
    assert!(tasm.contains("SUM.27"));
    assert!(tasm.contains(", 4\n") || tasm.contains(", 4\r\n"));
}

#[test]
fn static_temp_slot_liveness_reuse_packs_large_vectors() {
    let src = "
        func dot_chain(n: i27) -> i27 {
            val a: vec<i27, 256> = [1; 256]
            val b: vec<i27, 256> = [2; 256]
            val c: vec<i27, 256> = [3; 256]
            val d: vec<i27, 256> = [4; 256]

            // Four independent sequential compound expressions creating large intermediate vectors:
            val s0: i27 = ((a + b) * (c - d)) dot (a + c)
            val s1: i27 = ((b + c) * (d - a)) dot (b + d)
            val s2: i27 = ((c + d) * (a - b)) dot (c + a)
            val s3: i27 = ((d + a) * (b - c)) dot (d + b)

            var acc: i27 = 0
            var i: i27 = 0
            while i < n {
                val loop_dot: i27 = (a + b) dot (c + d)
                acc += loop_dot
                i += 1
            }
            // s0: (3 * -1) * 4 * 256 = -3072
            // s1: (5 * 3) * 6 * 256 = 23040
            // s2: (7 * -1) * 4 * 256 = -7168
            // s3: (5 * -1) * 6 * 256 = -7680
            // s0+s1+s2+s3 = 5120
            // loop (n=2): 2 * (3 * 7 * 256) = 10752 -> total = 15872
            return s0 + s1 + s2 + s3 + acc
        }

        func main() -> i27 {
            return dot_chain(2)
        }
    ";
    let mir = tril::compile_to_mir(src).unwrap();
    let f = mir.funcs.iter().find(|f| f.symbol == "dot_chain").unwrap();
    let total_unpacked_trits: i64 = f
        .locals
        .iter()
        .map(|l| i64::from(mir.types.width_trits(l.ty)))
        .sum();
    // 4 user vecs (27,648T) + at least 3 temp vecs reused (saving > 60,000T over unpacked temps!)
    assert!(
        f.locals_trits < total_unpacked_trits - 40_000,
        "expected temp-slot liveness packing to reclaim >40kT: packed={}T, unpacked={}T",
        f.locals_trits,
        total_unpacked_trits
    );

    let (code, state, vm, _) = run_tril(src);
    assert_eq!(state, ExecState::Halted);
    assert!(!vm.any_faulted());
    assert_eq!(code, 15_872);
}

#[test]
fn vector_eval_width_separation_trit_logic_floats_and_select3() {
    let src = "
        func main() -> i27 {
            // vec<i3, 4>: arithmetic wraps inside i3 [-13, 13], then sum widens losslessly to i27
            val a3: vec<i3, 4> = [13, -13, 5, 10]
            val b3: vec<i3, 4> = [1, -1, 10, 5]
            val s3: i27 = (a3 + b3).sum() as i27 // (-13 + 13 - 12 - 12) = -24 -> bmod 27 = +3

            // vec<i9, 3> & i3 dot
            val c3: vec<i3, 4> = [2, 3, 4, 5]
            val d3: i27 = (c3 dot [2, 2, 2, 2]) as i27 // 28 bmod 27 = 1
            val v9: vec<i9, 3> = [100, -100, 50]
            val s9: i27 = v9.sum() as i27

            // vec<trit, 4> ternary logic + SEL3.1 / SEL3.3 / SEL3.9
            val m: vec<trit, 4> = [0t-, 0t0, 0t+, 0t+]
            val t1: vec<trit, 4> = [0t-, 0t0, 0t+, 0t+]
            val t2: vec<trit, 4> = [0t+, 0t0, 0t+, 0t-]
            val tand_sum: i27 = (t1 & t2).sum() as i27 // (-1 + 0 + 1 - 1) = -1 (R_1)
            val tor_sum: i27 = (t1 | t2).sum() as i27  // (1 + 0 + 1 + 1) = 3 -> R_1(3) = 0
            val tm: vec<trit, 4> = (t1 & t2) xor (~t1)
            // t1&t2 = [-,0,+,-], ~t1 = [+,0,-,-], xor = [0,0,0,1] -> sum = 1
            val sel1: vec<trit, 4> = select3(m, t1, t2, tm) // [-, 0, 0, +] -> sum = 0
            val sel3_i3: vec<i3, 4> = select3(m, [1, 1, 1, 1], [2, 2, 2, 2], [3, 3, 3, 3]) // 1+2+3+3 = 9
            val sel3_i9: vec<i9, 4> = select3(m, [10, 10, 10, 10], [20, 20, 20, 20], [30, 30, 30, 30]) // 90

            // f54 vector arithmetic + unary neg + fallback select3 loop (non-native 54T width)
            val f1: vec<f54, 4> = [1.0, 2.0, 3.0, 4.0]
            val f2: vec<f54, 4> = [0.5, 1.0, 1.5, 2.0]
            val fcalc: vec<f54, 4> = -(f1 - f2) * [2.0, 2.0, 2.0, 2.0] // [-1.0, -2.0, -3.0, -4.0]
            val fpick: vec<f54, 4> = select3(m, f1, f2, fcalc) // [1.0, 1.0, -3.0, -4.0] -> fpick[2] = -3.0
            val fi: i27 = fpick[2] to i27

            // 3 + 1 + 50 + (-1 + 0) + 1 + 0 + 9 + 90 - 3 = 150
            return s3 + d3 + s9 + tand_sum + tor_sum + (tm.sum() as i27) + (sel1.sum() as i27) + (sel3_i3.sum() as i27) + (sel3_i9.sum() as i27) + fi
        }
    ";
    let (code, state, vm, tasm) = run_tril(src);
    assert_eq!(state, ExecState::Halted);
    assert!(!vm.any_faulted());
    assert_eq!(code, 150);
    assert!(tasm.contains("SEL3.1"));
    assert!(tasm.contains("SEL3.3"));
    assert!(tasm.contains("SEL3.9"));
    assert!(tasm.contains("FNEG.54"));
    assert!(tasm.contains("FMUL.54"));
}

#[test]
fn tdot_both_operand_orders_and_left_to_right_eval() {
    let src = "
        var eval_log: i27 = 0

        func make_trits() -> vec<trit, 4> {
            eval_log = eval_log * 10 + 1
            return [0t+, 0t-, 0t0, 0t+]
        }

        func make_ints() -> vec<i27, 4> {
            eval_log = eval_log * 10 + 2
            return [10, 20, 30, 40]
        }

        func main() -> i27 {
            val ints: vec<i27, 4> = [10, 20, 30, 40]
            val wts: vec<trit, 4> = [0t+, 0t-, 0t0, 0t+]
            val r1: i27 = ints tdot wts // 10 - 20 + 0 + 40 = 30
            val r2: i27 = wts tdot ints // swapped cleanly to TDOT(ints, wts) = 30

            val ints9: vec<i9, 3> = [5, 7, 9]
            val r3: i27 = ([0t+, 0t+, 0t-] tdot ints9) as i27 // 5 + 7 - 9 = 3

            // Left-to-right side-effect evaluation even when LHS is trit vec and hardware swaps operands!
            val r4: i27 = make_trits() tdot make_ints() // log = 12, result = 30

            // 30 + 30 + 3 + 30 + 12 = 105
            return r1 + r2 + r3 + r4 + eval_log
        }
    ";
    let (code, state, vm, tasm) = run_tril(src);
    assert_eq!(state, ExecState::Halted);
    assert!(!vm.any_faulted());
    assert_eq!(code, 105);
    assert!(tasm.contains("TDOT.27"));
    assert!(tasm.contains("TDOT.9"));
}

#[test]
fn zero_length_vector_safety() {
    let src = "
        val G_EMPTY: vec<i27, 0> = []
        val G_REP_EMPTY: vec<i27, 0> = [99; 0]

        struct Holder {
            val empty: vec<i27, 0>
            var count: i27
        }

        var side: i27 = 0
        func bump(x: i27) -> i27 {
            side += x
            return x
        }

        func roundtrip_empty(v: vec<i27, 0>) -> vec<i27, 0> {
            return v
        }

        func main() -> i27 {
            val a: vec<i27, 0> = roundtrip_empty(G_EMPTY)
            val b: vec<i27, 0> = G_REP_EMPTY
            val t: vec<trit, 0> = []
            val c: vec<i27, 0> = -(a + b) * [bump(7); 0]
            val d: vec<i27, 0> = select3(t, a, b, c)
            val h: Holder = Holder { empty: d, count: 5 }
            return h.empty.len() + d.sum() + (a dot c) + (a tdot t) + (t tdot c) + h.count + side
        }
    ";
    let (code, state, vm, tasm) = run_tril(src);
    assert_eq!(state, ExecState::Halted);
    assert!(!vm.any_faulted());
    assert_eq!(code, 12); // h.count=5 + side=7
    for line in tasm.lines() {
        let trimmed = line.trim();
        assert!(
            !(trimmed.ends_with(", 0")
                && !trimmed.starts_with("FILL")
                && !trimmed.starts_with("TRAP")
                && !trimmed.starts_with(".zero")),
            "found illegal zero-length vector/copy instruction in TASM: {trimmed}\n{tasm}"
        );
    }
}

#[test]
fn vector_indexing_bounds_check_and_aliasing() {
    let valid = "
        struct Cell { var x: i27, var arr: vec<i27, 3> }

        var idx_calls: i27 = 0
        func next_idx() -> i27 {
            idx_calls += 1
            return 2
        }

        func swap_i27(var a: i27, var b: i27) -> unit {
            val tmp: i27 = a
            a = b
            b = tmp
        }

        func bump_vec(v: vec<i27, 4>) -> vec<i27, 4> {
            return v + [1, 1, 1, 1]
        }

        func main() -> i27 {
            var v: vec<i27, 4> = [10, 20, 30, 40]
            swap_i27(v[0], v[1]) // [20, 10, 30, 40]
            v[next_idx()] += 5   // calls next_idx() ONCE: [20, 10, 35, 40]

            // Exact aliasing: d = d + (b * c), d = (a + b) * d, aliased sret
            var d: vec<i27, 4> = [1, 2, 3, 4]
            d = d + ([2; 4] * [3; 4]) // [7, 8, 9, 10]
            d = ([1; 4] + [1; 4]) * d // [14, 16, 18, 20]
            d = bump_vec(d)           // [15, 17, 19, 21] -> sum = 72

            // Repeat loop (> 8 elements)
            val big: vec<i27, 12> = [idx_calls + 2; 12] // 3 * 12 = 36

            // Nested vec & struct array indexing
            var m: vec<vec<i27, 3>, 2> = [[1, 2, 3], [4, 5, 6]]
            val row_idx: i27 = 1
            val col_idx: i27 = 2
            m[row_idx][col_idx] += 10 // 16

            var cell: Cell = Cell { x: 0, arr: [1, 2, 3] }
            cell.arr[row_idx] = 8
            val cell_sum: i27 = cell.arr.sum() // 1 + 8 + 3 = 12

            // v[2]=35 + v[0]=20 + d.sum=72 + big.sum=36 + m[1][2]=16 + cell_sum=12 + idx_calls=1 = 192
            return v[2] + v[0] + d.sum() + big.sum() + m[1][2] + cell_sum + idx_calls
        }
    ";
    let (code, state, vm, _) = run_tril(valid);
    assert_eq!(state, ExecState::Halted);
    assert!(!vm.any_faulted());
    assert_eq!(code, 192);

    // Runtime out-of-bounds traps cleanly with SoftwareTrap
    let oob_programs = [
        "func main() -> i27 { val v: vec<i27, 4> = [1, 2, 3, 4]; val i: i27 = -1; return v[i] }",
        "func main() -> i27 { val v: vec<i27, 4> = [1, 2, 3, 4]; return v[4] }",
        "func main() -> i27 { val v: vec<i27, 0> = []; return v[0] }",
        "func main() -> i27 { var v: vec<i27, 3> = [1, 2, 3]; val i: i27 = 3; v[i] = 9; return 0 }",
    ];
    for oob in oob_programs {
        let (_, fstate, fvm, _) = run_tril(oob);
        assert_eq!(fstate, ExecState::Faulted, "expected OOB trap:\n{oob}");
        assert_eq!(fvm.fault().unwrap().kind, FaultKind::SoftwareTrap);
    }
}

#[test]
fn rejects_a3_invalid_vector_programs() {
    let invalid_cases = [
        // §3.1 zero-width container element prohibitions
        "func main() -> i27 { val a: vec<unit, 4> = [0; 4]; return 0 }",
        "func main() -> i27 { val a: vec<vec<i27, 0>, 4> = [[]; 4]; return 0 }",
        "struct Zero { val z: vec<i27, 0> }\nfunc main() -> i27 { val a: vec<Zero, 2> = [Zero { z: [] }; 2]; return 0 }",
        // Value cycle through vec<T, N>
        "struct Cycle { val children: vec<Cycle, 2> }\nfunc main() -> i27 { return 0 }",
        "struct Cycle0 { val children: vec<Cycle0, 0> }\nfunc main() -> i27 { return 0 }",
        // Length / element type mismatches
        "func main() -> i27 { val a: vec<i27, 3> = [1, 2, 3]; val b: vec<i27, 4> = [1, 2, 3, 4]; val c = a + b; return 0 }",
        "func main() -> i27 { val a: vec<i27, 3> = [1, 2, 3]; val b: vec<i9, 3> = [1, 2, 3]; return a dot b }",
        "func main() -> i27 { val a: vec<i27, 3> = [1, 2, 3]; val w: vec<trit, 4> = [0t+; 4]; return a tdot w }",
        "func main() -> i27 { val m: vec<trit, 3> = [0t+; 3]; val a: vec<i27, 4> = [1; 4]; val r = select3(m, a, a, a); return 0 }",
        // Float `%`, `sum`, `dot`, `tdot` rejected
        "func main() -> i27 { val a: vec<f27, 2> = [1.0, 2.0]; val b: vec<f27, 2> = [1.0, 2.0]; val c = a % b; return 0 }",
        "func main() -> i27 { val a: vec<f27, 2> = [1.0, 2.0]; val s = a.sum(); return 0 }",
        "func main() -> i27 { val a: vec<f27, 2> = [1.0, 2.0]; val s = a dot a; return 0 }",
        "func main() -> i27 { val a: vec<f27, 2> = [1.0, 2.0]; val w: vec<trit, 2> = [0t+; 2]; val s = a tdot w; return 0 }",
        // Mutating borrowed `val` param vector element or whole-rebinding `val` vector
        "func f(v: vec<i27, 3>) -> unit { v[0] = 9 }\nfunc main() -> i27 { val v: vec<i27, 3> = [1, 2, 3]; f(v); return 0 }",
        "func f(v: vec<i27, 3>) -> unit { v[0] += 1 }\nfunc main() -> i27 { val v: vec<i27, 3> = [1, 2, 3]; f(v); return 0 }",
        "func main() -> i27 { val v: vec<i27, 3> = [1, 2, 3]; v = [4, 5, 6]; return 0 }",
        // Overlapping `var` borrows on vector elements
        "func swap(var a: i27, var b: i27) -> unit {}\nfunc main() -> i27 { var v: vec<i27, 3> = [1, 2, 3]; swap(v[1], v[1]); return 0 }",
        "func swap(var a: i27, var b: i27) -> unit {}\nfunc main() -> i27 { var v: vec<i27, 3> = [1, 2, 3]; val i: i27 = 0; val j: i27 = 1; swap(v[i], v[j]); return 0 }",
        "func swap(var a: i27, var b: i27) -> unit {}\nfunc main() -> i27 { var v: vec<i27, 3> = [1, 2, 3]; val i: i27 = 0; swap(v[i], v[0]); return 0 }",
        "func f(var v: vec<i27, 3>, x: i27) -> unit {}\nfunc main() -> i27 { var v: vec<i27, 3> = [1, 2, 3]; f(v, v[0]); return 0 }",
        "var gv: vec<i27, 2> = [1, 2]\nfunc poke(var x: i27) -> unit { gv[0] = 9 }\nfunc main() -> i27 { poke(gv[1]); return 0 }",
        // Non-int index, empty [] without hint, negative length
        "func main() -> i27 { val v: vec<i27, 2> = [1, 2]; return v[true] }",
        "func main() -> i27 { val v = []; return 0 }",
        "func main() -> i27 { val v: vec<i27, -1> = []; return 0 }",
        // Verify PlaceRoot import used cleanly
        "func main() -> i27 { val x: vec<i27, 2> = [1, 2, 3]; return 0 }",
        // Borrowed `val` param cannot invoke `var self` method even with indexed receiver
        "func i27.bump(var self, n: i27) -> unit { self += n }\nfunc f(v: vec<i27, 2>) -> unit { v[0].bump(1) }\nfunc main() -> i27 { val v: vec<i27, 2> = [1, 2]; f(v); return 0 }",
    ];
    for bad in invalid_cases {
        assert!(
            tril::compile_to_tef(bad).is_err(),
            "expected compile error for:\n{bad}"
        );
    }
}

#[test]
fn p3a3_review_fixes_len_side_effects_single_check_and_large_global() {
    // 1. `.len()` must evaluate side-effecting receivers, deferred inits, and potential OOB traps.
    let len_side_effect_src = "
        var count: i27 = 0

        func make_vec() -> vec<i27, 3> {
            count += 1
            return [1, 2, 3]
        }

        func main() -> i27 {
            val x: i27
            val n: i27 = make_vec().len()
            val m: i27 = [if true { x = 10; 1 } else { x = 20; 2 }, 3].len()
            return n + count + x + m
        }
    ";
    let (code, state, vm, _) = run_tril(len_side_effect_src);
    assert_eq!(state, ExecState::Halted);
    assert!(!vm.any_faulted());
    assert_eq!(code, 16); // n=3 + count=1 + x=10 + m=2

    let len_trap_src = "
        func main() -> i27 {
            val mat: vec<vec<i27, 2>, 2> = [[1, 2], [3, 4]]
            val oob: i27 = 5
            return mat[oob].len()
        }
    ";
    let (_, tstate, tvm, _) = run_tril(len_trap_src);
    assert_eq!(tstate, ExecState::Faulted);
    assert_eq!(tvm.fault().unwrap().kind, FaultKind::SoftwareTrap);

    // 2. `var self` method receiver and `cmp` receiver must not be typechecked twice (single deferred `val` init).
    let single_check_src = "
        func i27.bump(var self, n: i27) -> unit {
            self += n
        }

        func main() -> i27 {
            var v: vec<i27, 2> = [1, 2]
            val i: i27
            v[if true { i = 0; 0 } else { i = 1; 1 }].bump(5)

            val j: i27
            val ord: i27 = ((if true { j = 10; 2 } else { j = 20; 3 }) cmp 5) as i27
            return v[i] + j + ord
        }
    ";
    let (code, state, vm, _) = run_tril(single_check_src);
    assert_eq!(state, ExecState::Halted);
    assert!(!vm.any_faulted());
    assert_eq!(code, 15); // v[0]=6 + j=10 + ord=-1

    // 3. Large static globals (>1,000,000T) alongside `.ro` float data avoid `.ro`/`.data`/`code` overlap.
    let large_global_src = "
        val f_ro: f54 = 3.5
        var big_data: vec<i27, 80000> = [0; 80000]

        func main() -> i27 {
            big_data[0] = 17
            big_data[79999] = 25
            return big_data[0] + big_data[79999] + (f_ro to i27)
        }
    ";
    let (code, state, vm, tasm) = run_tril(large_global_src);
    assert_eq!(state, ExecState::Halted);
    assert!(!vm.any_faulted());
    assert_eq!(code, 45); // 17 + 25 + 3
    assert!(tasm.contains(".reserve 2160000"));
}
