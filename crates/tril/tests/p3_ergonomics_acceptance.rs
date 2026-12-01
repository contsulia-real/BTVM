#[path = "support/memory_host.rs"]
mod memory_host;

use btvm::host::{MemoryHost, SysError};
use btvm::vm::ExecState;
use memory_host::execute_with_mem;

fn run_ok(src: &str) -> (i64, Vec<u8>, Vec<u8>) {
    let (code, state, capture, tasm) = execute_with_mem(src, MemoryHost::new);
    assert_eq!(state, ExecState::Halted, "VM did not halt:\n{tasm}");
    (code, capture.stdout, capture.stderr)
}

fn check_err(src: &str) -> String {
    tril::check(src)
        .unwrap_err_or_else(|| panic!("expected compile error for:\n{src}"))
        .to_string()
}

trait UnwrapErrOrElse<T, E> {
    fn unwrap_err_or_else(self, f: impl FnOnce() -> E) -> E;
}

impl<T, E> UnwrapErrOrElse<T, E> for Result<T, E> {
    fn unwrap_err_or_else(self, f: impl FnOnce() -> E) -> E {
        match self {
            Ok(_) => f(),
            Err(e) => e,
        }
    }
}

#[test]
fn default_val_keyword_optional_and_noop_everywhere() {
    let src = r#"
        use std.io.println

        G1: i27 = 10
        val G2: i27 = 20

        struct Pair {
            a: i27
            val b: i27
            var c: i27
        }

        enum Choice {
            One(x: i27),
            Two(val y: i27)
        }

        func add_all(x: i27, val y: i27) -> i27 {
            return x + y
        }

        func main() -> i27 {
            local_typed: i27 = 5
            val explicit_val: i27 = 7
            p: Pair = Pair { a: 1, b: 2, c: 3 }
            p.c = 4
            c1: Choice = Choice.One(11)
            c2: Choice = Choice.Two(13)
            xs: vec<i27, 2> = [2, 3]
            var sum: i27 = 0
            for v in xs {
                sum += v
            }
            for val v in xs {
                sum += v
            }
            m1: i27 = match c1 { Choice.One(n) -> n, Choice.Two(n) -> n }
            m2: i27 = match c2 { Choice.One(n) -> n, Choice.Two(n) -> n }
            println("${G1 + G2 + local_typed + explicit_val + p.a + p.b + p.c + add_all(1, 2) + sum + m1 + m2}")
            return 0
        }
    "#;
    let (code, stdout, stderr) = run_ok(src);
    assert_eq!(code, 0);
    assert!(stderr.is_empty());
    assert_eq!(stdout, b"86\n");

    // Bare assignment without `: Type` or `val`/`var` for an undeclared variable is still rejected.
    let err = check_err("func main() -> i27 { x = 10; return x }");
    assert!(
        err.contains("undefined") || err.contains("unknown"),
        "{err}"
    );

    // Bare assignment on existing `var` still mutates rather than shadowing.
    let (code, stdout, _) = run_ok(
        r#"
        use std.io.println
        func main() -> i27 {
            var x = 1
            x = 9
            println("${x}")
            return x
        }
        "#,
    );
    assert_eq!(code, 9);
    assert_eq!(stdout, b"9\n");
}

