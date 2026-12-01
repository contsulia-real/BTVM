use btvm::core::Width;
use btvm::host::MemoryHost;
use btvm::vm::{ExecState, FaultDetail, FaultKind, ScheduleMode, Vm};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

const MODES: [ScheduleMode; 2] = [ScheduleMode::RoundRobin, ScheduleMode::BankParallel];

fn execute(src: &str, verify: impl Fn(&Vm)) {
    let tef = tril::compile_to_tef(src).unwrap_or_else(|err| panic!("{err}\n{src}"));
    for mode in MODES {
        let mut host = MemoryHost::new();
        host.set_monotonic(2, 999_999_999, 2);
        host.set_realtime(-1, 456);
        let mut vm = Vm::load_with_host(&tef, Box::new(host)).unwrap();
        vm.set_schedule_mode(mode);
        assert_eq!(vm.run(), ExecState::Halted, "{mode:?}: {:?}", vm.fault());
        assert_eq!(vm.exit_code(), Some(0), "{mode:?}");
        verify(&vm);
    }
}

#[test]
fn task_handle_and_scope_run_independent_reductions() {
    let src = r#"
        use std.parallel
        use std.sys

        struct Worker: parallel.Task {
            val cid: i27
            val data: vec<i27, 4>
            func run(var self) -> i27 {
                if parallel.controller_id() != self.cid { return -1 }
                parallel.yield_now()
                match sys.clock(sys.CLOCK_MONOTONIC) {
                    Ok(stamp) -> { if stamp.sec != 3 { return -1 } }
                    Err(_) -> return -1
                }
                val weights: vec<trit, 4> = [0t+, 0t-, 0t+, 0t0]
                return self.data.tdot(weights) + self.data.sum()
            }
        }

        func value(outcome: parallel.JoinOutcome) -> i27 {
            match outcome {
                parallel.JoinOutcome.Completed(n) -> return n
                parallel.JoinOutcome.Faulted -> return -1
            }
        }

        func main() -> Result<i27, Error> {
            val start = sys.clock(sys.CLOCK_MONOTONIC)?
            if parallel.controller_id() != 0 { return Ok(1) }
            var a = Worker { cid: 1, data: [10, 3, 5, 99] }
            var b = Worker { cid: 2, data: [-2, 4, 8, 123] }
            var c = Worker { cid: 3, data: [7, 7, 1, 0] }
            var handle = parallel.TaskHandle.spawn(a as var parallel.Task)?
            var scope = parallel.Scope.with_stack(8192)?
            scope.spawn(b as var parallel.Task)?
            scope.spawn_with_stack(c as var parallel.Task, parallel.GUARD_TRITS)?
            if handle.cid() != 1 { return Ok(2) }
            if handle.stack_total_trits() != parallel.DEFAULT_STACK_TRITS + parallel.GUARD_TRITS {
                return Ok(3)
            }
            if value(handle.join()) != 129 or value(handle.join()) != -1 { return Ok(4) }
            val outcomes = scope.join_all()?
            if outcomes.len() != 2 or value(outcomes[0]) != 135 or value(outcomes[1]) != 16 {
                return Ok(5)
            }
            val empty = scope.join_all()?
            if empty.len() != 0 { return Ok(6) }
            val end = sys.clock(sys.CLOCK_MONOTONIC)?
            if start.sec != 2 or start.nsec != 999999999 or end.sec != 3 or end.nsec != 7 {
                return Ok(7)
            }
            val realtime = sys.clock(sys.CLOCK_REALTIME)?
            if realtime.sec != -1 or realtime.nsec != 456 { return Ok(8) }
            match sys.clock(-1) {
                Ok(_) -> return Ok(9)
                Err(e) -> { if e.code != sys.EINVAL { return Ok(10) } }
            }
            return Ok(0)
        }
    "#;
    let tasm = tril::compile_to_tasm(src).unwrap();
    assert_eq!(tasm.matches("__tril_worker_trampoline:").count(), 1);
    execute(src, |vm| {
        assert_eq!(vm.controllers().len(), 4);
        assert!(vm.controllers().iter().all(|c| c.fault().is_none()));
    });
}

