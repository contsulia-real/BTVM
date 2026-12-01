//! P3-A2 acceptance tests: structs, enums, full match, `var` params, methods/extensions/infix,
//! unified indirect composite ABI & aliased `sret`, recursion, and guard-aware stack probing.

use btvm::vm::{ExecState, FaultKind, ScheduleMode, Vm};
use tasm::assemble;
use tasm::disassemble;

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
fn structs_methods_extensions_infix_and_headers() {
    let src = "
        struct Color { val hue: i9, val sat: i9, val light: i9 }

        struct Rectangle {
            var x: i9
            var y: i9
            var w: i9
            var h: i9
            var color: Color

            func origin() -> Rectangle {
                return Rectangle {
                    x: 10,
                    y: 4,
                    w: 5,
                    h: 6,
                    color: Color { hue: 1, sat: 2, light: 3 },
                }
            }

            func fill(var self, new_color: Color) -> unit {
                self.color = new_color
            }

            func move_x(var self, dx: i9) -> unit {
                self.x += dx
            }

            func area(self) -> i27 {
                return (self.w as i27) * (self.h as i27)
            }
        }

        func i27.clamp_max(self, limit: i27) -> i27 {
            if self > limit {
                return limit
            }
            return self
        }

        func i9.bump(var self, d: i9) -> unit {
            self += d
        }

        val DEFAULT_COLOR: Color = Color { hue: 1, sat: 2, light: 3 }

        func main() -> i27 {
            var rect: Rectangle = Rectangle.origin()
            val _def: Color = DEFAULT_COLOR
            rect move_x 5
            rect move_x (-2)
            rect.fill(Color { hue: 7, sat: 8, light: 9 })
            // x = 13, y = 4 -> swap fields via fresh literal
            rect = Rectangle {
                x: rect.y,
                y: rect.x,
                w: rect.w,
                h: rect.h,
                color: rect.color,
            }
            var n: i9 = 1
            n.bump(2)
            val hdr_ok: i27 = if (Color { hue: 0, sat: 1, light: 1 }).hue is 0 {
                100
            } else {
                0
            }
            // rect.x=4, rect.y=13, area=30 clamp_max 25 = 25, color.hue=7, n=3, hdr_ok=100 -> 152
            return (rect.x as i27) + (rect.y as i27) + (rect.area() clamp_max 25) + (rect.color.hue as i27) + (n as i27) + hdr_ok
        }
    ";
    let (code, state, vm, _) = run_tril(src);
    assert_eq!(state, ExecState::Halted);
    assert!(!vm.any_faulted());
    assert_eq!(code, 152);
}

#[test]
fn var_scalar_and_composite_params_with_disjoint_fields() {
    let src = "
        struct Pair { var a: i27, var b: i27 }

        func increase(var n: i9) -> unit {
            n += 1
        }

        func swap_i27(var x: i27, var y: i27) -> unit {
            val tmp: i27 = x
            x = y
            y = tmp
        }

        func tweak_pair(var p: Pair, delta: i27) -> unit {
            swap_i27(p.a, p.b)
            p.a += delta
        }

        func main() -> i27 {
            var seed: i9 = 0
            while seed < 4 {
                increase seed
            }
            var p: Pair = Pair { a: 10, b: 30 }
            tweak_pair(p, 5)
            // p.a = 35, p.b = 10, seed = 4 -> 35 * 2 + 10 + 4 = 84
            return (p.a * 2) + p.b + (seed as i27)
        }
    ";
    let (code, state, vm, _) = run_tril(src);
    assert_eq!(state, ExecState::Halted);
    assert!(!vm.any_faulted());
    assert_eq!(code, 84);
}

