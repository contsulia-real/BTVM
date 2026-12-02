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

fn check_view_case(decls: &str, body: &str, diagnostic: Option<&str>) {
    let src = format!("{DECLS}\n{decls}\nfunc main() -> i27 {{\n{body}\n}}");
    let result = tril::check(&src);
    match diagnostic {
        Some(message) => {
            let error = result.unwrap_err().to_string();
            assert!(error.contains(message), "{error}\n{src}");
        }
        None => {
            result.unwrap_or_else(|error| panic!("{error}\n{src}"));
        }
    }
}

#[test]
fn dynamic_mutable_receivers_check_stored_argument_lifetimes() {
    let decls = "
        interface Sink { func set(var self, v: View) -> unit }
        struct Slot: Sink {
            var v: View
            func set(var self, v: View) -> unit { self.v = v }
        }";
    check_view_case(
        decls,
        "val a = Number { n: 0 }; var slot = Slot { v: a as View };
         val sink = slot as var Sink;
         if true { val local = Number { n: 1 }; sink.set(local as View) }; return 0",
        Some("escapes"),
    );
    check_view_case(
        &format!(
            "{decls}\nextend Slot: View {{ func read(self) -> i27 {{ return self.v.read() }} }}"
        ),
        "val a = Number { n: 0 }; var slot = Slot { v: a as View };
         (slot as var Sink).set(slot as View); return 0",
        Some("borrow"),
    );
    check_view_case(
        &format!(
            "{decls}\nfunc write(sink: var Sink) -> unit {{
                    val local = Number {{ n: 1 }}; sink.set(local as View) }}"
        ),
        "return 0",
        Some("escapes"),
    );
    check_view_case(
        decls,
        "var a = Number { n: 0 }; var b = Number { n: 1 };
         var slot = Slot { v: a as View };
         if true { val sink = slot as var Sink; sink.set(b as View) };
         b.n = 2; return slot.v.read()",
        Some("borrow"),
    );
    check_view_case(
        decls,
        "var a = Number { n: 0 }; val b = Number { n: 1 };
         var slot = Slot { v: a as View };
         if true { val sink = slot as var Sink; sink.set(b as View) };
         return slot.v.read()",
        None,
    );
}

#[test]
fn parameter_slots_and_incoming_views_have_distinct_lifetimes() {
    let read = "interface Read { func get(self) -> i27 }
                extend Holder: Read { func get(self) -> i27 { return self.v.read() } }";
    for helper in [
        "func bad(move h: Holder) -> Read { return h as Read }",
        "func bad(var h: Holder) -> Read { return h as Read }",
        "func put(var out: View) -> unit { val a = Number { n: 1 }; out = a as View }",
    ] {
        check_view_case(&format!("{read}\n{helper}"), "return 0", Some("escapes"));
    }
    check_view_case(
        "func inner(h: Holder) -> View { return h.v }
         func forward(v: View) -> View { return v }
         func put(var out: View, v: View) -> unit { out = v }",
        "val a = Number { n: 1 }; val b = Number { n: 2 }; var out = a as View;
         put(out, b as View); return forward(inner(Holder { v: out })).read()",
        None,
    );
}

#[test]
fn mutable_view_reborrows_protect_the_source_until_release() {
    let counter = "
        interface Counter {
            func read(self) -> i27
            func bump(var self, n: i27) -> unit
        }
        extend Number: Counter {
            func read(self) -> i27 { return self.n }
            func bump(var self, n: i27) -> unit { self.n += n }
        }";
    let setup = "var x = Number { n: 0 }; var m = x as var Counter;";
    for body in [
        "val ro = m as Counter; m.bump(1); return ro.read()",
        "val ro = [m as Counter]; m.bump(1); return ro[0].read()",
        "val other = m; m.bump(1); return other.read()",
        "val other = m as var Counter; return m.read()",
    ] {
        check_view_case(counter, &format!("{setup}\n{body}"), Some("borrow"));
    }
    for body in [
        "if true { val ro = m as Counter; ro.read() }; m.bump(1); return m.read()",
        "val y = Number { n: 3 }; var ro = m as Counter; ro = y as Counter;
         m.bump(1); return ro.read()",
        "val other = m; other.bump(1); return other.read()",
    ] {
        check_view_case(counter, &format!("{setup}\n{body}"), None);
    }
}