#[test]
fn copy_receiver_is_evaluated_before_later_arguments() {
    execute(
        r#"
        struct Pair {
            var a: i27
            var b: i27
            func sum(self, n: i27) -> i27 { return self.a + self.b + n }
        }
        var pair: Pair = Pair { a: 1, b: 2 }
        func change() -> i27 { pair.a = 10; return 3 }
        func update(var p: Pair) -> i27 { p.a = 7; return 0 }
        func main() -> i27 {
            if pair.sum(change()) != 6 { return 1 }
            if pair.sum(3) != 15 { return 2 }
            var local = Pair { a: 3, b: 4 }
            if local.sum(update(local)) != 7 { return 3 }
            if local.a != 7 { return 4 }
            return 0
        }
        "#,
        |_| {},
    );
}

#[test]
fn worker_cannot_spawn_an_unsupervised_task() {
    execute(
        r#"
        use std.parallel.{Task, TaskHandle, JoinOutcome}
        use std.sys
        struct Leaf: Task {
            val dummy: i27
            func run(var self) -> i27 { return 42 }
        }
        struct Parent: Task {
            val dummy: i27
            func run(var self) -> i27 {
                var leaf = Leaf { dummy: 0 }
                match TaskHandle.spawn(leaf as var Task) {
                    Ok(_) -> return 1
                    Err(e) -> { if e.code != sys.EACCES { return 2 } }
                }
                match TaskHandle.spawn_with_stack(leaf as var Task, 0) {
                    Ok(_) -> return 3
                    Err(e) -> return e.code - sys.EACCES
                }
            }
        }
        func main() -> Result<i27, Error> {
            var parent = Parent { dummy: 0 }
            var handle = TaskHandle.spawn(parent as var Task)?
            match handle.join() {
                JoinOutcome.Completed(n) -> return Ok(n)
                JoinOutcome.Faulted -> return Ok(4)
            }
        }
        "#,
        |vm| assert_eq!(vm.controllers().len(), 2),
    );
}

#[test]
fn atomic_writes_require_mutable_storage() {
    for call in [
        "store(1)",
        "swap(1)",
        "compare_exchange(0, 1)",
        "fetch_add(1)",
        "fetch_sub(1)",
    ] {
        let src = format!(
            "use std.parallel.AtomicI27\nfunc f(a: AtomicI27) -> i27 {{ a.{call}; return a.load() }}\nfunc main() -> i27 {{ val a = AtomicI27.new(0); return f(a) }}"
        );
        let err = tril::check(&src).unwrap_err().to_string();
        assert!(err.contains("immutable"), "{call}: {err}");
    }
    let rebind_err = tril::check(
        "use std.parallel.AtomicI27\nfunc main() -> i27 { val a = AtomicI27.new(0); a = AtomicI27.new(1); return a.load() }",
    )
    .unwrap_err()
    .to_string();
    assert!(rebind_err.contains("immutable"), "{rebind_err}");
    execute(
        "use std.parallel.AtomicI27\nfunc main() -> i27 { val a = AtomicI27.new(0); a.store(42); return a.load() - 42 }",
        |_| {},
    );
}