#[test]
fn tagged_enums_unit_eq_and_exhaustive_full_match() {
    let src = "
        enum FloatOrd { Less, Equal, Greater, Unordered }

        enum Shape {
            Point,
            Circle(val r: i27),
            Box(val w: i9, val h: i9),
        }

        func score_ord(o: FloatOrd) -> i27 {
            return match o {
                FloatOrd.Less -> -10
                FloatOrd.Equal -> 0
                FloatOrd.Greater -> 10
                FloatOrd.Unordered -> 99
            }
        }

        func eval_shape(s: Shape) -> i27 {
            return match s {
                Shape.Point -> 1
                Shape.Circle(r) -> {
                    val double_r: i27 = r * 2
                    double_r + 1
                }
                Shape.Box(w, h) -> (w as i27) * (h as i27)
            }
        }

        func main() -> i27 {
            val o1: FloatOrd = FloatOrd.Greater
            val o2: FloatOrd = FloatOrd.Greater
            val o3: FloatOrd = FloatOrd.Less
            val eq_bonus: i27 = if (o1 is o2) and (o1 is_not o3) { 5 } else { -100 }

            val s1: Shape = Shape.Point
            val s2: Shape = Shape.Circle(12)
            val s3: Shape = Shape.Box(4, 7)
            val wildcard_bind: i27 = match s3 {
                Shape.Box(w, _) -> w as i27
                _ -> 0
            }
            // score_ord(Greater)=10, eq_bonus=5, eval_shape(s1)=1, (s2)=25, (s3)=28, wildcard=4 -> 73
            return score_ord(o1) + eq_bonus + eval_shape(s1) + eval_shape(s2) + eval_shape(s3) + wildcard_bind
        }
    ";
    let (code, state, vm, _) = run_tril(src);
    assert_eq!(state, ExecState::Halted);
    assert!(!vm.any_faulted());
    assert_eq!(code, 73);
}

#[test]
fn predicate_const_bool_and_cmp_match_single_scrutinee() {
    let src = "
        var eval_count: i27 = 0

        func bump_and_pick(v: i3) -> i3 {
            eval_count += 1
            return v
        }

        func is_negative(n: i9) -> bool {
            return n < 0
        }

        func is_big(n: i9) -> bool {
            return n >= 5
        }

        func main() -> i27 {
            val SPECIAL: i3 = 3
            val res: i27 = match bump_and_pick(-2) {
                SPECIAL -> 100
                is_big -> 50
                is_negative -> -20
                _ -> 1
            }

            val b_flag: bool = true
            val b_val: i27 = match b_flag {
                true -> 7
                false -> -7
            }

            val cmp_val: i27 = match 10 cmp 25 {
                0t- -> -3
                0t0 -> 0
                0t+ -> 3
            }

            // res=-20, eval_count=1, b_val=7, cmp_val=-3 -> -15
            return res + eval_count + b_val + cmp_val
        }
    ";
    let (code, state, vm, _) = run_tril(src);
    assert_eq!(state, ExecState::Halted);
    assert!(!vm.any_faulted());
    assert_eq!(code, -15);
}

#[test]
fn unified_indirect_abi_nonstandard_widths_and_aliased_sret() {
    let src = "
        // Non-standard widths: Tiny2 (2T), Pair6 (6T), Mix28 (28T), Triple81 (81T).
        struct Tiny2 { val t: trit, val b: bool }
        struct Pair6 { val a: i3, val b: i3 }
        struct Mix28 { val n: i27, val flag: trit }
        struct Triple81 { var x: i27, var y: i27, var z: i27 }

        var g_pair: Pair6 = Pair6 { a: 2, b: 5 }

        func flip_tiny(t: Tiny2) -> Tiny2 {
            val nb: bool = not t.b
            return Tiny2 { t: ~t.t, b: nb }
        }

        func transform_pair(p: Pair6) -> Pair6 {
            return Pair6 { a: p.a + 1, b: p.b - 1 }
        }

        func update_from_global() -> Pair6 {
            g_pair = Pair6 { a: 9, b: 1 }
            return Pair6 { a: g_pair.a + 1, b: g_pair.b + 1 }
        }

        func fold_sum(n: i27) -> Mix28 {
            if n <= 0 {
                return Mix28 { n: 0, flag: 0t0 }
            }
            val prev: Mix28 = fold_sum(n - 1)
            return Mix28 { n: prev.n + n, flag: 0t+ }
        }

        func sum81(t: Triple81) -> i27 {
            return t.x + t.y + t.z
        }

        func main() -> i27 {
            val t: Tiny2 = flip_tiny(Tiny2 { t: 0t+, b: false })
            val t_ok: i27 = if t.b and ((t.t as i27) == -1) { 10 } else { -999 }

            var local_p: Pair6 = Pair6 { a: 3, b: 8 }
            local_p = transform_pair(local_p) // (4, 7)

            // Aliased global sret: updates g_pair cleanly via temp sret
            g_pair = transform_pair(g_pair) // (3, 4)
            g_pair = update_from_global()   // update_from_global sets (9,1) then returns (10,2)

            val rec: Mix28 = fold_sum(6) // 21, flag=+
            val tr: Triple81 = Triple81 { x: 1, y: 2, z: 3 }

            // 10 + 4 + 7 + 10 + 2 + 21 + 1 + 6 = 61
            return t_ok + (local_p.a as i27) + (local_p.b as i27) + (g_pair.a as i27) + (g_pair.b as i27) + rec.n + (rec.flag as i27) + sum81(tr)
        }
    ";
    let (code, state, vm, _) = run_tril(src);
    assert_eq!(state, ExecState::Halted);
    assert!(!vm.any_faulted());
    assert_eq!(code, 61);
}