#[test]
fn val_vs_var_binding_vs_interior_mutability() {
    let ok_src = r#"
        use std.io.println

        interface Counter {
            func bump(var self, delta: i27) -> unit
            func get(self) -> i27
        }

        struct Boxed: Counter {
            id: i27
            var count: i27

            func bump(var self, delta: i27) -> unit {
                self.count += delta
            }

            func get(self) -> i27 {
                return self.count
            }
        }

        func i27.bump_scalar(var self, d: i27) -> unit {
            self += d
        }

        func touch_view(c: var Counter) -> unit {
            c.bump(1)
        }

        g_box: Boxed = Boxed { id: 1, count: 10 }

        func main() -> i27 {
            g_box.count += 5
            g_box.bump(2)

            b: Boxed = Boxed { id: 2, count: 0 }
            b.count = 3
            b.bump(4)
            touch_view(b as var Counter)

            v: vec<i27, 2> = [10, 20]
            v[0] = 11
            v[1].bump_scalar(2)

            xs: list<i27> = list<i27>.new()
            xs.push(1)
            xs.push(2)
            for var x in xs {
                x += 10
            }

            println("${g_box.get},${b.get},${v[0]},${v[1]},${xs[0]},${xs[1]}")
            return 0
        }
    "#;
    let (code, stdout, _) = run_ok(ok_src);
    assert_eq!(code, 0);
    assert_eq!(stdout, b"17,8,11,22,11,12\n");

    // Mutating `val` field on owned `val` or `var` struct is rejected.
    let err_val_field = check_err(
        "struct P { x: i27 }\nfunc main() -> i27 { var p = P { x: 1 }; p.x = 2; return p.x }",
    );
    assert!(err_val_field.contains("immutable"), "{err_val_field}");

    // Whole-binding reassignment on owned `val` struct / vec / list / string is rejected.
    let err_rebind_struct = check_err(
        "struct P { var x: i27 }\nfunc main() -> i27 { p: P = P { x: 1 }; p = P { x: 2 }; return p.x }",
    );
    assert!(
        err_rebind_struct.contains("immutable"),
        "{err_rebind_struct}"
    );

    let err_rebind_vec =
        check_err("func main() -> i27 { v: vec<i27, 2> = [1, 2]; v = [3, 4]; return v[0] }");
    assert!(err_rebind_vec.contains("immutable"), "{err_rebind_vec}");

    let err_rebind_list = check_err(
        "func main() -> i27 { xs: list<i27> = list<i27>.new(); xs = list<i27>.new(); return 0 }",
    );
    assert!(err_rebind_list.contains("immutable"), "{err_rebind_list}");

    // Whole-binding reassignment of composite `self` inside `var self` method is rejected.
    let err_self_rebind = check_err(
        "struct P { var x: i27, func reset(var self) -> unit { self = P { x: 0 } } }\nfunc main() -> i27 { return 0 }",
    );
    assert!(
        err_self_rebind.contains("self") || err_self_rebind.contains("rebind"),
        "{err_self_rebind}"
    );

    // Borrowed `val` param / `self` / `for x` remain strictly read-only.
    let err_param_field = check_err(
        "struct P { var x: i27 }\nfunc touch(p: P) -> unit { p.x = 9 }\nfunc main() -> i27 { val p = P { x: 1 }; touch(p); return p.x }",
    );
    assert!(err_param_field.contains("immutable"), "{err_param_field}");

    let err_param_method = check_err(
        "struct P { var x: i27, func bump(var self) -> unit { self.x += 1 } }\nfunc touch(p: P) -> unit { p.bump() }\nfunc main() -> i27 { val p = P { x: 1 }; touch(p); return p.x }",
    );
    assert!(err_param_method.contains("immutable"), "{err_param_method}");

    let err_readonly_self = check_err(
        "struct P { var x: i27, func bad(self) -> unit { self.x += 1 } }\nfunc main() -> i27 { return 0 }",
    );
    assert!(
        err_readonly_self.contains("immutable"),
        "{err_readonly_self}"
    );

    let err_for_readonly = check_err(
        "func main() -> i27 { xs: list<i27> = list<i27>.new(); xs.push(1); for x in xs { x += 1 }; return 0 }",
    );
    assert!(err_for_readonly.contains("immutable"), "{err_for_readonly}");

    // Passing `val` scalar / string / enum / IfaceView to `var` is rejected.
    let err_scalar_var = check_err(
        "func i27.bump(var self, d: i27) -> unit { self += d }\nfunc main() -> i27 { x: i27 = 1; x.bump(1); return x }",
    );
    assert!(err_scalar_var.contains("immutable"), "{err_scalar_var}");

    let err_string_var = check_err(
        "func take_var(var s: string) -> unit { s = \"x\" }\nfunc main() -> i27 { s: string = \"a\"; take_var(s); return 0 }",
    );
    assert!(err_string_var.contains("immutable"), "{err_string_var}");
}