#[test]
fn four_controllers_contend_on_shared_atomics() {
    let src = r#"
        use std.parallel.{AtomicI27, JoinOutcome, Scope, Task, controller_id, yield_now}

        struct Shared {
            var ready: AtomicI27
            var count: AtomicI27
            var last: AtomicI27
            var stored: AtomicI27
        }
        struct Worker: Task {
            val shared: var ptr<Shared>
            func run(var self) -> i27 {
                unsafe {
                    (*self.shared).ready.fetch_add(1)
                    var spins: i27 = 0
                    while (*self.shared).ready.load() != 4 {
                        if spins == 1000 { return -1 }
                        spins += 1
                        yield_now()
                    }
                    var i: i27 = 0
                    while i < 16 {
                        (*self.shared).count.fetch_add(3)
                        (*self.shared).count.fetch_sub(1)
                        var old = (*self.shared).count.load()
                        while !(*self.shared).count.compare_exchange(old, old + 5) {
                            old = (*self.shared).count.load()
                        }
                        i += 1
                    }
                    (*self.shared).stored.store(9)
                    return (*self.shared).last.swap(controller_id())
                }
            }
        }
        func main() -> Result<i27, Error> {
            var shared = Shared {
                ready: AtomicI27.new(0), count: AtomicI27.new(0),
                last: AtomicI27.new(0), stored: AtomicI27.new(0)
            }
            val p = unsafe { var_ptr_of(shared) }
            var a = Worker { shared: p }
            var b = Worker { shared: p }
            var c = Worker { shared: p }
            var d = Worker { shared: p }
            var scope = Scope.new()
            scope.spawn(a as var Task)?
            scope.spawn(b as var Task)?
            scope.spawn(c as var Task)?
            scope.spawn(d as var Task)?
            val outcomes = scope.join_all()?
            if outcomes.len() != 4 or shared.count.load() != 448 or shared.stored.load() != 9 {
                return Ok(1)
            }
            var swaps = shared.last.load()
            for outcome in outcomes {
                match outcome {
                    JoinOutcome.Completed(old) -> { swaps += old }
                    JoinOutcome.Faulted -> return Ok(2)
                }
            }
            if swaps != 10 { return Ok(3) }
            shared.count.store(-6)
            if shared.count.compare_exchange(0, 5) or shared.count.load() != -6 { return Ok(4) }
            if shared.count.fetch_add(9) != -6 or shared.count.fetch_sub(4) != 3 { return Ok(5) }
            if shared.count.swap(7) != -1 or shared.count.load() != 7 { return Ok(6) }
            val word = unsafe { var_ptr_of(shared.count) }
            unsafe {
                if !(*word).compare_exchange(7, 12) or (*word).load() != 12 { return Ok(7) }
            }
            return Ok(0)
        }
    "#;
    execute(src, |vm| {
        assert_eq!(vm.controllers().len(), 5);
        assert!(!vm.any_faulted());
    });
}

const REMAP: &str = r#"
    func clean_remap(base: i27, total: i27) -> Result<bool, Error> {
        val remap = sys.syscall(sys.SYS_MEM_MAP, base, total, sys.PERM_RW, 1)
        if remap.status != 0 { return Err(Error { code: remap.status }) }
        val clean = unsafe {
            val first = base as ptr<i27>
            val result = (base + (total - 81)) as ptr<i27>
            val last = (base + (total - 27)) as ptr<i27>
            *first == 0 and *result == 0 and *last == 0
        }
        sys.mem_unmap(base, total)?
        return Ok(remap.r0 == base and clean)
    }
"#;