#[test]
fn guard_aware_stack_probing_and_stack_overflow_fault() {
    let valid_big = "
        struct Chunk270 {
            val a0: i27, val a1: i27, val a2: i27, val a3: i27, val a4: i27,
            val a5: i27, val a6: i27, val a7: i27, val a8: i27, val a9: i27,
        }

        struct Big4320 {
            val b0: Chunk270, val b1: Chunk270, val b2: Chunk270, val b3: Chunk270,
            val b4: Chunk270, val b5: Chunk270, val b6: Chunk270, val b7: Chunk270,
            val b8: Chunk270, val b9: Chunk270, val b10: Chunk270, val b11: Chunk270,
            val b12: Chunk270, val b13: Chunk270, val b14: Chunk270, val b15: Chunk270,
        }

        func make_chunk(v: i27) -> Chunk270 {
            return Chunk270 { a0: v, a1: 0, a2: 0, a3: 0, a4: 0, a5: 0, a6: 0, a7: 0, a8: 0, a9: v * 2 }
        }

        func use_big(v: i27) -> i27 {
            val z: Chunk270 = make_chunk(0)
            val big: Big4320 = Big4320 {
                b0: make_chunk(v), b1: z, b2: z, b3: z,
                b4: z, b5: z, b6: z, b7: z,
                b8: z, b9: z, b10: z, b11: z,
                b12: z, b13: z, b14: z, b15: make_chunk(v + 3),
            }
            return big.b0.a0 + big.b15.a9
        }

        func main() -> i27 {
            // v=7 -> 7 + 20 = 27
            return use_big(7)
        }
    ";
    let (code, state, vm, tasm) = run_tril(valid_big);
    assert_eq!(state, ExecState::Halted);
    assert!(!vm.any_faulted());
    assert_eq!(code, 27);
    assert!(
        tasm.contains("FILL.1 [FP-4096], 0, 1"),
        "expected guard-aware entry stack probe in TASM:\n{tasm}"
    );

    // Infinite recursion overflows 65,536T RW stack and immediately faults on the 4,096T `none` guard.
    let overflow = "
        func blowup(n: i27) -> i27 {
            val x: i27 = n + 1
            return blowup(x) + x
        }
        func main() -> i27 {
            return blowup(0)
        }
    ";
    let (_, fault_state, fault_vm, _) = run_tril(overflow);
    assert_eq!(fault_state, ExecState::Faulted);
    assert_eq!(fault_vm.fault().unwrap().kind, FaultKind::AccessViolation);
}

