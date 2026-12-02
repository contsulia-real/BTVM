#[path = "support/memory_host.rs"]
mod memory_host;

use btvm::host::MemoryHost;
use btvm::vm::{ExecState, FaultKind, ScheduleMode, Vm};
use memory_host::execute_with_mem;

const MODES: [ScheduleMode; 2] = [ScheduleMode::RoundRobin, ScheduleMode::BankParallel];

#[test]
fn heterogeneous_display_io_static_and_dynamic() {
    let src = r#"
        use std.io.{print, println, eprint, eprintln}
        struct Point: Display {
            val x: i27
            func fmt(self) -> string { return self.x to string }
        }
        enum Mark: Display {
            End
            func fmt(self) -> string { return "!" }
        }
        func render<T: Display>(x: T) -> string { return x.fmt() }
        func log(tag: string, ...xs: Display) -> Result<unit, Error> {
            eprint(tag)?
            return eprintln(...xs)
        }
        func main() -> Result<i27, Error> {
            val a: i3 = -3
            val b: i9 = 42
            val c: i27 = 79
            val x: f27 = 3.0
            val p = Point { x: 8 }
            val inf = 1.0 / 0.0
            val nan = 0.0 / 0.0
            print("a", a, b, c, x, 0.0, -2.5, 1.25, nan, inf, -inf, true, 0t-, p, Point { x: 9 }, Mark.End)?
            println()?
            val msg = render(false)
            val wrote = println msg
            val logged = log "tag"
            eprint("x", 7)?
            eprintln(false)?
            return Ok(0)
        }
    "#;
    let (code, state, capture, _) = execute_with_mem(src, MemoryHost::new);
    assert_eq!(state, ExecState::Halted);
    assert_eq!(code, 0);
    assert_eq!(
        capture.stdout,
        b"a-342793.00.0-2.51.25NaNinf-inftrue0t-89!\nfalse\n"
    );
    assert_eq!(capture.stderr, b"tag\nx7false\n");
}

#[test]
fn custom_variadic_interface_methods_and_view_layout_widening() {
    execute(
        "
        interface Read { func get(self) -> i27 }
        struct Point: Read { val x: i27
            func get(self) -> i27 { return self.x }
        }
        interface Reader { func read(self, ...xs: Read) -> i27 }
        extend i27: Reader {
            func read(self, ...xs: Read) -> i27 {
                var n = self
                for x in xs { n += x.get() }
                return n
            }
        }
        func main() -> i27 {
            val n: i27 = 2
            val r = n as Reader
            var p = Point { x: 3 }
            val a = r.read(p, Point { x: 5 })
            val v: vec<var Read, 1> = [p as var Read]
            return a + r.read(...v)
        }",
        15,
    );
}

#[test]
fn user_and_imported_display_shadow_the_prelude() {
    let custom = "pub interface Display { func number(self) -> i27 }
        pub struct Value: Display {
            pub val value: i27
            func number(self) -> i27 { return self.value }
        }";
    let entry = "func first(...xs: Display) -> i27 { return xs[0].number() }
        func main() -> i27 { return first(Value { value: 42 }) }";
    execute(&format!("{custom}\n{entry}"), 42);
    let entry = format!("use custom.{{Display, Value}}\n{entry}");
    let tef = tril::compile_modules_to_tef(&entry, &[("custom", custom)]).unwrap();
    for mode in MODES {
        let mut vm = Vm::load(&tef).unwrap();
        vm.set_schedule_mode(mode);
        assert_eq!(vm.run(), ExecState::Halted);
        assert_eq!(vm.exit_code(), Some(42));
    }
}

#[test]
fn interface_signature_uses_final_composite_stride() {
    execute(
        "
        interface Access { func second(self, ...points: Point) -> i27 }
        struct Point { val x: i9, val y: i27 }
        extend bool: Access {
            func second(self, ...points: Point) -> i27 { return points[1].y }
        }
        func main() -> i27 {
            val flag = true
            val access = flag as Access
            return access.second(Point { x: 1, y: 2 }, Point { x: 3, y: 42 })
        }",
        42,
    );
}