#[test]
fn faults_are_isolated_and_parent_reclaims_guard_and_stack() {
    let src = r#"
        use std.parallel.{GUARD_TRITS, JoinOutcome, Task, TaskHandle, yield_now}
        use std.sys

        func recurse(n: i27) -> i27 {
            val data: vec<i27, 180> = [n; 180]
            if n == 0 { return data[0] }
            return data[0] + recurse(n - 1)
        }
        struct Worker: Task {
            val kind: i27
            func run(var self) -> i27 {
                if self.kind == 0 { return 42 / self.kind }
                if self.kind == 1 {
                    val data: vec<i27, 1> = [42]
                    return data[self.kind]
                }
                if self.kind == 2 { return recurse(20) }
                yield_now()
                return 42
            }
        }
        func check_join(var handle: TaskHandle, healthy: bool) -> Result<bool, Error> {
            val base = handle.stack_base()
            val total = handle.stack_total_trits()
            val overlap = sys.syscall(sys.SYS_MEM_MAP, base, total, sys.PERM_RW, 1)
            if overlap.status != sys.EACCES { return Ok(false) }
            match handle.join() {
                JoinOutcome.Completed(n) -> { if !healthy or n != 42 { return Ok(false) } }
                JoinOutcome.Faulted -> { if healthy { return Ok(false) } }
            }
            return clean_remap(base, total)
        }
        func main() -> Result<i27, Error> {
            var division = Worker { kind: 0 }
            var bounds = Worker { kind: 1 }
            var overflow = Worker { kind: 2 }
            var healthy = Worker { kind: 3 }
            match TaskHandle.spawn_with_stack(division as var Task, GUARD_TRITS - 1) {
                Ok(_) -> return Ok(1)
                Err(e) -> { if e.code != sys.EINVAL { return Ok(2) } }
            }
            match TaskHandle.spawn_with_stack(division as var Task, -sys.NULL_ADDR) {
                Ok(_) -> return Ok(3)
                Err(e) -> { if e.code != sys.EINVAL { return Ok(4) } }
            }
            var a = TaskHandle.spawn(division as var Task)?
            var b = TaskHandle.spawn(bounds as var Task)?
            var c = TaskHandle.spawn_with_stack(overflow as var Task, GUARD_TRITS)?
            var d = TaskHandle.spawn(healthy as var Task)?
            // Expose the overflow worker's guard base to the VM-side assertion.
            val trace = sys.syscall(sys.SYS_MEM_MAP, 300000000, 27, sys.PERM_W, 1)
            if trace.status != 0 { return Ok(9) }
            val guard_base = c.stack_base()
            unsafe { asm { COPY [300000000], [guard_base], 27 } }
            sys.mem_protect(trace.r0, 27, sys.PERM_R)?
            if !check_join(a, false)? { return Ok(5) }
            if !check_join(b, false)? { return Ok(6) }
            if !check_join(c, false)? { return Ok(7) }
            if !check_join(d, true)? { return Ok(8) }
            return Ok(0)
        }
    "#;
    execute(&format!("{src}\n{REMAP}"), |vm| {
        assert_eq!(vm.controllers().len(), 5);
        for (cid, kind) in [
            (1, FaultKind::DivisionByZero),
            (2, FaultKind::SoftwareTrap),
            (3, FaultKind::AccessViolation),
        ] {
            assert_eq!(vm.controller(cid).unwrap().fault().unwrap().kind, kind);
        }
        let base = i128::from(vm.memory().read_int(300_000_000, Width::W27).unwrap());
        let detail = vm.controller(3).unwrap().fault().unwrap().detail;
        assert!(
            matches!(detail, Some(FaultDetail::Address(addr)) if (base..base + 4096).contains(&addr)),
            "fault address {detail:?} is outside the child guard at {base}"
        );
        assert!(vm.controller(4).unwrap().fault().is_none());
    });
}