#[test]
fn rejects_a2_cycle_borrow_mutability_match_and_header_errors() {
    let invalid_cases = [
        // Direct & mutual value recursion cycles
        "struct SelfLoop { val next: SelfLoop }\nfunc main() -> i27 { return 0 }",
        "struct A { val b: B }\nstruct B { val a: A }\nfunc main() -> i27 { return 0 }",
        "enum Tree { Leaf, Node(val child: Tree) }\nfunc main() -> i27 { return 0 }",
        // `var` parameter restrictions
        "func inc(var x: i27) -> unit { x += 1 }\nfunc main() -> i27 { val a: i27 = 1; inc(a); return 0 }",
        "func inc(var x: i27) -> unit { x += 1 }\nfunc main() -> i27 { inc(1); return 0 }",
        "func inc(var x: i27) -> unit { x += 1 }\nfunc main() -> i27 { var a: i27; inc(a); return 0 }",
        // `var` parameter prohibits implicit widening (`i9` -> `var i27`)
        "func inc(var x: i27) -> unit { x += 1 }\nfunc main() -> i27 { var n: i9 = 1; inc(n); return 0 }",
        // Overlapping mutable `var` borrows rejected (same var, parent+child, var method + field)
        "func swap(var a: i27, var b: i27) -> unit {}\nfunc main() -> i27 { var x: i27 = 1; swap(x, x); return x }",
        "struct P { var x: i27, var y: i27 }\nfunc f(var p: P, q: i27) -> unit {}\nfunc main() -> i27 { var r: P = P { x: 1, y: 2 }; f(r, r.x); return 0 }",
        "struct C { var v: i27 }\nstruct R { var c: C, func set_c(var self, nc: C) -> unit { self.c = nc } }\nfunc main() -> i27 { var r: R = R { c: C { v: 1 } }; r.set_c(r.c); return 0 }",
        // Mutating immutable `val` field / calling `var self` method on borrowed `val` param / whole-rebinding `val` composite / mutating field inside `self` method / omitting `self.`
        "struct P { val x: i27 }\nfunc main() -> i27 { var p: P = P { x: 1 }; p.x = 2; return 0 }",
        "struct P { var x: i27, func bump(var self) -> unit { self.x += 1 } }\nfunc f(p: P) -> unit { p.bump() }\nfunc main() -> i27 { val p: P = P { x: 1 }; f(p); return 0 }",
        "struct P { var x: i27 }\nfunc main() -> i27 { val p: P = P { x: 1 }; p = P { x: 2 }; return 0 }",
        "struct P { var x: i27, func bad(self) -> unit { self.x += 1 } }\nfunc main() -> i27 { return 0 }",
        "struct P { var x: i27, func bad_implicit(self) -> i27 { return x } }\nfunc main() -> i27 { return 0 }",
        "struct P { var x: i27, var func legacy() -> unit {} }\nfunc main() -> i27 { return 0 }",
        // Match rules: non-exhaustive, duplicate variant, predicate without `_`, invalid predicate sig, payload enum `==`
        "enum E { A, B }\nfunc main() -> i27 { val e: E = E.A; return match e { E.A -> 1 } }",
        "enum E { A, B }\nfunc main() -> i27 { val e: E = E.A; return match e { E.A -> 1, E.A -> 2, E.B -> 3 } }",
        "func p(x: i27) -> bool { return x > 0 }\nfunc main() -> i27 { return match 1 { p -> 1 } }",
        "func p(var x: i27) -> bool { return x > 0 }\nfunc main() -> i27 { return match 1 { p -> 1, _ -> 0 } }",
        "enum Shape { Pt, Circ(val r: i27) }\nfunc main() -> i27 { val a: Shape = Shape.Pt; if a == Shape.Pt { return 1 }; return 0 }",
        // Infix call arity violation (method has 0 or 2 explicit args)
        "struct P { val x: i27, func bad(self, a: i27, b: i27) -> i27 { return a + b } }\nfunc main() -> i27 { val p: P = P { x: 1 }; return p bad 2 }",
        // Struct literal missing/duplicate field
        "struct P { val x: i27, val y: i27 }\nfunc main() -> i27 { val p: P = P { x: 1 }; return p.x }",
        "struct P { val x: i27, val y: i27 }\nfunc main() -> i27 { val p: P = P { x: 1, x: 2, y: 3 }; return p.x }",
        // Control header struct literal without parentheses rejected
        "struct P { val x: i27 }\nfunc main() -> i27 { if P { x: 1 }.x == 1 { return 1 }; return 0 }",
        // Global initializer cannot use `match` predicates (indirect uninitialized global read)
        "func get_ready(n: i27) -> bool { return ready }\nval seen: bool = match 1 { get_ready -> true, _ -> false }\nval ready: bool = true\nfunc main() -> i27 { return 0 }",
        // Global initializer cannot use `match` enum bindings (no local frame in global init)
        "enum Value { Number(val n: i27), Empty }\nval res: i27 = match Value.Number(42) { Value.Number(n) -> n, Value.Empty -> 0 }\nfunc main() -> i27 { return res }",
        // Global `var` borrow cannot alias direct global write in callee (`update(g)`)
        "var g: i27 = 10\nfunc update(var x: i27) -> unit { x = 20; g = 30 }\nfunc main() -> i27 { update(g); return g }",
        // Global `var` borrow cannot alias transitive read of `g` in helper
        "var g: i27 = 10\nfunc peek() -> i27 { return g }\nfunc update(var x: i27) -> unit { x = peek() + 1 }\nfunc main() -> i27 { update(g); return g }",
        // Global composite `val` borrow cannot alias direct global mutation in callee
        "struct Boxed { var v: i27 }\nvar g_box: Boxed = Boxed { v: 1 }\nfunc clash(b: Boxed) -> i27 { g_box = Boxed { v: 9 }; return b.v }\nfunc main() -> i27 { return clash(g_box) }",
    ];
    for bad in invalid_cases {
        assert!(tril::check(bad).is_err(), "expected error for:\n{bad}");
    }
}