#[test]
fn rejects_invalid_layouts_uses_ownership_and_escapes() {
    let prelude = r#"
        struct Point: Display { val x: i27
            func fmt(self) -> string { return self.x to string }
        }
        func numbers(...xs: i27) -> unit {}
        func views(...xs: Display) -> unit {}
        func alias(var a: vec<i27, 3>, ...xs: i27) -> unit {}
        func bump(var x: i27) -> i27 { x += 1; return x }
        func id<T>(x: T) -> T { return x }
        func own(move s: string) -> unit {}
    "#;
    for bad in [
        "func bad(var ...xs: i27) -> unit {}",
        "func bad(...xs: i27, x: i27) -> unit {}",
        "func bad(...xs: i27) -> unit { for var x in xs {} }",
        "func bad(...xs: i27) -> unit { xs[0] = 2 }",
        "func bad(...xs: i27) -> unit { bump(xs[0]) }",
        "func bad(...xs: string) -> unit { own(move xs[0]) }",
        "func bad(...xs: string) -> string { return xs[0] }",
        "func bad(...xs: Display) -> Display { return xs[0] }",
        "func bad(...xs: Display) -> Display { for x in xs { return x }; return xs[0] }",
        "func bad(var dest: Display, ...xs: Display) -> unit { dest = xs[0] }",
        "val p = Point { x: 1 }; var dest = p as Display; func bad(...xs: Display) -> unit { dest = xs[0] }",
        "func bad(...xs: i27) -> unit { val x = id(xs) }",
        "func bad() -> unit { val v: vec<i9, 3> = [1,2,3]; numbers(...v) }",
        "func bad() -> unit { val v = [Point { x: 1 }]; views(...v) }",
        "func bad() -> unit { val v: vec<i27, 3> = [1,2,3]; numbers(...v, 4) }",
        "func bad() -> unit { var v: vec<i27, 3> = [1,2,3]; alias(v, ...v) }",
        "func bad() -> unit { var x: i27 = 3; views(x, bump(x)) }",
        "func bad() -> unit { val v: vec<i27, 1> = [1]; val x = id(...v) }",
        "func count<T>(...xs: T) -> i27 { return xs.len() }; func bad() -> unit { count() }",
        "interface I { func f(self, ...xs: i27) -> unit }; extend bool: I { func f(self, x: i27) -> unit {} }",
    ] {
        let src = format!("{prelude}\n{bad}\nfunc main() -> i27 {{ return 0 }}");
        assert!(tril::check(&src).is_err(), "accepted {bad}");
    }
}

fn execute(src: &str, expected: i64) {
    let tef = tril::compile_to_tef(src).unwrap_or_else(|e| panic!("{e}\n{src}"));
    for mode in MODES {
        let mut vm = Vm::load(&tef).unwrap();
        vm.set_schedule_mode(mode);
        assert_eq!(vm.run(), ExecState::Halted, "{:?}", vm.fault());
        assert_eq!(vm.exit_code(), Some(expected));
    }
}

#[test]
fn homogeneous_pack_forward_and_generic_inference() {
    execute(
        "
        func sum_all(...xs: i27) -> i27 {
            if xs.is_empty() { return 0 }
            var total: i27 = 0
            for x in xs { total += x }
            return total
        }
        func count<T>(...xs: T) -> i27 { return xs.len() }
        func forward(...nums: i27) -> i27 {
            return sum_all(...nums) + count(...nums) + nums[1]
        }
        func main() -> i27 {
            return forward(4, 7, 2) + sum_all() + count<i9>() + count(true, false)
        }",
        25,
    );
}

#[test]
fn spread_lvalue_and_temporary_vectors_and_lists() {
    execute(
        "
        func fold(...xs: i27) -> i27 {
            var n: i27 = 0
            for x in xs { n = n * 10 + x }
            return n
        }
        func vector() -> vec<i27, 2> { return [1, 2] }
        func items() -> list<i27> {
            var a = list<i27>.new()
            a.push(3)
            a.push(4)
            return move a
        }
        func main() -> i27 {
            val v = vector()
            val l = items()
            val empty: vec<i27, 0> = []
            return fold(...v) + fold(...vector()) + fold(...l) + fold(...items()) + fold(...empty)
        }",
        92,
    );
}

#[test]
fn slice_index_traps_at_both_bounds() {
    for call in ["at(-1, 7)", "at(1, 7)", "at(0)"] {
        let src = format!(
            "func at(i: i27, ...xs: i27) -> i27 {{ return xs[i] }}\nfunc main() -> i27 {{ return {call} }}"
        );
        let tef = tril::compile_to_tef(&src).unwrap();
        for mode in MODES {
            let mut vm = Vm::load(&tef).unwrap();
            vm.set_schedule_mode(mode);
            assert_eq!(vm.run(), ExecState::Faulted);
            assert_eq!(vm.fault().unwrap().kind, FaultKind::SoftwareTrap);
        }
    }
}