#[test]
fn early_try_unwinds_handles_and_scope_before_returning() {
    let src = r#"
        use std.parallel.{AtomicI27, GUARD_TRITS, Scope, Task, TaskHandle, yield_now}
        use std.sys

        struct Worker: Task {
            val done: var ptr<AtomicI27>
            var stack: i27
            func run(var self) -> i27 {
                var fp: i27 = 0
                unsafe { asm { GETFP [fp] } }
                // The worker is called 135T below the 135T root frame.
                self.stack = fp - (GUARD_TRITS * 2 - 270)
                var i: i27 = 0
                while i < 300 { yield_now(); i += 1 }
                unsafe { (*self.done).fetch_add(1) }
                return 42
            }
        }
        func fail() -> Result<unit, Error> { return Err(Error { code: sys.EIO }) }
        func unwind(var a: Worker, var b: Worker, var c: Worker, done: var ptr<AtomicI27>) -> Result<unit, Error> {
            val handle = TaskHandle.spawn_with_stack(a as var Task, GUARD_TRITS)?
            var scope = Scope.with_stack(GUARD_TRITS)?
            scope.spawn(b as var Task)?
            scope.spawn(c as var Task)?
            if unsafe { (*done).load() } != 0 { return Err(Error { code: sys.EINVAL }) }
            fail()?
            return Ok
        }
        func main() -> Result<i27, Error> {
            var done = AtomicI27.new(0)
            val ptr = unsafe { var_ptr_of(done) }
            var a = Worker { done: ptr, stack: 0 }
            var b = Worker { done: ptr, stack: 0 }
            var c = Worker { done: ptr, stack: 0 }
            match unwind(a, b, c, ptr) {
                Ok -> return Ok(1)
                Err(e) -> { if e.code != sys.EIO { return Ok(2) } }
            }
            if done.load() != 3 { return Ok(3) }
            if a.stack == b.stack or a.stack == c.stack or b.stack == c.stack { return Ok(4) }
            if !clean_remap(a.stack, GUARD_TRITS * 2)? { return Ok(5) }
            if !clean_remap(b.stack, GUARD_TRITS * 2)? { return Ok(6) }
            if !clean_remap(c.stack, GUARD_TRITS * 2)? { return Ok(7) }
            return Ok(0)
        }
    "#;
    execute(&format!("{src}\n{REMAP}"), |vm| {
        assert_eq!(vm.controllers().len(), 4);
        assert!(!vm.any_faulted());
    });
}