#[test]
fn match_predicate_side_effects_and_combined_stack_probing() {
    let pred_effects = "
        enum Tag { One, Two }

        var g: i27 = 1
        var g_alias: i27 = 10
        val K_MATCH: i27 = match Tag.One {
            Tag.One -> 5
            _ -> 0
        }

        func change(n: i27) -> bool {
            g = 9
            return true
        }

        func pred_reads_alias(n: i27) -> bool {
            return g_alias == 10
        }

        func main() -> i27 {
            // `g` must be read (=1) BEFORE `change(0)` mutates `g = 9`, yielding 1 + 2 = 3 (not 11).
            val lhs_pinned: i27 = g + (match 0 { change -> 2, _ -> 0 })
            // `g_alias = (1 + 2) + match ...` must NOT overwrite `g_alias` before `pred_reads_alias` runs.
            g_alias = (1 + 2) + (match 0 { pred_reads_alias -> 4, _ -> 100 })
            // 3 + 7 + 5 = 15
            return lhs_pinned + g_alias + K_MATCH
        }
    ";
    let (code, state, vm, _) = run_tril(pred_effects);
    assert_eq!(state, ExecState::Halted);
    assert!(!vm.any_faulted());
    assert_eq!(code, 15);

    // Combined span: frame_locals (~3,700T < 4,096) + child io_size (~621T < 4,096) > 4,096T
    // MUST emit a continuous probe at [FP-4096] before writing child arguments.
    let combined_span = "
        struct Chunk270 {
            val a0: i27, val a1: i27, val a2: i27, val a3: i27, val a4: i27,
            val a5: i27, val a6: i27, val a7: i27, val a8: i27, val a9: i27,
        }
        struct Frame3510 {
            val c0: Chunk270, val c1: Chunk270, val c2: Chunk270, val c3: Chunk270,
            val c4: Chunk270, val c5: Chunk270, val c6: Chunk270, val c7: Chunk270,
            val c8: Chunk270, val c9: Chunk270, val c10: Chunk270, val c11: Chunk270,
            val c12: Chunk270,
        }
        func make_c(v: i27) -> Chunk270 {
            return Chunk270 { a0: v, a1: 0, a2: 0, a3: 0, a4: 0, a5: 0, a6: 0, a7: 0, a8: 0, a9: 0 }
        }
        func many_args(
            a0: i27, a1: i27, a2: i27, a3: i27, a4: i27,
            a5: i27, a6: i27, a7: i27, a8: i27, a9: i27,
            b0: i27, b1: i27, b2: i27, b3: i27, b4: i27,
            b5: i27, b6: i27, b7: i27, b8: i27, b9: i27
        ) -> i27 {
            return a0 + b9
        }
        func combined(flag: bool) -> i27 {
            if flag {
                val c: Chunk270 = make_c(0)
                val f: Frame3510 = Frame3510 {
                    c0: c, c1: c, c2: c, c3: c, c4: c, c5: c, c6: c,
                    c7: c, c8: c, c9: c, c10: c, c11: c, c12: c,
                }
                return f.c0.a0
            }
            return many_args(1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 41)
        }
        func main() -> i27 {
            return combined(false)
        }
    ";
    let (code2, state2, vm2, tasm2) = run_tril(combined_span);
    assert_eq!(state2, ExecState::Halted);
    assert!(!vm2.any_faulted());
    assert_eq!(code2, 42);
    assert!(
        tasm2.contains("FILL.1 [FP-4096], 0, 1"),
        "expected continuous combined-span probe at [FP-4096]:\n{tasm2}"
    );
}
