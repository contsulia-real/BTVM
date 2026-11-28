use btvm::vm::{ExecState, ScheduleMode, Vm};

fn execute(src: &str, expected: i64) {
    let tef = tril::compile_to_tef(src).unwrap();
    for mode in [ScheduleMode::RoundRobin, ScheduleMode::BankParallel] {
        let mut vm = Vm::load(&tef).unwrap();
        vm.set_schedule_mode(mode);
        assert_eq!(vm.run(), ExecState::Halted);
        assert_eq!(vm.exit_code(), Some(expected));
    }
}

const COUNTER: &str = "
    interface Counter {
        func read(self) -> i27
        func bump(var self, n: i27) -> unit
    }
    struct Meter: Counter {
        var value: i27
        func read(self) -> i27 { return self.value }
        func bump(var self, n: i27) -> unit { self.value += n }
    }
";

#[test]
fn static_dispatch_has_no_vtable() {
    let src = format!(
        "{COUNTER}
        func read<T: Counter>(m: T) -> i27 {{ return m.read() }}
        func main() -> i27 {{ return read(Meter {{ value: 8 }}) }}"
    );
    assert!(tril::check(&src).unwrap().types.vtables.is_empty());
    execute(&src, 8);
}

#[test]
fn mutable_view_dispatch_and_widening() {
    let src = format!(
        "{COUNTER}
        func run(m: var Counter) -> i27 {{
            m.bump(5)
            val d = m as Counter
            return d.read()
        }}
        func main() -> i27 {{
            var m = Meter {{ value: 8 }}
            return run(m as var Counter)
        }}"
    );
    assert_eq!(tril::check(&src).unwrap().types.vtables.len(), 1);
    execute(&src, 13);
}

#[test]
fn dynamic_var_argument_preserves_preceding_values() {
    execute(
        "
        interface Changer {
            func change(self, var x: i27) -> i27
            func first(self, a: i27, b: i27) -> i27
        }
        extend i27: Changer {
            func change(self, var x: i27) -> i27 { x = self; return x }
            func first(self, a: i27, b: i27) -> i27 { return a }
        }
        func first(a: i27, b: i27) -> i27 { return a }
        func main() -> i27 {
            val n: i27 = 9
            val view = n as Changer
            var x: i27 = 2
            val a = first(x, view.change(x))
            var y: i27 = 3
            val b = view.first(y, view.change(y))
            return a * 1000 + b * 100 + x * 10 + y
        }",
        2399,
    );
}

#[test]
fn dynamic_receiver_is_evaluated_before_argument_rebinds_it() {
    execute(
        "
        interface Reader { func read(self, n: i27) -> i27 }
        extend i27: Reader { func read(self, n: i27) -> i27 { return self + n } }
        val REPLACEMENT: i27 = 9
        func rebind(var v: Reader) -> i27 { v = REPLACEMENT as Reader; return 1 }
        func main() -> i27 {
            val original: i27 = 4
            var v = original as Reader
            val result = v.read(rebind(v))
            return result * 10 + v.read(0)
        }",
        59,
    );
}

#[test]
fn infix_method_dispatches_through_interface_view() {
    execute(
        "
        interface Combine { func combine(self, b: i27) -> i27 }
        extend i27: Combine { func combine(self, b: i27) -> i27 { return self * 10 + b } }
        func main() -> i27 {
            val n: i27 = 4
            val a = n as Combine
            val b: i27 = 2
            return a combine b
        }",
        42,
    );
}

#[test]
fn error_conversion_only_on_error_edge() {
    execute(
        "
        struct Failure { val code: i27 }
        extend Failure: From<i9> {
            func from(move value: i9) -> Failure { return Failure { code: value + 10 } }
        }
        func source(ok: bool) -> Result<i27, i9> {
            return if ok { Ok(2) } else { Err(3) }
        }
        func wrap(ok: bool) -> Result<i27, Failure> { return Ok(source(ok)? + 1) }
        func code(ok: bool) -> i27 {
            return match wrap(ok) { Ok(v) -> v, Err(e) -> e.code }
        }
        func main() -> i27 { return code(true) + code(false) }
    ",
        16,
    );
}

