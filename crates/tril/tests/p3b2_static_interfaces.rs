use btvm::vm::{ExecState, Vm};

fn run(src: &str, expected: i64) {
    let program = tril::check(src).unwrap();
    assert!(program.types.vtables.is_empty());
    let mut vm = Vm::load(&tril::compile_to_tef(src).unwrap()).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert_eq!(vm.exit_code(), Some(expected));
}

#[test]
fn bounded_calls_use_direct_implementations() {
    run(
        r#"
        interface Read { func read(self) -> i27 }
        struct Cell: Read {
            val v: i27
            func read(self) -> i27 { return self.v }
        }
        struct Box<T> { val inner: T }
        extend<T: Read> Box<T>: Read {
            func read(self) -> i27 { return self.inner.read() }
        }
        func get<T: Read>(a: T) -> i27 { return a.read() }
        func main() -> i27 { return get(Box { inner: Cell { v: 19 } }) }
    "#,
        19,
    );
}

#[test]
fn bounded_static_from_calls_substitute_self() {
    run(
        r#"
        struct Wrapped { val v: i27 }
        extend Wrapped: From<i27> {
            func from(move x: i27) -> Wrapped { return Wrapped { v: x } }
        }
        func wrap<T: From<i27>>(x: i27) -> T { return T.from(x) }
        func main() -> i27 { return wrap<Wrapped>(9).v + Wrapped.from(4).v }
    "#,
        13,
    );
}

#[test]
fn conditional_extensions_resolve_transitive_bounds_in_reverse_order() {
    run(
        r#"
        interface A { func a(self) -> i27 }
        interface B { func b(self) -> i27 }
        interface C { func c(self) -> i27 }
        struct S { val n: i27 }
        extend<T: B> T: C {
            func c(self) -> i27 { return self.b() + 1 }
        }
        extend<T: A> T: B {
            func b(self) -> i27 { return self.a() + 1 }
        }
        extend S: A {
            func a(self) -> i27 { return self.n }
        }
        func get<T: C>(x: T) -> i27 { return x.c() }
        func main() -> i27 { return get(S { n: 40 }) }
        "#,
        42,
    );
}

#[test]
fn conditional_extensions_require_a_base_implementation() {
    let err = tril::check(
        r#"
        interface A { func a(self) -> i27 }
        interface B { func b(self) -> i27 }
        struct S { val n: i27 }
        extend<T: A> T: B { func b(self) -> i27 { return 1 } }
        extend<T: B> T: A { func a(self) -> i27 { return 2 } }
        func get<T: B>(x: T) -> i27 { return x.b() }
        func main() -> i27 { return get(S { n: 40 }) }
        "#,
    )
    .unwrap_err();
    assert!(err.to_string().contains("does not implement"), "{err}");
}

#[test]
fn attached_destructor_cannot_satisfy_interface_requirement() {
    let err = tril::check(
        r#"
        interface Dropper { func drop(var self) -> unit }
        struct Owner: Dropper {
            var n: i27
            func drop(var self) -> unit { self.n = 0 }
        }
        func main() -> i27 { return 0 }
        "#,
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("cannot bind RAII destructor 'drop' as an interface method"),
        "{err}"
    );
}

#[test]
fn implementation_diagnostics() {
    for (src, expected) in [
        (
            "interface I { func get(self) -> i27 }\nstruct S: I { val x: i27 }",
            "missing method",
        ),
        (
            "interface I { func get(self) -> i27 }\nextend i27: I { func get(var self) -> i27 { return 1 } }",
            "signature mismatch",
        ),
        (
            "interface I { func get(self) -> i27 }\nextend i27: I { func other(self) -> unit { return } }",
            "extra method",
        ),
        (
            "interface I { func get(self) -> i27 }\nstruct S { val x: i27 }\nfunc read<T: I>(x: T) -> i27 { return 0 }\nfunc invalid() -> i27 { return read(S { x: 1 }) }",
            "does not implement",
        ),
    ] {
        let err = tril::check(&format!("{src}\nfunc main() -> i27 {{ return 0 }}")).unwrap_err();
        assert!(err.to_string().contains(expected), "{err}");
    }
}

#[test]
fn generic_interface_methods_dispatch_statically() {
    run(
        r#"
        interface Map { func pass<T>(self, x: T) -> T }
        struct Marker { val v: i27 }
        extend Marker: Map {
            func pass<U>(self, x: U) -> U { return x }
        }
        func get<T: Map>(m: T) -> i27 { return m.pass(21) }
        func main() -> i27 { return get(Marker { v: 0 }) }
    "#,
        21,
    );
}

#[test]
fn extension_visibility_follows_its_module() {
    let lib = "pub interface Read { func read(self) -> i27 }\npub struct S { pub val x: i27 }";
    let entry = "use lib.*\nfunc main() -> i27 { val s = S { x: 42 }\nreturn s.read() }";
    let extension = "extend S: Read { func read(self) -> i27 { return self.x } }";
    assert!(
        tril::compile_modules_to_tef(entry, &[("lib", &format!("{lib}\n{extension}"))]).is_err()
    );
    let tef = tril::compile_modules_to_tef(entry, &[("lib", &format!("{lib}\npub {extension}"))])
        .unwrap();
    let mut vm = Vm::load(&tef).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert_eq!(vm.exit_code(), Some(42));
}