#[test]
fn owned_elements_are_borrowed_and_temporaries_unwind_in_reverse() {
    execute(
        r#"
        var log: i27 = 0
        struct Res {
            val id: i27
            func drop(var self) -> unit { log = log * 10 + self.id }
        }
        func collect(...xs: Res) -> i27 {
            var total: i27 = 0
            for x in xs { total += x.id }
            log = log * 10 + 9
            return total
        }
        func strings(...xs: string) -> bool {
            return xs[0] == "hi" and xs[1] == "hi" and xs[2] == "abcd"
        }
        func fail() -> Result<Res, Error> { return Err(Error { code: 7 }) }
        func early() -> Result<i27, Error> {
            val local = Res { id: 6 }
            return Ok(collect(local, Res { id: 4 }, Res { id: 5 }, fail()?))
        }
        func main() -> i27 {
            val s = "h".concat("i")
            if not strings(s, s, "ab".concat("cd")) or s != "hi" { return -1 }
            if true {
                val r = Res { id: 1 }
                val sum = collect(r, Res { id: 2 }, Res { id: 3 }, r)
                if sum != 7 or log != 932 or r.id != 1 { return -2 }
            }
            return match early() { Ok(_) -> -3, Err(e) -> log + e.code }
        }"#,
        9_321_553,
    );
}

#[test]
fn zero_width_elements_are_evaluated_and_counted() {
    execute(
        "var calls: i27 = 0
        func empty() -> vec<i27, 0> { calls += 1; return [] }
        func count(...xs: vec<i27, 0>) -> i27 {
            var n: i27 = 0
            for x in xs { n += 1 + x.len() }
            return n + xs[1].len()
        }
        func main() -> i27 { return count(empty(), empty()) + calls * 10 }",
        22,
    );
}

#[test]
fn variadic_spread_and_elements_track_global_borrows() {
    let bad_call_spread = r#"
        var nums: vec<i27, 2> = [1, 2]
        func peek(...xs: i27) -> i27 {
            nums[0] = 9
            return xs[0]
        }
        func main() -> i27 { return peek(...nums) }
    "#;
    assert!(tril::check(bad_call_spread).is_err());

    let bad_iface_spread = r#"
        var nums: vec<i27, 2> = [1, 2]
        interface Peeker { func peek(self, ...xs: i27) -> i27 }
        extend i27: Peeker {
            func peek(self, ...xs: i27) -> i27 {
                nums[0] = 9
                return self + xs[0]
            }
        }
        func main() -> i27 {
            val k: i27 = 1
            val p = k as Peeker
            return p.peek(...nums)
        }
    "#;
    assert!(tril::check(bad_iface_spread).is_err());

    let bad_elem_spread = r#"
        struct Box { val x: i27 }
        var boxes: vec<Box, 1> = [Box { x: 4 }]
        func peek(...xs: Box) -> i27 {
            boxes[0] = Box { x: 9 }
            return xs[0].x
        }
        func main() -> i27 { return peek(boxes[0]) }
    "#;
    assert!(tril::check(bad_elem_spread).is_err());

    execute(
        r#"
        var nums: vec<i27, 2> = [3, 5]
        func peek(...xs: i27) -> i27 {
            return xs[0] + nums[1]
        }
        func main() -> i27 { return peek(...nums) }
        "#,
        8,
    );
}

#[test]
fn variadic_view_slice_elements_stay_readonly_after_binding() {
    let prelude = r#"
        interface Inc {
            func inc(var self) -> i27
            func get(self) -> i27
        }
        struct Counter: Inc {
            var n: i27
            func inc(var self) -> i27 { self.n += 1; return self.n }
            func get(self) -> i27 { return self.n }
        }
        struct Holder { var v: var Inc }
    "#;
    for bad in [
        "func f(...xs: var Inc) -> i27 { val x = xs[0]; return x.inc() }",
        "func f(...xs: var Inc) -> i27 { for x in xs { return x.inc() }; return 0 }",
        "func f(...hs: Holder) -> i27 { val h = hs[0]; return h.v.inc() }",
        "func f(...hs: Holder) -> i27 { for h in hs { return h.v.inc() }; return 0 }",
    ] {
        let src = format!("{prelude}\n{bad}\nfunc main() -> i27 {{ return 0 }}");
        assert!(tril::check(&src).is_err(), "accepted {bad}");
    }

    execute(
        &format!(
            r#"{prelude}
            func sum(...xs: var Inc) -> i27 {{
                val first = xs[0]
                var total = first.get()
                for x in xs {{ total += x.get() }}
                return total
            }}
            func main() -> i27 {{
                var a = Counter {{ n: 4 }}
                var b = Counter {{ n: 6 }}
                return sum(a as var Inc, b as var Inc)
            }}"#
        ),
        14,
    );
}