#[test]
fn live_tasks_reject_access_aliases_and_escapes() {
    let decls = r#"
        use std.parallel.{Task, TaskHandle, Scope}
        struct Worker: Task {
            var n: i27
            func run(var self) -> i27 { self.n += 1; return self.n }
        }
    "#;
    let handle = "val handle = TaskHandle.spawn(w as var Task)?";
    let scope = "var scope = Scope.new(); scope.spawn(w as var Task)?";
    for (name, body, diagnostic) in [
        ("handle writes", format!("{handle}; w.n = 2"), "borrow"),
        ("handle reads", format!("{handle}; val n = w.n"), "borrow"),
        ("scope writes", format!("{scope}; w.n = 2"), "borrow"),
        ("scope reads", format!("{scope}; val n = w.n"), "borrow"),
        ("two handles", format!("{handle}; val second = TaskHandle.spawn(w as var Task)?"), "borrow"),
        ("two scope tasks", format!("{scope}; scope.spawn(w as var Task)?"), "borrow"),
        ("inner worker", "var scope = Scope.new(); if true { var inner = Worker { n: 0 }; scope.spawn(inner as var Task)? }".into(), "escapes"),
    ] {
        let src = format!(
            "{decls}\nfunc main() -> Result<i27, Error> {{ var w = Worker {{ n: 0 }}; {body}; return Ok(0) }}"
        );
        let err = tril::check(&src).unwrap_err().to_string();
        assert!(err.contains(diagnostic), "{name}: {err}");
    }
    for helper in [
        "func leak() -> Result<TaskHandle, Error> { var w = Worker { n: 0 }; return TaskHandle.spawn(w as var Task) }",
        "func leak() -> Result<Scope, Error> { var w = Worker { n: 0 }; var scope = Scope.new(); scope.spawn(w as var Task)?; return Ok(move scope) }",
    ] {
        let src = format!("{decls}\n{helper}\nfunc main() -> i27 {{ return 0 }}");
        let err = tril::check(&src).unwrap_err().to_string();
        assert!(err.contains("escapes"), "{helper}: {err}");
    }
    let late_drop = r#"
        struct OwningWorker: Task {
            val text: string
            func run(var self) -> i27 { return self.text.len() }
        }
        func main() -> Result<i27, Error> {
            var scope = Scope.new()
            var late = OwningWorker { text: "child data" }
            scope.spawn(late as var Task)?
            return Ok(0)
        }
    "#;
    let err = tril::check(&format!("{decls}\n{late_drop}"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("outlive its source's drop"), "{err}");

    let sibling_bad = r#"
        struct OwningWorker: Task {
            val text: string
            func run(var self) -> i27 { return self.text.len() }
        }
        struct BadOrder {
            var scope: Scope
            var worker: OwningWorker
        }
        func main() -> Result<i27, Error> {
            var b = BadOrder {
                scope: Scope.new(),
                worker: OwningWorker { text: "child data" }
            }
            b.scope.spawn(b.worker as var Task)?
            return Ok(0)
        }
    "#;
    let err = tril::check(&format!("{decls}\n{sibling_bad}"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("outlive its source's drop"), "{err}");

    let conditional_join = r#"
        func cond_join(flag: bool) -> Result<i27, Error> {
            var w = Worker { n: 0 }
            var s = Scope.new()
            s.spawn(w as var Task)?
            if flag { s.join_all()?; }
            return Ok(w.n)
        }
        func main() -> i27 { return 0 }
    "#;
    let err = tril::check(&format!("{decls}\n{conditional_join}"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("borrow"), "{err}");
}

#[test]
fn sibling_drop_order_and_scope_join_all_reuse() {
    execute(
        r#"
        use std.parallel.{JoinOutcome, Scope, Task}

        struct OwningWorker: Task {
            val text: string
            var count: i27
            func run(var self) -> i27 {
                self.count += self.text.len()
                return self.count
            }
        }
        struct GoodOrder {
            var worker: OwningWorker
            var scope: Scope
        }
        func main() -> Result<i27, Error> {
            var g = GoodOrder {
                worker: OwningWorker { text: "abc", count: 1 },
                scope: Scope.new()
            }
            g.scope.spawn(g.worker as var Task)?
            val out = g.scope.join_all()?
            if out.len() != 1 or g.worker.count != 4 { return Ok(1) }

            var w = OwningWorker { text: "xy", count: 0 }
            var s = Scope.new()
            s.spawn(w as var Task)?
            val a = s.join_all()?
            if w.count != 2 or a.len() != 1 { return Ok(2) }
            s.spawn(w as var Task)?
            val b = s.join_all()?
            if w.count != 4 or b.len() != 1 { return Ok(3) }
            match b[0] {
                JoinOutcome.Completed(n) -> { if n != 4 { return Ok(4) } }
                JoinOutcome.Faulted -> return Ok(5)
            }
            return Ok(0)
        }
        "#,
        |_| {},
    );
}

#[test]
fn full_tril_cli_vertical_slice() {
    let worker_module = r#"
        use std.parallel.{AtomicI27, Task}

        func score<const N: i27>(row: vec<i27, N>, weights: vec<trit, N>) -> i27 {
            return row.tdot(weights)
        }
        pub struct Worker {
            pub val row: vec<i27, 3>
            pub val total: var ptr<AtomicI27>
        }
        pub extend Worker: Task {
            func run(var self) -> i27 {
                val weights: vec<trit, 3> = [0t+, 0t-, 0t0]
                val n = score(self.row, weights)
                unsafe { (*self.total).fetch_add(n) }
                return n
            }
        }
        pub struct Report {
            pub val total: i27
        }
        pub extend Report: Display {
            func fmt(self) -> string { return "score=".concat(self.total to string) }
        }
    "#;
    let main_module = r#"
        use scores.{Worker, Report}
        use std.env
        use std.fs
        use std.io
        use std.parallel.{AtomicI27, JoinOutcome, Scope, Task}
        use std.sys

        struct ParseError { val code: i27 }
        extend Error: From<ParseError> {
            func from(move e: ParseError) -> Error { return Error { code: e.code } }
        }
        func parse(text: string) -> Result<vec<i27, 3>, ParseError> {
            if text.len() != 4 or text.byte_at(3) != 10 {
                return Err(ParseError { code: sys.EINVAL })
            }
            var row: vec<i27, 3> = [0, 0, 0]
            var i: i27 = 0
            while i < 3 {
                val digit = text.byte_at(i) - 48
                if digit < 0 or digit > 9 { return Err(ParseError { code: sys.EINVAL }) }
                row[i] = digit
                i += 1
            }
            return Ok(row)
        }
        func main() -> Result<i27, Error> {
            val input = env.arg(0)?
            val output = env.arg(1)?
            val text = fs.read_to_string(input)?
            val row = parse(text)?
            var total = AtomicI27.new(0)
            val p = unsafe { var_ptr_of(total) }
            var first = Worker { row: row, total: p }
            var second = Worker { row: [row[2], row[1], row[0]], total: p }
            var scope = Scope.new()
            scope.spawn(first as var Task)?
            scope.spawn(second as var Task)?
            val outcomes = scope.join_all()?
            var sum: i27 = 0
            for outcome in outcomes {
                match outcome {
                    JoinOutcome.Completed(n) -> { sum += n }
                    JoinOutcome.Faulted -> return Err(Error { code: sys.EIO })
                }
            }
            if sum != total.load() { return Err(Error { code: sys.EIO }) }
            val report = Report { total: sum }
            val view = report as Display
            val text_report = view.fmt().concat(" workers=").concat(outcomes.len() to string).concat("\n")
            fs.write_string(output, text_report)?
            io.println(report, " workers=", outcomes.len())?
            return Ok(0)
        }
    "#;
    let tmp = ScratchDir::new();
    let sandbox = tmp.0.join("sandbox");
    fs::create_dir(&sandbox).unwrap();
    let main = tmp.0.join("main.tril");
    let tef = tmp.0.join("main.tef");
    fs::write(&main, main_module).unwrap();
    fs::write(tmp.0.join("scores.tril"), worker_module).unwrap();
    fs::write(sandbox.join("input.txt"), b"317\n").unwrap();
    fs::write(sandbox.join("invalid.txt"), b"31X\n").unwrap();

    let tric = Path::new(env!("CARGO_BIN_EXE_tric"));
    let btvm = btvm_binary(tric, &tmp.0);
    assert_status(
        &Command::new(tric)
            .arg("build")
            .arg(&main)
            .arg("-o")
            .arg(&tef)
            .output()
            .unwrap(),
        0,
    );
    let run = |schedule, input, output| {
        Command::new(&btvm)
            .args(["run", "--schedule", schedule, "--dir"])
            .arg(&sandbox)
            .arg(&tef)
            .args(["--", input, output])
            .output()
            .unwrap()
    };
    for schedule in ["round-robin", "parallel"] {
        let success = run(schedule, "input.txt", "report.txt");
        assert_status(&success, 0);
        assert!(success.stderr.is_empty());
        assert_eq!(success.stdout, b"score=8 workers=2\n");
        assert_eq!(
            fs::read(sandbox.join("report.txt")).unwrap(),
            success.stdout
        );

        let invalid = run(schedule, "invalid.txt", "unused.txt");
        assert_status(&invalid, 1);
        assert_eq!(invalid.stderr, b"Error: EINVAL (-2)\n");
        assert!(invalid.stdout.is_empty());
        assert!(!sandbox.join("unused.txt").exists());
    }
}

fn btvm_binary(tric: &Path, scratch: &Path) -> PathBuf {
    let name = format!("btvm{}", std::env::consts::EXE_SUFFIX);
    let sibling = tric.with_file_name(&name);
    if sibling.is_file() {
        return sibling;
    }

    // A clean `cargo test -p tril` builds tric, but does not build the StdHost CLI.
    let target = scratch.join("target");
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let offline_only = std::env::var("CARGO_NET_OFFLINE").as_deref() == Ok("true");
    build_with_cache_fallback(offline_only, |offline| {
        let mut cargo = Command::new(env!("CARGO"));
        cargo
            .current_dir(&workspace)
            .env("RUSTC_WRAPPER", "")
            .env("CARGO_INCREMENTAL", "0")
            .arg("build");
        if offline {
            cargo.arg("--offline");
        }
        let output = cargo
            .args(["--bin", "btvm", "--target-dir"])
            .arg(&target)
            .output()
            .unwrap();
        if output.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).into_owned())
        }
    })
    .unwrap_or_else(|err| panic!("could not build btvm: {err}"));
    target.join("debug").join(name)
}