#[test]
fn replacing_one_view_field_releases_only_its_previous_borrow() {
    let pair = "struct Pair { var v: View, var w: View }";
    let setup = "var a = Number { n: 1 }; var b = Number { n: 2 };
                 var c = Number { n: 3 };
                 var h = Pair { v: a as View, w: c as View }; h.v = b as View;";
    check_view_case(pair, &format!("{setup} a.n = 2; return h.w.read()"), None);
    for mutation in ["b.n = 4", "c.n = 4"] {
        check_view_case(
            pair,
            &format!("{setup} {mutation}; return 0"),
            Some("borrow"),
        );
    }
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

#[test]
fn returned_global_views_conflict_with_direct_and_transitive_accesses() {
    let globals = "
        var MUT_G: Number = Number { n: 1 }
        val IMM_G: Number = Number { n: 9 }
        func mutate() -> unit { MUT_G.n = 2 }
        func indirect() -> unit { mutate() }
        func get_mut() -> var View { return MUT_G as var View }
        func get_imm() -> View { return IMM_G as View }
        func get_g() -> View { val v = MUT_G as View; return v }
    ";
    for (body, ok) in [
        ("val v = get_g(); MUT_G.n = 2; return v.read()", false),
        ("val v = get_g(); indirect(); return v.read()", false),
        ("val v = get_mut(); return MUT_G.n", false),
        ("change(MUT_G, get_g()); return 0", false),
        ("val v = get_imm(); indirect(); return v.read()", true),
        (
            "var v = get_g(); v = get_imm(); indirect(); return v.read()",
            true,
        ),
        ("val v = get_g(); return MUT_G.n + v.read()", true),
    ] {
        // The producer and mutating callees are declared after the caller.
        let src = format!("{DECLS}\nfunc main() -> i27 {{ {body} }}\n{globals}");
        let result = tril::check(&src);
        if ok {
            result.unwrap_or_else(|err| panic!("{body}\n{err}"));
        } else {
            let err = result.unwrap_err().to_string();
            assert!(
                err.contains("borrow") && err.contains("MUT_G"),
                "{body}\n{err}"
            );
        }
    }
}

#[test]
fn returned_global_views_flow_through_recursive_and_dynamic_calls() {
    let src = format!(
        "{DECLS}
        var MUT_G: Number = Number {{ n: 1 }}
        interface Source {{ func get(self) -> View }}
        struct Reader: Source {{
            val flag: bool
            func get(self) -> View {{ return relay(self.flag) }}
        }}
        func main() -> i27 {{
            val r = Reader {{ flag: true }}
            val s = r as Source
            val v = s.get()
            MUT_G.n = 2
            return v.read()
        }}
        func relay(b: bool) -> View {{ return next(b) }}
        func next(b: bool) -> View {{
            if b {{ return MUT_G as View }}
            return relay(true)
        }}"
    );
    let err = tril::check(&src).unwrap_err().to_string();
    assert!(err.contains("borrow") && err.contains("MUT_G"), "{err}");
}

#[test]
fn composite_mutable_views_enforce_exclusivity_on_copy_calls_and_aggregates() {
    let decls = "
        interface Counter {
            func inc(var self) -> i27
            func read(self) -> i27
        }
        struct Cell: Counter {
            var n: i27
            func inc(var self) -> i27 { self.n += 1; return self.n }
            func read(self) -> i27 { return self.n }
        }
        struct Holder {
            var v: var Counter
            func merge(var self, other: Holder) -> i27 {
                return self.v.inc() + other.v.inc()
            }
        }
        struct Pair {
            val a: Holder
            val b: Holder
        }
        enum OptHolder {
            Empty
            Live(val h: Holder)
        }
        func both(a: Holder, b: Holder) -> i27 { return a.v.inc() + b.v.inc() }
        func both_field(a: Holder, v: var Counter) -> i27 { return a.v.inc() + v.inc() }
        func both_gen<T>(a: T, b: T) -> i27 { return 0 }
        func both_vec(a: vec<Holder, 1>, b: vec<Holder, 1>) -> i27 { return a[0].v.inc() + b[0].v.inc() }
        func peek_slice(...hs: Holder) -> i27 { return hs[0].v.read() }
    ";
    let setup = "var c = Cell { n: 0 }; var h = Holder { v: c as var Counter };";
    for (name, body) in [
        (
            "struct copy",
            "val copy = h; return h.v.inc() + copy.v.inc()",
        ),
        (
            "struct copy read",
            "val copy = h; return h.v.read() + copy.v.read()",
        ),
        (
            "vec copy",
            "val vs = [h]; val vs2 = vs; return vs[0].v.inc() + vs2[0].v.inc()",
        ),
        ("enum copy", "val e = OptHolder.Live(h); return h.v.inc()"),
        (
            "enum double copy",
            "val e1 = OptHolder.Live(h); val e2 = e1; val e3 = e1; return 0",
        ),
        (
            "enum match after copy",
            "val e1 = OptHolder.Live(h); val e2 = e1; return match e1 { OptHolder.Empty -> 0, OptHolder.Live(x) -> x.v.inc() }",
        ),
        ("two struct args", "return both(h, h)"),
        ("struct plus field arg", "return both_field(h, h.v)"),
        ("generic two args", "return both_gen(h, h)"),
        ("method self plus arg", "return h.merge(h)"),
        ("two vec args", "val vs = [h]; return both_vec(vs, vs)"),
        ("vec literal dup", "val vs = [h, h]; return 0"),
        (
            "struct literal dup",
            "val p = Pair { a: h, b: h }; return 0",
        ),
        (
            "repeat mut view",
            "val m = c as var Counter; val xs = [m; 2]; return 0",
        ),
        ("repeat composite view", "val xs = [h; 2]; return 0"),
        (
            "variadic slice composite copy",
            "func f(...hs: Holder) -> i27 { val x = hs[0]; return x.v.inc() }; return 0",
        ),
    ] {
        let src = format!("{decls}\nfunc main() -> i27 {{ {setup} {body} }}");
        assert!(
            tril::check(&src).is_err(),
            "{name} should have been rejected:\n{src}"
        );
    }

    for (name, body) in [
        (
            "overwrite struct releases",
            "var c2 = Cell { n: 5 }; var copy = h; copy = Holder { v: c2 as var Counter }; return h.v.inc() + copy.v.read()",
        ),
        (
            "inner scope struct copy releases",
            "if true { val copy = h; copy.v.inc() }; return h.v.inc()",
        ),
        (
            "repeat composite len 1",
            "val xs = [h; 1]; return xs[0].v.inc()",
        ),
        ("variadic slice composite read", "return peek_slice(h)"),
        (
            "enum Empty allows original access",
            "val e = OptHolder.Empty; return h.v.inc()",
        ),
    ] {
        let src = format!("{decls}\nfunc main() -> i27 {{ {setup} {body} }}");
        tril::check(&src).unwrap_or_else(|err| panic!("{name} failed: {err}\n{src}"));
    }
}