#[test]
fn scalar_receiver_thunk_forwards_composite_arguments_and_result() {
    execute(
        "
        struct Pair { val left: i27, val right: i27 }
        interface Combine { func pair(self, p: Pair) -> Pair }
        extend i9: Combine {
            func pair(self, p: Pair) -> Pair {
                return Pair { left: self + p.left, right: p.right }
            }
        }
        func apply(c: Combine, p: Pair) -> Pair { return c.pair(p) }
        func main() -> i27 {
            val n: i9 = 4
            val p = apply(n as Combine, Pair { left: 6, right: 5 })
            return p.left + p.right
        }
    ",
        15,
    );
}

#[test]
fn enum_implementation_and_non_escaping_temporary_view() {
    execute(
        "
        interface Measure { func size(self) -> i27 }
        enum Sample<T>: Measure {
            One(val item: T)
            func size(self) -> i27 { return 12 }
        }
        func read(d: Measure) -> i27 { return d.size() }
        func main() -> i27 { return read(Sample<i9>.One(8) as Measure) }
    ",
        12,
    );
}

#[test]
fn multi_bound_static_dispatch_has_no_vtable() {
    let src = "
        interface Alpha { func a(self) -> i27 }
        interface Beta { func b(self) -> i27 }
        struct Item: Alpha + Beta {
            val x: i27
            func a(self) -> i27 { return self.x }
            func b(self) -> i27 { return self.x * 3 }
        }
        func combine<T: Alpha + Beta>(item: T) -> i27 {
            return item.a() + item.b()
        }
        func main() -> i27 { return combine(Item { x: 5 }) }
    ";
    assert!(tril::check(src).unwrap().types.vtables.is_empty());
    let tasm = tril::compile_to_tasm(src).unwrap();
    assert!(tasm.contains("JAL [FP+0], __fn_"));
    assert!(!tasm.contains("__vt_"));
    execute(src, 20);
}

#[test]
fn heterogeneous_vec_and_list_dynamic_dispatch() {
    let src = "
        interface Drawable { func weight(self) -> i27 }
        struct Boxed: Drawable {
            val w: i27
            func weight(self) -> i27 { return self.w }
        }
        enum Tagged: Drawable {
            Tag(val k: i9)
            func weight(self) -> i27 {
                return match self { Tagged.Tag(k) -> k + 10 }
            }
        }
        extend i9: Drawable {
            func weight(self) -> i27 { return self * 2 }
        }
        func main() -> i27 {
            val b = Boxed { w: 4 }
            val t = Tagged.Tag(5)
            val n: i9 = 3
            val arr: vec<Drawable, 3> = [b as Drawable, t as Drawable, n as Drawable]
            var xs = list<Drawable>.new()
            xs.push(b as Drawable)
            xs.push(t as Drawable)
            xs.push(n as Drawable)
            var sum: i27 = 0
            for item in arr { sum += item.weight() }
            for item in xs { sum += item.weight() }
            return sum
        }
    ";
    assert_eq!(tril::check(src).unwrap().types.vtables.len(), 3);
    let tasm = tril::compile_to_tasm(src).unwrap();
    assert!(tasm.contains(".segment ro"));
    assert!(tasm.contains("__vt_"));
    assert!(tasm.contains(".word __fn_"));
    assert!(tasm.contains("JAL [FP+0], [FP+"));
    execute(src, 50);
}

#[test]
fn try_from_conversion_unwinds_raii_and_rejects_missing_impl() {
    execute(
        "
        var log: i27 = 0
        struct Res {
            val id: i27
            func drop(var self) -> unit { log = log * 10 + self.id }
        }
        struct InnerErr { val code: i27 }
        struct OuterErr { val code: i27 }
        extend OuterErr: From<InnerErr> {
            func from(move e: InnerErr) -> OuterErr {
                return OuterErr { code: e.code * 10 }
            }
        }
        func fail() -> Result<i27, InnerErr> { return Err(InnerErr { code: 7 }) }
        func step() -> Result<i27, OuterErr> {
            val r1 = Res { id: 1 }
            val r2 = Res { id: 2 }
            val v = fail()?
            return Ok(v + r1.id + r2.id)
        }
        func main() -> i27 {
            val code = match step() { Ok(v) -> v, Err(e) -> e.code }
            return code * 100 + log
        }
    ",
        7021,
    );

    let err = tril::check(
        "
        struct OuterErr { val code: i27 }
        func fail() -> Result<i27, bool> { return Err(true) }
        func step() -> Result<i27, OuterErr> { return Ok(fail()?) }
        func main() -> i27 { return 0 }
    ",
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("From"), "{err}");
}
