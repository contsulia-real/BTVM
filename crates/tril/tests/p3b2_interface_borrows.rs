const DECLS: &str = "
interface View { func read(self) -> i27 }
struct Number: View {
    var n: i27
    func read(self) -> i27 { return self.n }
}
struct Holder { val v: View }
func pass<T>(x: T) -> T { return x }
func change(var a: Number, v: View) -> unit { a.n = 2 }
func read(v: View) -> i27 { return v.read() }
";

fn program(body: &str) -> String {
    format!("{DECLS}\nfunc main() -> i27 {{\n{body}\n}}")
}

#[test]
fn lexical_views_follow_calls_aggregate_stores_branches_and_loops() {
    for body in [
        "var a = Number { n: 1 }; val v = pass(a as View); a.n = 3; return v.read()",
        "var a = Number { n: 1 }; val h = Holder { v: a as View }; a.n = 2; return h.v.read()",
        "var xs = list<View>.new(); if true { val a = Number { n: 1 }; xs.push(a as View) }; return 0",
        "var a = Number { n: 1 }; var b = Number { n: 2 }; var v = a as View; if true { v = b as View }; b.n = 1; return v.read()",
        "var a = Number { n: 1 }; var b = Number { n: 2 }; var v = a as View; while true { b.n = 1; v = b as View }; return 0",
        "var a = Number { n: 1 }; val v = a as var View; return a.n",
        "var a = Number { n: 1 }; change(a, a as View); return 0",
        "var a = Number { n: 1 }; val xs = [a as View, a as var View]; return 0",
        "val v = Number { n: 2 } as View; return v.read()",
        "var xs = list<Number>.new(); xs.push(Number { n: 1 }); val v = xs[0] as View; xs.push(Number { n: 2 }); return v.read()",
    ] {
        let err = tril::check(&program(body)).unwrap_err().to_string();
        assert!(err.contains("borrow"), "{err}\n{body}");
    }
}

#[test]
fn lexical_views_release_on_overwrite_and_scope_exit() {
    for body in [
        "var a = Number { n: 1 }; val b = Number { n: 2 }; var v = a as View; v = b as View; a.n = 3; return v.read()",
        "var a = Number { n: 1 }; if true { val v = a as View; read(v) }; a.n = 2; return a.n",
        "return read(Number { n: 4 } as View)",
        "var a = Number { n: 1 }; var xs = list<View>.new(); xs.push(a as View); xs.clear(); a.n = 2; return a.n",
    ] {
        tril::check(&program(body)).unwrap_or_else(|err| panic!("{err}\n{body}"));
    }
}

#[test]
fn lexical_views_cannot_return_local_borrows() {
    for helper in [
        "func bad() -> View { val a = Number { n: 1 }; return pass(a as View) }",
        "func bad() -> list<View> { val a = Number { n: 1 }; var xs = list<View>.new(); xs.push(a as View); return xs }",
        "func bad(a: Number) -> View { return a as View }",
    ] {
        let src = format!("{DECLS}\n{helper}\nfunc main() -> i27 {{ return 0 }}");
        let err = tril::check(&src).unwrap_err().to_string();
        assert!(err.contains("borrow"), "{err}\n{helper}");
    }
}

#[test]
fn lexical_views_allow_global_and_param_returns_and_reject_invalid_mutability() {
    let ok_src = format!(
        "{DECLS}
        val GLOBAL_NUM: Number = Number {{ n: 17 }}
        func forward(v: View) -> View {{ return v }}
        func global_view() -> View {{ return GLOBAL_NUM as View }}
        func main() -> i27 {{
            val a = Number {{ n: 25 }}
            return forward(a as View).read() + global_view().read()
        }}"
    );
    let tef = tril::compile_to_tef(&ok_src).unwrap();
    for mode in [
        btvm::vm::ScheduleMode::RoundRobin,
        btvm::vm::ScheduleMode::BankParallel,
    ] {
        let mut vm = btvm::vm::Vm::load(&tef).unwrap();
        vm.set_schedule_mode(mode);
        assert_eq!(vm.run(), btvm::vm::ExecState::Halted);
        assert_eq!(vm.exit_code(), Some(42));
    }

    let upgrade_err = tril::check(&program(
        "var a = Number { n: 1 }; val v = a as View; val m = v as var View; return m.read()",
    ))
    .unwrap_err()
    .to_string();
    assert!(!upgrade_err.is_empty());

    let mut_call_err = tril::check(
        "interface Mut { func bump(var self, n: i27) -> unit }
        struct Cell: Mut {
            var x: i27
            func bump(var self, n: i27) -> unit { self.x += n }
        }
        func bad(m: Mut) -> i27 { m.bump(1); return 0 }
        func main() -> i27 { return 0 }",
    )
    .unwrap_err()
    .to_string();
    assert!(
        mut_call_err.contains("mutable interface view"),
        "{mut_call_err}"
    );
}
