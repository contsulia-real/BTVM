use btvm::vm::{ExecState, ScheduleMode, Vm};

fn execute(src: &str, expected: i64) {
    let tef = tril::compile_to_tef(src).unwrap_or_else(|err| panic!("{err}\n{src}"));
    for mode in [ScheduleMode::RoundRobin, ScheduleMode::BankParallel] {
        let mut vm = Vm::load(&tef).unwrap();
        vm.set_schedule_mode(mode);
        assert_eq!(vm.run(), ExecState::Halted);
        assert_eq!(vm.exit_code(), Some(expected));
    }
}

fn execute_modules(entry_src: &str, modules: &[(&str, &str)], expected: i64) {
    let tef = tril::compile_modules_to_tef(entry_src, modules)
        .unwrap_or_else(|err| panic!("{err}\n{entry_src}"));
    for mode in [ScheduleMode::RoundRobin, ScheduleMode::BankParallel] {
        let mut vm = Vm::load(&tef).unwrap();
        vm.set_schedule_mode(mode);
        assert_eq!(vm.run(), ExecState::Halted);
        assert_eq!(vm.exit_code(), Some(expected));
    }
}

fn check_err(src: &str) -> String {
    tril::check(src).unwrap_err().to_string()
}

#[test]
fn generic_functions_explicit_inferred_and_hint_context() {
    execute(
        "
        struct Rect {
            val w: i27,
            val h: i27
        }
        func identity<T>(move x: T) -> T {
            return move x
        }
        func first<A, B>(move a: A, move b: B) -> A {
            return move a
        }
        func empty_list<T>() -> list<T> {
            return list<T>.new()
        }
        func main() -> Result<i27, Error> {
            val a = identity<i27>(10)
            val b = identity(7)
            val s = identity<string>(\"hi\")
            val r = identity(Rect { w: 3, h: 4 })
            val f = first(5, \"drop_b\")
            var xs: list<i27> = empty_list()
            xs.try_push(8)?
            return Ok(a + b + s.len() + r.w * r.h + f + xs[0])
        }
        ",
        10 + 7 + 2 + 12 + 5 + 8,
    );
}

#[test]
fn generic_structs_enums_trit_layouts_match_and_loop_fixed_point() {
    let layout_src = "
        struct Box<T> { val inner: T }
        struct Pair<A, B> { val first: A, val second: B }
        enum Option<T> { None, Some(val v: T) }
        enum Either<L, R> { Left(val l: L), Right(val r: R) }
        func use_types(
            b1: Box<trit>,
            b2: Box<vec<i27, 3>>,
            p: Pair<i9, i27>,
            o1: Option<i9>,
            o2: Option<Pair<i27, i27>>,
            e: Either<i9, vec<i27, 3>>
        ) -> i27 {
            return 0
        }
        func main() -> i27 {
            val a = Box<trit> { inner: 0t+ }
            val b = Box<vec<i27, 3>> { inner: [1, 2, 3] }
            val c = Pair<i9, i27> { first: 1, second: 2 }
            val d = Option<i9>.Some(3)
            val e = Option<Pair<i27, i27>>.None
            val f = Either<i9, vec<i27, 3>>.Right([4, 5, 6])
            return use_types(a, b, c, d, e, f)
        }
    ";
    let typed = tril::check(layout_src).unwrap();
    let use_sig = typed
        .funcs
        .iter()
        .find(|f| f.symbol.ends_with("__use_types") || f.symbol.contains("use_types"))
        .expect("use_types");
    let param_ty = |idx: usize| use_sig.locals[use_sig.params[idx].0].ty;
    assert_eq!(typed.types.width_trits(param_ty(0)), 1);
    assert_eq!(typed.types.width_trits(param_ty(1)), 81);
    assert_eq!(typed.types.width_trits(param_ty(2)), 36);
    assert_eq!(typed.types.width_trits(param_ty(3)), 1 + 9);
    assert_eq!(typed.types.width_trits(param_ty(4)), 1 + 54);
    assert_eq!(typed.types.width_trits(param_ty(5)), 1 + 81);

    // End-to-end execution of inferred & explicit structs, enums, patterns, plus loop fixed-point retry calling generics.
    execute(
        "
        struct Box<T> { var value: T }
        struct Pair<A, B> { val first: A, val second: B }
        enum Option<T> { None, Some(val v: T) }
        enum Either<L, R> { Left(val l: L), Right(val r: R) }
        struct Res { val id: i27, func drop(var self) -> unit {} }
        func take_res(move r: Res) -> i27 { return r.id }
        func inc<T>(x: i27, tag: T) -> i27 { return x + 1 }
        func make_none<T>() -> Option<T> { return Option.None }
        func eval_opt(opt: Option<i27>) -> i27 {
            return match opt {
                Option.Some(v) -> v,
                Option.None -> 100
            }
        }
        func main() -> i27 {
            var b = Box { value: 11 }
            b.value = 12
            val p = Pair<i9, i27> { first: 2, second: b.value }
            val o1 = Option<i27>.Some(p.first + p.second)
            val o2: Option<i27> = make_none()
            val e = Either<i27, bool>.Right(true)
            val ev = match e {
                Either<i27, bool>.Left(n) -> n,
                Either.Right(flag) -> if flag { 7 } else { 0 }
            }
            var acc = 0
            var slot = Res { id: 1 }
            var i = 0
            while i < 3 {
                func step_local(n: i27) -> i27 { return n }
                acc += inc(step_local(i), o1)
                slot = Res { id: i + 2 }
                if i == 0 {
                    acc += take_res(move slot)
                    i += 1
                    continue
                }
                i += 1
            }
            return eval_opt(o1) + eval_opt(o2) + ev + acc
        }
        ",
        14 + 100 + 7 + (1 + 2 + 2 + 3),
    );
}

#[test]
fn generic_inherent_static_builder_and_extension_methods() {
    execute(
        "
        struct Box<T> {
            var value: T,
            pub func new(move v: T) -> Box<T> {
                return Box<T> { value: move v }
            }
            pub func get(self) -> T {
                return self.value
            }
            pub func set(var self, move v: T) -> unit {
                self.value = move v
                return
            }
            pub func into_inner(move self) -> T {
                return self.value
            }
            pub func combine<U>(self, b: U, f_scale: i27) -> i27 {
                return f_scale
            }
        }
        struct Pair<A, B> { val first: A, val second: B }
        struct Builder {
            val bias: i27,
            pub func wrap<T>(self, move x: T) -> Box<T> {
                return Box.new(move x)
            }
            pub func pair_static<A, B>(move a: A, move b: B) -> Pair<A, B> {
                return Pair { first: move a, second: move b }
            }
        }
        func<T> Box<T>.read_plus(self) -> T {
            return self.value
        }
        func Box<i27>.double(self) -> i27 {
            return self.value * 2
        }
        func<T, const N: i27> vec<T, N>.first(self) -> T {
            return self[0]
        }
        func<T> list<T>.last_idx(self) -> i27 {
            return self.len() - 1
        }
        func<T> i27.make_pair(self, move x: T) -> Pair<i27, T> {
            return Pair { first: self, second: move x }
        }
        func main() -> Result<i27, Error> {
            var b = Box.new(5)
            b.set(9)
            val b2 = Box<i27>.new(4)
            val builder = Builder { bias: 100 }
            val wrapped = builder.wrap(12)
            val ps = Builder.pair_static(3, \"abc\")
            val v: vec<i27, 3> = [20, 30, 40]
            var xs = list<i27>.new()
            xs.try_push(1)?; xs.try_push(2)?
            val ip = 6.make_pair<i9>(7)
            val c = b.combine<bool>(true, 11)
            return Ok(
                b.get()
                + b.read_plus()
                + b.double()
                + b2.into_inner()
                + wrapped.get()
                + ps.first + ps.second.len()
                + v.first()
                + xs.last_idx()
                + ip.first + (ip.second as i27)
                + c
            )
        }
        ",
        9 + 9 + 18 + 4 + 12 + 3 + 3 + 20 + 1 + 6 + 7 + 11,
    );
}

#[test]
fn const_generics_vectors_and_inference() {
    execute(
        "
        struct FixedBuf<T, const N: i27> {
            val data: vec<T, N>,
            pub func len_val(self) -> i27 {
                return N
            }
        }
        func repeat_const<T, const N: i27>(x: T) -> vec<T, N> {
            return [x; N]
        }
        func vec_len<T, const N: i27>(v: vec<T, N>) -> i27 {
            return N
        }
        struct Res { val id: i27, func drop(var self) -> unit {} }
        func repeat_one<const N: i27>(move r: Res) -> vec<Res, N> {
            return [move r; N]
        }
        func main() -> i27 {
            val buf = FixedBuf<i27, 4> { data: repeat_const<i27, 4>(3) }
            val v5: vec<i27, 5> = repeat_const(2)
            val one = repeat_one<1>(Res { id: 9 })
            return buf.len_val() + buf.data[2] + vec_len(v5) + v5.len() + one[0].id
        }
        ",
        4 + 3 + 5 + 5 + 9,
    );

    let err_non_copy = check_err(
        "
        struct Res { val id: i27, func drop(var self) -> unit {} }
        func repeat_bad<const N: i27>() -> vec<Res, N> {
            return [Res { id: 1 }; N]
        }
        func main() -> i27 {
            val xs = repeat_bad<2>()
            return 0
        }
        ",
    );
    assert!(
        err_non_copy.contains("cannot repeat non-Copy type"),
        "{err_non_copy}"
    );

    let err_mismatch = check_err(
        "
        func takes4(v: vec<i27, 4>) -> i27 { return v.len() }
        func fill<T, const N: i27>(x: T) -> vec<T, N> { return [x; N] }
        func main() -> i27 { return takes4(fill<i27, 3>(1)) }
        ",
    );
    assert!(
        err_mismatch.contains("type mismatch") || err_mismatch.contains("expected"),
        "{err_mismatch}"
    );
}

#[test]
fn monomorphization_instance_deduplication_in_typed_funcs_and_tasm() {
    let src = "
        struct Box<T> {
            val v: T,
            pub func new(move x: T) -> Box<T> { return Box<T> { v: move x } }
            pub func val_of(self) -> T { return self.v }
        }
        func identity<T>(move x: T) -> T {
            return move x
        }
        func helper1(a: i27, b: i9) -> i27 {
            val x = Box<i27>.new(identity(a))
            val y = Box<i9>.new(identity(b))
            return x.val_of() + (y.val_of() as i27)
        }
        func helper2(c: i27) -> i27 {
            val x = Box.new(identity<i27>(c))
            return identity(x.val_of())
        }
        func main() -> i27 {
            return helper1(10, 5) + helper2(7)
        }
    ";
    let typed = tril::check(src).unwrap();
    let tasm = tril::compile_to_tasm(src).unwrap();
    let id_count = typed
        .funcs
        .iter()
        .filter(|f| f.symbol.contains("__identity_"))
        .count();
    let box_new_count = typed
        .funcs
        .iter()
        .filter(|f| f.symbol.contains("__new__"))
        .count();
    assert_eq!(
        id_count, 2,
        "expected exactly i27 and i9 instantiations of identity"
    );
    assert_eq!(
        box_new_count, 2,
        "expected exactly Box<i27>.new and Box<i9>.new"
    );

    let mono_id_defs = tasm
        .lines()
        .filter(|l| l.ends_with(':') && !l.contains("_bb") && l.contains("__identity_"))
        .count();
    assert_eq!(
        mono_id_defs, 2,
        "expected deduplicated TASM labels:\n{tasm}"
    );
    execute(src, 22);
}

#[test]
fn generic_ownership_raii_drop_and_try_unwinding() {
    execute(
        "
        var log: i27 = 0
        struct Res {
            val id: i27,
            func drop(var self) -> unit {
                log = log * 10 + self.id
            }
        }
        struct Tracked<T> {
            val id: i27,
            val inner: T,
            func drop(var self) -> unit {
                log = log * 10 + self.id
            }
        }
        enum Maybe<T> { None, Some(val v: T) }
        func fail() -> Result<i27, Error> {
            return Err(Error { code: 4 })
        }
        func run_try() -> Result<i27, Error> {
            val a = Tracked<Res> { id: 1, inner: Res { id: 2 } }
            val b = Maybe<Res>.Some(Res { id: 3 })
            val _x = fail()?
            return Ok(a.inner.id)
        }
        func main() -> i27 {
            val c = match run_try() {
                Ok(v) -> v,
                Err(e) -> e.code
            }
            return log * 10 + c
        }
        ",
        // Reverse order: `b` drops first (Res 3), then `a` (Tracked.drop 1 then field Res 2), then Err 4 => 3124
        3124,
    );

    let err_moved = check_err(
        "
        struct Res { val id: i27, func drop(var self) -> unit {} }
        struct Box<T> { val inner: T }
        func take<T>(move x: T) -> T { return x }
        func main() -> i27 {
            val b = Box { inner: Res { id: 1 } }
            val b2 = take(b)
            return b.inner.id + b2.inner.id
        }
        ",
    );
    assert!(err_moved.contains("moved"), "{err_moved}");
    let err_borrow_move = check_err(
        "
        struct Res { val id: i27, func drop(var self) -> unit {} }
        struct Box<T> { val inner: T }
        func take<T>(move x: T) -> T { return x }
        func bad<T>(x: T) -> T { return take(x) }
        func main() -> i27 {
            val b = Box { inner: Res { id: 1 } }
            val b2 = bad(b)
            return b2.inner.id
        }
        ",
    );
    assert!(err_borrow_move.contains("borrowed"), "{err_borrow_move}");

    let err_var_widen = check_err(
        "
        func bump<T>(var x: T, v: T) -> unit { x = v; return }
        func main() -> i27 {
            var small: i9 = 1
            val big: i27 = 2
            bump(small, big)
            return 0
        }
        ",
    );
    assert!(
        err_var_widen.contains("prohibits implicit widening")
            || err_var_widen.contains("conflicting types"),
        "{err_var_widen}"
    );
}

#[test]
fn recursive_generics_valid_vs_infinite() {
    execute(
        "
        struct Node<T> {
            val value: T,
            val next: ptr<Node<T>>?
        }
        struct Tree<T> {
            val value: T,
            var children: list<Tree<T>>
        }
        func countdown<T>(n: i27, x: T) -> i27 {
            if n <= 0 { return 0 }
            return 1 + countdown(n - 1, x)
        }
        func main() -> Result<i27, Error> {
            val tail = Node<i27> { value: 30, next: null }
            val ptail = unsafe { ptr_of(tail) }
            val head = Node<i27> { value: 12, next: ptail }
            var root = Tree<i27> { value: 5, children: list<Tree<i27>>.new() }
            var leaf = Tree<i27> { value: 6, children: list<Tree<i27>>.new() }
            leaf.children.try_push(Tree<i27> { value: 7, children: list<Tree<i27>>.new() })?
            root.children.try_push(move leaf)?
            val child_val = root.children[0].value
            val grand_val = root.children[0].children[0].value
            val pnext = head.next
            var next_val = 0
            if !pnext.is_null() {
                unsafe {
                    val p: ptr<Node<i27>> = pnext as ptr<Node<i27>>
                    next_val = (*p).value
                }
            }
            return Ok(head.value + next_val + root.value + child_val + grand_val + countdown(4, true))
        }
        ",
        12 + 30 + 5 + 6 + 7 + 4,
    );

    let err_cycle = check_err(
        "
        struct Bad<T> { val next: Bad<T> }
        func main() -> i27 {
            val b: ptr<Bad<i27>>? = null
            return 0
        }
        ",
    );
    assert!(
        err_cycle.contains("cycle") || err_cycle.contains("infinite size"),
        "{err_cycle}"
    );

    let err_enum_cycle = check_err(
        "
        enum Cycle<T> { Base(val v: T), Step(val next: Cycle<T>) }
        func main() -> i27 {
            val p: ptr<Cycle<i27>>? = null
            return 0
        }
        ",
    );
    assert!(
        err_enum_cycle.contains("cycle") || err_enum_cycle.contains("infinite size"),
        "{err_enum_cycle}"
    );

    let err_poly = check_err(
        "
        struct Box<T> { val v: T }
        func inf<T>(x: T) -> i27 {
            return inf<Box<T>>(Box<T> { v: x })
        }
        func main() -> i27 {
            return inf<i27>(1)
        }
        ",
    );
    assert!(err_poly.contains("depth limit exceeded"), "{err_poly}");
}

#[test]
fn cross_module_generics_visibility_and_hygiene() {
    let lib_src = "
        func secret_bias() -> i27 { return 100 }
        pub struct Box<T> {
            pub var value: T,
            pub func new(move v: T) -> Box<T> {
                return Box<T> { value: move v }
            }
            func hidden(self) -> i27 { return 999 }
        }
        pub enum Maybe<T> {
            None,
            Some(val v: T)
        }
        pub func id_with_bias<T>(x: i27, extra: T) -> i27 {
            return x + secret_bias()
        }
        pub func<T> Box<T>.read(self) -> T {
            return self.value
        }
    ";
    let reexport_src = "
        pub use lib.{Box, Maybe, id_with_bias}
    ";
    let entry_src = "
        use lib
        use reexport as r
        func secret_bias() -> i27 { return 1 }
        func main() -> i27 {
            val b1 = r.Box<i27>.new(5)
            val b2 = lib.Box.new(6)
            val m1 = r.Maybe<i27>.Some(7)
            val m2: lib.Maybe<i27> = lib.Maybe.None
            val v1 = match m1 { r.Maybe.Some(v) -> v, r.Maybe.None -> 0 }
            val v2 = match m2 { lib.Maybe.Some(v) -> v, lib.Maybe.None -> 10 }
            return b1.read() + b2.read() + v1 + v2 + lib.id_with_bias(4, true) + secret_bias()
        }
    ";
    execute_modules(
        entry_src,
        &[("lib", lib_src), ("reexport", reexport_src)],
        5 + 6 + 7 + 10 + (4 + 100) + 1,
    );

    let err_priv_method = tril::check_modules(
        "use lib\nfunc main() -> i27 { val b = lib.Box.new(1); return b.hidden() }",
        &[("lib", lib_src)],
    )
    .unwrap_err()
    .to_string();
    assert!(err_priv_method.contains("private"), "{err_priv_method}");

    let err_priv_func = tril::check_modules(
        "use lib\nfunc main() -> i27 { return lib.helper<i27>(1) }",
        &[(
            "lib",
            "func helper<T>(x: T) -> i27 { return 1 }\npub func ok() -> i27 { return 0 }",
        )],
    )
    .unwrap_err()
    .to_string();
    assert!(err_priv_func.contains("private"), "{err_priv_func}");
}

#[test]
fn parser_disambiguation_and_negative_generic_errors() {
    execute(
        "
        func cmp_lt(a: i27, b: i27) -> i27 {
            var acc = 0
            if a < b { acc += 1 }
            while a < b { acc += 2; break }
            return acc
        }
        func main() -> i27 { return cmp_lt(1, 5) }
        ",
        3,
    );

    assert!(check_err("func main<T>() -> i27 { return 0 }").contains("cannot have generic"));
    assert!(
        check_err(
            "func f<T>(x: T) -> T { return x }\nfunc main() -> i27 { return f<i27, bool>(1) }"
        )
        .contains("generic")
    );
    assert!(check_err(
        "func same<T>(a: T, b: T) -> T { return a }\nfunc main() -> i27 { return same(1, true) }"
    )
    .contains("conflicting types"));
    assert!(
        check_err("func empty<T>() -> i27 { return 0 }\nfunc main() -> i27 { return empty() }")
            .contains("cannot infer")
    );
    assert!(
        check_err(
            "func plain(x: i27) -> i27 { return x }\nfunc main() -> i27 { return plain<i27>(1) }"
        )
        .contains("not generic")
    );
    assert!(check_err("struct R<T> { val x: T, func drop(var self) -> unit {} }\nfunc main() -> i27 { val r = R { x: 1 }; r.drop(); return 0 }").contains("forbidden"));
    assert!(
        check_err("func<T> T.foo(self) -> i27 { return 0 }\nfunc main() -> i27 { return 0 }")
            .contains("deferred to P3-B2")
    );
}

#[test]
fn review_fix_generic_extension_explicit_receiver_mismatch_and_cache_isolation() {
    execute(
        "
        func<T, const N: i27> vec<T, N>.declared_len(self) -> i27 {
            return N
        }
        func main() -> i27 {
            val v3: vec<i27, 3> = [1, 2, 3]
            val v4: vec<i27, 4> = [1, 2, 3, 4]
            return v3.declared_len<i27, 3>() + v4.declared_len<i27, 4>()
        }
        ",
        7,
    );

    let err = check_err(
        "
        func<T, const N: i27> vec<T, N>.declared_len(self) -> i27 {
            return N
        }
        func main() -> i27 {
            val v: vec<i27, 3> = [1, 2, 3]
            return v.declared_len<i27, 4>()
        }
        ",
    );
    assert!(
        err.contains("expected type `vec<i27, 4>`, found `vec<i27, 3>`"),
        "{err}"
    );
}

#[test]
fn review_fix_const_generic_declared_int_type_bounds_and_eval_width() {
    execute(
        "
        func wrap_i3<const N: i3>() -> i27 {
            return N + 1
        }
        func take_i9<T, const N: i9>(v: vec<T, N>) -> i27 {
            return N
        }
        func main() -> i27 {
            val big: vec<i27, 100> = [1; 100]
            return wrap_i3<13>() + take_i9(big)
        }
        ",
        -13 + 100,
    );

    let err_explicit_i3 = check_err(
        "
        func length<const N: i3>() -> i27 { return N }
        func main() -> i27 { return length<14>() }
        ",
    );
    assert!(
        err_explicit_i3.contains("exceeds maximum (13)"),
        "{err_explicit_i3}"
    );

    let err_inferred_i3 = check_err(
        "
        func vlen<T, const N: i3>(v: vec<T, N>) -> i27 { return N }
        func main() -> i27 {
            val v: vec<i27, 14> = [0; 14]
            return vlen(v)
        }
        ",
    );
    assert!(
        err_inferred_i3.contains("exceeds maximum (13)"),
        "{err_inferred_i3}"
    );

    let err_i9 = check_err(
        "
        func cap_i9<const N: i9>() -> i27 { return N }
        func main() -> i27 { return cap_i9<9842>() }
        ",
    );
    assert!(err_i9.contains("exceeds maximum (9841)"), "{err_i9}");
}

#[test]
fn review_fix_move_self_forbids_list_index_lvalue() {
    for program in [
        "
        struct Res {
            val id: i27,
            func consume(move self) -> i27 { return self.id }
            func drop(var self) -> unit {}
        }
        func main() -> i27 {
            var xs = list<Res>.new()
            xs.push(Res { id: 1 })
            return xs[0].consume()
        }
        ",
        "
        struct Box<T> {
            val id: T,
            func consume(move self) -> T { return self.id }
            func drop(var self) -> unit {}
        }
        func main() -> i27 {
            var xs = list<Box<i27>>.new()
            xs.push(Box<i27> { id: 1 })
            return xs[0].consume()
        }
        ",
    ] {
        let err = check_err(program);
        assert!(err.contains("consumes `move self`"), "{err}");
    }
}