#[test]
fn implicit_move_for_owned_locals_and_borrow_protections() {
    let ok_src = r#"
        use std.io.println

        struct Person {
            var name: string

            func set_name(var self, move name: string) -> unit {
                self.name = name
            }

            func set_name_explicit(var self, move name: string) -> unit {
                self.name = move name
            }
        }

        func consume(move s: string) -> string {
            return s
        }

        func main() -> i27 {
            p: Person = Person { name: "" }
            raw: string = "Jason".clone
            p.set_name(raw)
            a: string = "Hello".clone
            b: string = a
            c: string = consume(b)
            p2: Person = Person { name: "" }
            d: string = "Ada".clone
            p2.set_name_explicit(move d)
            println("${p.name}|${c}|${p2.name}")
            return 0
        }
    "#;
    let (code, stdout, _) = run_ok(ok_src);
    assert_eq!(code, 0);
    assert_eq!(stdout, b"Jason|Hello|Ada\n");

    // Use after implicit move is rejected.
    let err_use_after = check_err(
        r#"
        func take(move s: string) -> unit {}
        func main() -> i27 {
            s: string = "abc".clone
            take(s)
            return s.len
        }
        "#,
    );
    assert!(err_use_after.contains("moved"), "{err_use_after}");

    // Moving out of a borrowed `val` param is rejected.
    let err_borrowed_param = check_err(
        r#"
        func steal(s: string) -> string { return s }
        func main() -> i27 {
            s: string = "abc".clone
            t: string = steal(s)
            return t.len
        }
        "#,
    );
    assert!(
        err_borrowed_param.contains("borrowed"),
        "{err_borrowed_param}"
    );

    // Moving out of a `var` param is rejected.
    let err_var_param = check_err(
        r#"
        func steal(var s: string) -> string { return s }
        func main() -> i27 { return 0 }
        "#,
    );
    assert!(
        err_var_param.contains("borrowed") || err_var_param.contains("var"),
        "{err_var_param}"
    );

    // Moving while borrowed by an active view is rejected.
    let err_while_borrowed = check_err(
        r#"
        interface Named { func get(self) -> i27 }
        struct Boxed: Named {
            s: string
            func get(self) -> i27 { return self.s.len }
        }
        func consume(move b: Boxed) -> i27 { return b.get }
        func main() -> i27 {
            b: Boxed = Boxed { s: "hi".clone }
            v: Named = b as Named
            n: i27 = consume(b)
            return n + v.get
        }
        "#,
    );
    assert!(
        err_while_borrowed.contains("borrow"),
        "{err_while_borrowed}"
    );

    // Implicit move inside a loop body is rejected.
    let err_in_loop = check_err(
        r#"
        func take(move s: string) -> unit {}
        func main() -> i27 {
            s: string = "hi".clone
            var i = 0
            while i < 2 {
                take(s)
                i += 1
            }
            return 0
        }
        "#,
    );
    assert!(
        err_in_loop.contains("loop") || err_in_loop.contains("moved"),
        "{err_in_loop}"
    );
}

#[test]
fn zero_arg_methods_without_parentheses_and_field_precedence() {
    let ok_src = r#"
        use std.io.println

        interface Named {
            func label(self) -> string
            func reset(var self) -> unit
        }

        struct Counter: Named {
            val foo: i27
            var value: i27

            func bump(var self) -> unit {
                self.value += 1
            }

            func get(self) -> i27 {
                return self.value
            }

            func label(self) -> string {
                return "c=${self.value}"
            }

            func reset(var self) -> unit {
                self.value = 0
            }
        }

        func i27.twice(self) -> i27 {
            return self * 2
        }

        func inspect_and_reset(view: var Named) -> i27 {
            n: i27 = view.label.len
            view.reset
            return n
        }

        func main() -> i27 {
            c: Counter = Counter { foo: 7, value: 4 }
            c.bump
            c.bump
            from_field: i27 = c.foo
            chained_len: i27 = c.label.len

            items: list<i27> = list<i27>.new()
            items.push(1)
            items.push(2)
            before_clear: i27 = items.len
            items.clear
            after_clear: i27 = items.len

            v: vec<i27, 3> = [2, 3, 4]
            s: i27 = v.sum

            lbl_len: i27 = inspect_and_reset(c as var Named)

            n: i27 = 5
            t: i27 = n.twice

            println("${from_field},${chained_len},${before_clear},${after_clear},${s},${lbl_len},${c.get},${t}")
            return 0
        }
    "#;
    let (code, stdout, _) = run_ok(ok_src);
    assert_eq!(code, 0);
    assert_eq!(stdout, b"7,3,2,0,9,3,0,10\n");

    // 1-arg method referenced without parens still fails.
    let err_arity = check_err(
        r#"
        struct P {
            x: i27
            func plus(self, d: i27) -> i27 { return self.x + d }
        }
        func main() -> i27 {
            p: P = P { x: 1 }
            return p.plus
        }
        "#,
    );
    assert!(
        err_arity.contains("argument")
            || err_arity.contains("method")
            || err_arity.contains("field"),
        "{err_arity}"
    );
}