#[test]
fn large_finite_floats_format_with_exponents() {
    let src = r#"
        use std.io.print
        func main() -> Result<i27, Error> {
            val a: f54 = 1.0e20
            val b: f54 = 2.0e20
            val c: f54 = -3.5e20
            val d: f54 = 1.0e120
            if (a to string) == (b to string) { return Ok(1) }
            print(a, "|", b, "|", c, "|", d)?
            return Ok(0)
        }
    "#;
    let (code, state, capture, _) = execute_with_mem(src, MemoryHost::new);
    assert_eq!(state, ExecState::Halted);
    assert_eq!(code, 0);
    let out = String::from_utf8(capture.stdout).unwrap();
    let parts: Vec<&str> = out.split('|').collect();
    assert_eq!(parts.len(), 4, "unexpected output: {out:?}");
    assert_ne!(parts[0], parts[1]);
    assert!(parts[0].ends_with("e20"), "{out:?}");
    assert!(parts[1].ends_with("e20"), "{out:?}");
    assert!(
        parts[2].starts_with('-') && parts[2].ends_with("e20"),
        "{out:?}"
    );
    assert!(parts[3].ends_with("e120"), "{out:?}");
}

#[test]
fn generic_variadic_inference_considers_all_tail_args_and_return_hint() {
    execute(
        r#"
        func count<T>(...xs: T) -> i27 { return xs.len() }
        func first<T>(...xs: T) -> T { return xs[0] }
        func main() -> i27 {
            val a: i9 = 7
            val b: i27 = 100000
            val n: i9 = first(1)
            val m: i27 = first(a, b)
            return count(a, b) + n + m
        }"#,
        10,
    );
}

#[test]
fn user_fmt_methods_are_not_masked_by_builtin_display() {
    execute(
        r#"
        use std.io.println
        interface FlagFmt { func fmt(self, flag: bool) -> i27 }
        extend i27: FlagFmt {
            func fmt(self, flag: bool) -> i27 {
                if flag { return self + 1 }
                return self
            }
        }
        func main() -> Result<i27, Error> {
            val s = (12).fmt()
            if s != "12" { return Ok(1) }
            val n: i27 = 5
            if n.fmt(true) != 6 { return Ok(2) }
            println(1)?
            if n.fmt(false) != 5 { return Ok(3) }
            return Ok(0)
        }"#,
        0,
    );
}

#[test]
fn float_formatting_preserves_significant_digits_and_tiny_exponents() {
    let src = r#"
        use std.io.println
        func main() -> Result<i27, Error> {
            val tiny: f54 = 0.00000001
            val mid: f54 = 1.23456789
            if tiny == 0.0 { return Ok(1) }
            if (tiny to string) != "1.0e-8" { return Ok(2) }
            if (mid to string) != "1.23456789" { return Ok(3) }

            val tiny27: f27 = 0.00000001
            val mid27: f27 = 1.2345678
            val one27: f27 = 1.0
            val three27: f27 = 3.0
            if (tiny27 to string) != "1.0e-8" { return Ok(4) }
            if (mid27 to string) != "1.2345678" { return Ok(5) }
            if ((one27 / three27) to string) != "0.333333333" { return Ok(6) }

            if ((1.2345678901234567) to string) != "1.2345678901234567" { return Ok(7) }
            if ((1.0000000001) to string) != "1.0000000001" { return Ok(8) }
            if ((1.0 / 3.0) to string) != "0.333333333333333333" { return Ok(9) }

            if ((0.0001) to string) != "0.0001" { return Ok(10) }
            if ((-0.0001) to string) != "-0.0001" { return Ok(11) }
            if ((0.00001) to string) != "1.0e-5" { return Ok(12) }
            if ((1000.0) to string) != "1000.0" { return Ok(13) }
            if ((9.999999999999999999e11) to string) != "1.0e12" { return Ok(14) }
            if ((-1.23456789e-20) to string) != "-1.23456789e-20" { return Ok(15) }
            if ((1.0e-120) to string) != "1.0e-120" { return Ok(16) }
            if ((1.0e-1500) to string) != "1.0e-1500" { return Ok(17) }
            if ((1.0e1500) to string) != "1.0e1500" { return Ok(18) }

            println(tiny, "|", mid)?
            return Ok(0)
        }
    "#;
    let (code, state, capture, _) = execute_with_mem(src, MemoryHost::new);
    assert_eq!(state, ExecState::Halted);
    assert_eq!(code, 0);
    assert_eq!(capture.stdout, b"1.0e-8|1.23456789\n");
}