fn build_with_cache_fallback(
    offline_only: bool,
    mut build: impl FnMut(bool) -> Result<(), String>,
) -> Result<(), String> {
    let cached = build(true);
    if cached.is_err() && !offline_only {
        return build(false);
    }
    cached
}

#[test]
fn cli_build_retries_only_after_a_cache_miss_when_online_is_permitted() {
    for (offline_only, cache_hit, retry_ok, attempts, success) in [
        (false, true, false, vec![true], true),
        (true, false, true, vec![true], false),
        (false, false, true, vec![true, false], true),
        (false, false, false, vec![true, false], false),
    ] {
        let mut observed = Vec::new();
        let result = build_with_cache_fallback(offline_only, |offline| {
            observed.push(offline);
            if (offline && cache_hit) || (!offline && retry_ok) {
                Ok(())
            } else {
                Err("build failed".into())
            }
        });
        assert_eq!(observed, attempts);
        assert_eq!(result.is_ok(), success);
    }
}

fn assert_status(output: &Output, expected: i32) {
    assert_eq!(
        output.status.code(),
        Some(expected),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new() -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("btvm_p3b4_{}_{}", std::process::id(), stamp));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn task_handle_join_releases_borrow_and_allows_reuse() {
    let decls = r#"
        use std.parallel.{JoinOutcome, Task, TaskHandle}
        struct Worker: Task {
            var count: i27
            func run(var self) -> i27 {
                self.count += 10
                return self.count
            }
        }
    "#;
    for bad in [
        "var w = Worker { count: 1 }; var h = TaskHandle.spawn(w as var Task)?; val x = w.count; return Ok(x)",
        "func cond(flag: bool) -> Result<i27, Error> { var w = Worker { count: 1 }; var h = TaskHandle.spawn(w as var Task)?; if flag { h.join(); }; return Ok(w.count) } func main() -> i27 { return 0 }",
    ] {
        let wrapped = if bad.contains("func cond") {
            format!("{decls}\n{bad}")
        } else {
            format!("{decls}\nfunc main() -> Result<i27, Error> {{ {bad} }}")
        };
        let err = tril::check(&wrapped).unwrap_err().to_string();
        assert!(err.contains("borrow"), "{bad}: {err}");
    }

    let ok_src = format!(
        r#"{decls}
        func main() -> Result<i27, Error> {{
            var w = Worker {{ count: 5 }}
            var h = TaskHandle.spawn(w as var Task)?
            match h.join() {{
                JoinOutcome.Completed(n) -> {{ if n != 15 {{ return Ok(1) }} }}
                JoinOutcome.Faulted -> return Ok(2)
            }}
            if w.count != 15 {{ return Ok(3) }}
            w.count += 1
            var h2 = TaskHandle.spawn(w as var Task)?
            match h2.join() {{
                JoinOutcome.Completed(n) -> {{ if n != 26 {{ return Ok(4) }} }}
                JoinOutcome.Faulted -> return Ok(5)
            }}
            if w.count != 26 {{ return Ok(6) }}
            return Ok(0)
        }}"#
    );
    execute(&ok_src, |vm| {
        assert_eq!(vm.controllers().len(), 3);
        assert!(!vm.any_faulted());
    });
}