#[test]
fn string_interpolation_all_types_escapes_nesting_and_raii() {
    let ok_src = r#"
        use std.io.println

        struct Tag: Display {
            code: i27
            func fmt(self) -> string {
                return "T${self.code}"
            }
        }

        func probe(addr: i27) -> i27 {
            var request: vec<i27, 5> = [10, 1, addr, 1, 0]
            unsafe { asm { SYSCALL [request], [request] } }
            return request[0]
        }

        var leaked_addr: i27 = 0

        func build_temp() -> i27 {
            x: i27 = 12
            tmp: string = "temp=${x}"
            leaked_addr = tmp.data_addr
            return probe(leaked_addr)
        }

        func main() -> i27 {
            name: string = "Jason".clone
            i_val: i27 = -42
            small: i9 = 7
            tiny: i3 = -3
            flag: bool = true
            tri: trit = 0t-
            f1: f27 = 1.5
            f2: f54 = 2.25
            tag: Tag = Tag { code: 9 }
            disp: Display = tag as Display

            // Plain strings without `${` stay `.ro` static literals (`cap == -1`).
            plain: string = "plain$100"
            escaped_dq: string = "\${name}"
            escaped_sq: string = '\${name}'
            nested_match: string = "${match tri { 0t- -> "neg", 0t0 -> "zero", 0t+ -> "pos" }}"
            nested_interp: string = "outer(${"inner=${i_val}"})"
            math_expr: string = '${small + tiny}'

            // Original `name` string stays borrowed (not moved) and can be used multiple times.
            combined: string = "${name}:${name}:${i_val}:${flag}:${tri}:${f1}:${f2}:${tag}:${disp}"

            live_status: i27 = build_temp()
            after_status: i27 = probe(leaked_addr)

            println("${plain}|${escaped_dq}|${escaped_sq}|${nested_match}|${nested_interp}|${math_expr}")
            println("${combined}|cap=${plain.cap}|live=${live_status}|after=${after_status}")
            return after_status
        }
    "#;
    let (code, stdout, _) = run_ok(ok_src);
    assert_eq!(code, SysError::Efault.code());
    let text = String::from_utf8(stdout).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(
        lines[0],
        "tplain$100|${name}|${name}|neg|outer(inner=-42)|4"
    );
    assert_eq!(
        lines[1],
        "Jason:Jason:-42:true:0t-:1.5:2.25:T9:T9|cap=-1|live=0|after=-3"
    );

    // Negative cases: empty `${}`, unterminated `${x`, non-Display struct, unclosed nested string.
    assert!(!check_err(r#"func main() -> i27 { s: string = "${}"; return 0 }"#).is_empty());
    assert!(
        !check_err(r#"func main() -> i27 { x: i27 = 1; s: string = "${x"; return 0 }"#).is_empty()
    );
    let err_no_disp = check_err(
        r#"
        struct NoDisp { x: i27 }
        func main() -> i27 {
            n: NoDisp = NoDisp { x: 1 }
            s: string = "${n}"
            return 0
        }
        "#,
    );
    assert!(err_no_disp.contains("Display"), "{err_no_disp}");
    assert!(
        !check_err(r#"func main() -> i27 { s: string = "${"unclosed}"; return 0 }"#).is_empty()
    );
}

#[test]
fn crt0_error_diagnostics_and_ignored_result_without_try() {
    let cases: [(i64, &[u8]); 8] = [
        (-1, b"Error: ENOSYS (-1)\n"),
        (-5, b"Error: ENOENT (-5)\n"),
        (-6, b"Error: EACCES (-6)\n"),
        (-11, b"Error: EOVERFLOW (-11)\n"),
        (42, b"Error: code 42\n"),
        (0, b"Error: code 0\n"),
        (-99, b"Error: code -99\n"),
        (-3_812_798_742_493, b"Error: code -3812798742493\n"),
    ];
    for (err_code, expected_stderr) in cases {
        let src = format!(
            "func main() -> Result<i27, Error> {{ return Err(Error {{ code: {err_code} }}) }}"
        );
        let (exit_code, stdout, stderr) = run_ok(&src);
        assert_eq!(exit_code, 1, "code {err_code}");
        assert!(stdout.is_empty(), "code {err_code}");
        assert_eq!(stderr, expected_stderr, "code {err_code}");
    }

    // Calling Result-returning functions without `?` in `func main() -> i27` works directly.
    let (code, stdout, stderr) = run_ok(
        r#"
        use std.io.println
        func fallible() -> Result<i27, Error> {
            return Err(Error { code: -2 })
        }
        func main() -> i27 {
            println("no try needed")
            fallible()
            return 0
        }
        "#,
    );
    assert_eq!(code, 0);
    assert_eq!(stdout, b"no try needed\n");
    assert!(stderr.is_empty());
}
