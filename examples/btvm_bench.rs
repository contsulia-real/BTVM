use std::fmt::Write;
use std::time::{Duration, Instant};

use btvm::btf::{self, FloatFormat::Float54};
use btvm::core::{BANK_SIZE, H, Trit, Width, encode_balanced_i64};
use btvm::memory::Memory;
use btvm::tef::TefProgram;
use btvm::vm::{ExecState, ScheduleMode, Vm};
use tasm::assemble_to_bytes;

const DATA: i64 = 1_000_000;
const LEFT: i64 = 734_153;
const RIGHT: i64 = 8_053;
const PARALLEL_RESULTS: i64 = -50_000;
const WORKER_ELEMENTS: i64 = 2_048;
const WORKER_ROUNDS: usize = 16;
const POSITIVE_WEIGHTS: i64 = WORKER_ELEMENTS / 2;
const NEGATIVE_WEIGHTS: i64 = WORKER_ELEMENTS / 3;
const WORD_TRITS: i64 = WORKER_ELEMENTS * 27;
const FLOAT_TRITS: i64 = WORKER_ELEMENTS * 54;
const WORKER_TRITS: i64 = 27 + 2 * WORD_TRITS + 3 * FLOAT_TRITS + WORKER_ELEMENTS;
const BANKS_PER_WORKER: i64 = (WORKER_TRITS + BANK_SIZE - 1) / BANK_SIZE;

fn assemble(source: &str) -> TefProgram {
    let bytes = assemble_to_bytes(source).unwrap();
    TefProgram::from_bytes(&bytes).unwrap()
}

fn timed_run(vm: &mut Vm) -> Duration {
    let start = Instant::now();
    let state = vm.run();
    let elapsed = start.elapsed();
    assert_eq!(state, ExecState::Halted, "{:?}", vm.controllers());
    assert!(!vm.any_faulted(), "{:?}", vm.controllers());
    assert!(
        vm.controllers()
            .iter()
            .all(|c| c.exec_state() == ExecState::Halted)
    );
    elapsed
}

fn millis(elapsed: Duration) -> f64 {
    elapsed.as_secs_f64() * 1_000.0
}

fn measure(
    setup: &str,
    instruction: &str,
    repeats: usize,
    data: &str,
) -> ((Duration, Duration), Vm) {
    let body = format!("{instruction}\n").repeat(repeats);
    let program = assemble(&format!(
        ".entry 0\n.segment code, 0, x\n{setup}\n{body}HALT\n.segment data, {DATA}, rw\n{data}"
    ));
    let [mut rr, mut parallel] =
        [ScheduleMode::RoundRobin, ScheduleMode::BankParallel].map(|mode| {
            let mut vm = Vm::load(&program).unwrap();
            vm.set_schedule_mode(mode);
            for _ in setup.lines() {
                assert_eq!(vm.step(), ExecState::Running, "{:?}", vm.fault());
            }
            vm
        });
    let times = (timed_run(&mut rr), timed_run(&mut parallel));
    if std::thread::available_parallelism().is_ok_and(|n| n.get() > 1) {
        assert_eq!(parallel.single_instruction_parallel_runs(), repeats as u64);
    }
    assert_eq!(rr.single_instruction_parallel_runs(), 0);
    for segment in &program.segments {
        let address = segment.address.into();
        let len = segment.memory_size as usize;
        assert_eq!(
            rr.inspect_memory(address, len).unwrap(),
            parallel.inspect_memory(address, len).unwrap()
        );
    }
    (times, rr)
}

fn check_repeated(vm: &Vm, address: i64, expected: &[Trit], count: usize) {
    let actual = vm
        .inspect_memory(address.into(), expected.len() * count)
        .unwrap();
    for (i, value) in actual.chunks_exact(expected.len()).enumerate() {
        assert_eq!(value, expected, "memory at {address}, element {i}");
    }
}

fn report(
    label: &str,
    count: usize,
    repeats: usize,
    (rr, par): (Duration, Duration),
    units: &[(&str, f64)],
) {
    print!(
        "{label:<9} {count:>8} {repeats:>7} {:>10.3} {:>10.3} {:>8.2}x",
        millis(rr),
        millis(par),
        rr.as_secs_f64() / par.as_secs_f64()
    );
    for &(unit, scale) in units {
        let work = count as f64 * repeats as f64 * scale;
        print!(
            "  {:.3} / {:.3} {unit}",
            work / rr.as_secs_f64(),
            work / par.as_secs_f64()
        );
    }
    println!();
}

fn integer_add_and_tdot() {
    const N: usize = 65_536;
    const REPEATS: usize = 8;
    const WORD_TRITS: usize = N * 27;
    let (elapsed, vm) = measure(
        &format!("FILL.27 [a], {LEFT}, {N}\nFILL.27 [b], {RIGHT}, {N}"),
        &format!("ADD.27 [out], [a], [b], {N}"),
        REPEATS,
        &format!("out: .reserve {WORD_TRITS}\na: .reserve {WORD_TRITS}\nb: .reserve {WORD_TRITS}"),
    );
    check_repeated(
        &vm,
        DATA,
        &encode_balanced_i64(LEFT + RIGHT, 27).unwrap(),
        N,
    );
    report(
        "ADD.27",
        N,
        REPEATS,
        elapsed,
        &[("M elements/s", 1e-6), ("M trits/s", 27e-6)],
    );

    let (positive, negative) = (N / 2, N / 3);
    let (elapsed, vm) = measure(
        &format!(
            "FILL.27 [a], {LEFT}, {N}\nFILL.1 [weights], 1, {positive}\nFILL.1 [weights + {positive}], -1, {negative}"
        ),
        &format!("TDOT.27 [out], [a], [weights], {N}"),
        REPEATS,
        &format!("out: .reserve 27\na: .reserve {WORD_TRITS}\nweights: .reserve {N}"),
    );
    assert_eq!(
        vm.memory().read_int(DATA.into(), Width::W27).unwrap(),
        LEFT * (positive - negative) as i64
    );
    report("TDOT.27", N, REPEATS, elapsed, &[("M MACs/s", 1e-6)]);
}

fn copy_and_lut() {
    const N: usize = 262_144;
    const REPEATS: usize = 8;
    let half = N / 2;
    let (elapsed, vm) = measure(
        &format!("FILL.1 [a], -1, {half}\nFILL.1 [a + {half}], 1, {half}"),
        &format!("COPY [out], [a], {N}"),
        REPEATS,
        &format!("out: .reserve {N}\na: .reserve {N}"),
    );
    check_repeated(&vm, DATA, &[-1], half);
    check_repeated(&vm, DATA + half as i64, &[1], half);
    report("COPY", N, REPEATS, elapsed, &[("M trits/s", 1e-6)]);

    let table = "+-+".repeat(9);
    let table_address = DATA + (4 * N) as i64;
    let (elapsed, vm) = measure(
        &format!("FILL.1 [a], 1, {N}\nFILL.1 [b], -1, {N}\nFILL.1 [c + {half}], 1, {half}"),
        &format!("LUT3 [out], [table], [a], [b], [c], {N}"),
        REPEATS,
        &format!(
            "out: .reserve {N}\na: .reserve {N}\nb: .reserve {N}\nc: .reserve {N}
             .segment lut, {table_address}, r\ntable: .trits \"{table}\""
        ),
    );
    check_repeated(&vm, DATA, &[-1], half);
    check_repeated(&vm, DATA + half as i64, &[1], half);
    report("LUT3", N, REPEATS, elapsed, &[("M trits/s", 1e-6)]);
}

fn floats() {
    const N: usize = 8_192;
    const REPEATS: usize = 8;
    let ft = N * 54;
    let it = N * 27;
    let data =
        format!("out: .reserve {ft}\na: .reserve {ft}\nb: .reserve {ft}\nints: .reserve {it}");
    let setup = format!("FILL.27 [ints], {LEFT}, {N}\nITOF.54 [a], [ints], {N}");
    let binary_setup = format!("{setup}\nFILL.27 [ints], {RIGHT}, {N}\nITOF.54 [b], [ints], {N}");
    let a = btf::itof(LEFT, Float54);
    let b = btf::itof(RIGHT, Float54);
    for (op, prep, rhs, expected) in [
        (
            "FADD.54",
            binary_setup.as_str(),
            ", [b]",
            btf::fadd(a, b, Float54),
        ),
        (
            "FMUL.54",
            binary_setup.as_str(),
            ", [b]",
            btf::fmul(a, b, Float54),
        ),
        ("FSQRT.54", setup.as_str(), "", btf::fsqrt(a, Float54)),
    ] {
        let (elapsed, vm) = measure(prep, &format!("{op} [out], [a]{rhs}, {N}"), REPEATS, &data);
        check_repeated(&vm, DATA, &btf::encode54(expected), N);
        report(op, N, REPEATS, elapsed, &[("K ops/s", 1e-3)]);
    }
}

fn emit_work(source: &mut String, i: usize) {
    let n = WORKER_ELEMENTS;
    writeln!(
        source,
        "FILL.27 [a{i}], {}, {n}
         FILL.27 [b{i}], {RIGHT}, {n}
         ITOF.54 [fa{i}], [a{i}], {n}
         ITOF.54 [fb{i}], [b{i}], {n}
         FILL.1 [weights{i}], 1, {POSITIVE_WEIGHTS}
         FILL.1 [weights{i} + {POSITIVE_WEIGHTS}], -1, {NEGATIVE_WEIGHTS}",
        LEFT + i as i64,
    )
    .unwrap();
    let round = format!(
        "ADD.27 [a{i}], [a{i}], [b{i}], {n}
         FMUL.54 [product{i}], [fa{i}], [fb{i}], {n}
         TDOT.27 [dot{i}], [a{i}], [weights{i}], {n}\n"
    );
    source.push_str(&round.repeat(WORKER_ROUNDS));
}

fn parallel_program(controllers: usize) -> TefProgram {
    // Code and JOIN results have their own Banks. Controller 0 also runs the worker workload.
    let mut source = String::from(".entry -2000000\n.segment code, -2000000, x\n");
    for i in 1..controllers {
        writeln!(source, "SPAWN [cid{i}], worker{i}, [0]").unwrap();
    }
    emit_work(&mut source, 0);
    source.push_str("COPY [total], [dot0], 27\n");
    for i in 1..controllers {
        writeln!(
            source,
            "JOIN [status{i}], [cid{i}]\nADD.27 [total], [total], [dot{i}], 1"
        )
        .unwrap();
    }
    source.push_str("HALT\n");
    for i in 1..controllers {
        writeln!(source, "worker{i}:").unwrap();
        emit_work(&mut source, i);
        source.push_str("HALT\n");
    }

    writeln!(
        source,
        ".segment results, {PARALLEL_RESULTS}, rw\ntotal: .word 0"
    )
    .unwrap();
    for i in 1..controllers {
        writeln!(source, "cid{i}: .word 0\nstatus{i}: .trit -1").unwrap();
    }
    // Align each private block to a Bank boundary and cover the whole block
    // before allocating the next worker, including partial Banks at the end.
    for i in 0..controllers {
        let first_bank = H / BANK_SIZE + i as i64 * BANKS_PER_WORKER;
        let start = first_bank * BANK_SIZE - H;
        let banks = Memory::bank_range(start, WORKER_TRITS);
        assert_eq!(*banks.start(), first_bank);
        assert!(*banks.end() < first_bank + BANKS_PER_WORKER);
        writeln!(
            source,
            ".segment data{i}, {start}, rw
             dot{i}: .reserve 27
             a{i}: .reserve {WORD_TRITS}
             b{i}: .reserve {WORD_TRITS}
             fa{i}: .reserve {FLOAT_TRITS}
             fb{i}: .reserve {FLOAT_TRITS}
             product{i}: .reserve {FLOAT_TRITS}
             weights{i}: .reserve {WORKER_ELEMENTS}"
        )
        .unwrap();
    }
    assemble(&source)
}

#[derive(Default)]
struct ParallelMeasurements {
    rr_time: Duration,
    par_time: Duration,
    batches: u64,
    largest_batch: usize,
}

fn measure_parallel(
    program: &TefProgram,
    controllers: usize,
    rr_first: bool,
    measurements: &mut ParallelMeasurements,
) {
    let mut rr = Vm::load(program).unwrap();
    let mut par = Vm::load(program).unwrap();
    rr.set_schedule_mode(ScheduleMode::RoundRobin);
    par.set_schedule_mode(ScheduleMode::BankParallel);
    // Alternate timing order across samples so neither mode always runs first.
    let (rr_time, par_time) = if rr_first {
        (timed_run(&mut rr), timed_run(&mut par))
    } else {
        let par_time = timed_run(&mut par);
        (timed_run(&mut rr), par_time)
    };
    assert_eq!(rr.controllers().len(), controllers);
    assert_eq!(par.controllers().len(), controllers);
    assert_eq!(rr.parallel_batches_executed(), 0);
    assert!(par.parallel_batches_executed() > 0);
    assert_eq!(par.max_parallel_batch_size(), controllers);
    for segment in &program.segments {
        let start = segment.address.into();
        let len = segment.memory_size as usize;
        assert_eq!(
            rr.inspect_memory(start, len).unwrap(),
            par.inspect_memory(start, len).unwrap(),
            "segment at {start}"
        );
    }
    let expected_total: i64 = (0..controllers)
        .map(|i| {
            (LEFT + i as i64 + WORKER_ROUNDS as i64 * RIGHT) * (POSITIVE_WEIGHTS - NEGATIVE_WEIGHTS)
        })
        .sum();
    assert_eq!(
        rr.memory()
            .read_int(PARALLEL_RESULTS.into(), Width::W27)
            .unwrap(),
        expected_total
    );
    for i in 1..controllers {
        let status = PARALLEL_RESULTS + 27 + (i as i64 - 1) * 28 + 27;
        assert_eq!(rr.memory().read_trit(status.into()).unwrap(), 0);
    }
    measurements.rr_time += rr_time;
    measurements.par_time += par_time;
    measurements.batches += par.parallel_batches_executed();
    measurements.largest_batch = measurements
        .largest_batch
        .max(par.max_parallel_batch_size());
}

fn parallel(start: Instant) {
    let mut cases = [4, 8].map(|count| {
        (
            count,
            parallel_program(count),
            ParallelMeasurements::default(),
        )
    });
    let mut samples = 0;
    // Complete whole samples so both schedules always execute identical workloads.
    loop {
        for (count, program, measurements) in &mut cases {
            measure_parallel(program, *count, samples % 2 == 0, measurements);
        }
        samples += 1;
        if start.elapsed() >= Duration::from_secs(3) {
            break;
        }
    }
    println!(
        "Bank scheduling | {WORKER_ELEMENTS} elements across {BANKS_PER_WORKER} Banks per controller, {WORKER_ROUNDS} rounds of ADD.27 + FMUL.54 + TDOT.27 per sample"
    );
    println!("Totals across {samples} paired samples per controller count");
    println!(
        "{:>11} {:>12} {:>14} {:>8} {:>25} {:>23}",
        "controllers",
        "rr_ms",
        "par_ms",
        "speedup",
        "parallel_batches_executed",
        "max_parallel_batch_size"
    );
    for (controllers, _, measured) in cases {
        println!(
            "{controllers:>11} {:>12.3} {:>14.3} {:>8.3} {:>25} {:>23}",
            millis(measured.rr_time),
            millis(measured.par_time),
            measured.rr_time.as_secs_f64() / measured.par_time.as_secs_f64(),
            measured.batches,
            measured.largest_batch
        );
    }
}

fn scalar_loop() -> (Duration, usize, u64) {
    const ITERS: usize = 200_000;
    let source = format!(
        ".entry 0
         .segment code, 0, rx
         loop:
             ADD.27 [sum], [sum], [n], 1
             SUB.27 [n], [n], [one], 1
             BRCMP.27 [n], [zero], halt, halt, loop
         halt:
             HALT
         .segment data, {DATA}, rw
         sum: .word 0
         n: .word {ITERS}
         one: .word 1
         zero: .word 0"
    );
    let tef_bytes = assemble_to_bytes(&source).unwrap();
    let program = TefProgram::from_bytes(&tef_bytes).unwrap();
    let mut vm = Vm::load(&program).unwrap();
    vm.set_schedule_mode(ScheduleMode::RoundRobin);
    let elapsed = timed_run(&mut vm);
    let expected = (ITERS as i64 * (ITERS as i64 + 1)) / 2;
    assert_eq!(
        vm.memory().read_int(DATA.into(), Width::W27).unwrap(),
        expected
    );
    let instrs = ITERS as u64 * 3 + 1;
    println!(
        "Scalar loop ({ITERS} iters, 3 insns/iter, RoundRobin): {:.3} ms ({:.2} M insns/s)",
        millis(elapsed),
        instrs as f64 / elapsed.as_secs_f64() * 1e-6
    );
    (elapsed, tef_bytes.len(), instrs)
}

fn measure_tril_tef(tef_bytes: &[u8]) -> (Duration, u64, Option<i64>) {
    let program = TefProgram::from_bytes(tef_bytes).unwrap();
    let mut timed_vm = Vm::load(&program).unwrap();
    timed_vm.set_schedule_mode(ScheduleMode::RoundRobin);
    let elapsed = timed_run(&mut timed_vm);

    let mut prof_vm = Vm::load(&program).unwrap();
    prof_vm.set_schedule_mode(ScheduleMode::RoundRobin);
    prof_vm.enable_profiling(true);
    let state = prof_vm.run();
    assert_eq!(state, ExecState::Halted);
    let instrs = prof_vm.profile().unwrap().total_instructions;
    (elapsed, instrs, timed_vm.exit_code())
}

fn tril_vs_tasm(tasm_scalar: (Duration, usize, u64)) {
    println!("Tril vs Hand-written TASM & Stdlib benchmarks");

    // 1. Scalar tight loop comparison
    let tril_scalar_src = r#"
        func main() -> i27 {
            var sum: i27 = 0
            var n: i27 = 200000
            while n > 0 {
                sum += n
                n -= 1
            }
            if sum == 20000100000 { return 0 }
            return 1
        }
    "#;
    let tril_scalar_tef = tril::compile_to_tef_bytes(tril_scalar_src).unwrap();
    let (tril_s_ms, tril_s_insns, tril_s_exit) = measure_tril_tef(&tril_scalar_tef);
    assert_eq!(tril_s_exit, Some(0));
    let (tasm_s_dur, tasm_s_bytes, tasm_s_insns) = tasm_scalar;
    println!(
        "  Scalar loop (200k): TASM {:.3} ms ({tasm_s_insns} insns, {tasm_s_bytes} B TEF) vs Tril {:.3} ms ({tril_s_insns} insns, {} B TEF, {:.2}x time)",
        millis(tasm_s_dur),
        millis(tril_s_ms),
        tril_scalar_tef.len(),
        millis(tril_s_ms) / millis(tasm_s_dur),
    );

    // 2. Vector ADD + TDOT reduction comparison (N=2048, 16 rounds)
    const VN: usize = 2048;
    const VROUNDS: usize = 16;
    const VTRITS: usize = VN * 27;
    let tasm_vec_src = format!(
        ".entry 0
         .segment code, 0, rx
         FILL.27 [a], {LEFT}, {VN}
         FILL.27 [b], {RIGHT}, {VN}
         FILL.1 [w], 1, {VN}
         loop:
             ADD.27 [a], [a], [b], {VN}
             TDOT.27 [dot], [a], [w], {VN}
             ADD.27 [acc], [acc], [dot], 1
             SUB.27 [rem], [rem], [one], 1
             BRCMP.27 [rem], [zero], halt, halt, loop
         halt:
             HALT
         .segment data, {DATA}, rw
         acc: .word 0
         dot: .word 0
         rem: .word {VROUNDS}
         one: .word 1
         zero: .word 0
         a: .reserve {VTRITS}
         b: .reserve {VTRITS}
         w: .reserve {VN}"
    );
    let tasm_vec_bytes = assemble_to_bytes(&tasm_vec_src).unwrap();
    let tasm_vec_prog = TefProgram::from_bytes(&tasm_vec_bytes).unwrap();
    let [mut tasm_rr, mut tasm_par] =
        [ScheduleMode::RoundRobin, ScheduleMode::BankParallel].map(|mode| {
            let mut vm = Vm::load(&tasm_vec_prog).unwrap();
            vm.set_schedule_mode(mode);
            vm
        });
    let tasm_v_rr = timed_run(&mut tasm_rr);
    let tasm_v_par = timed_run(&mut tasm_par);

    let expected_acc: i64 = (1..=VROUNDS as i64)
        .map(|r| (LEFT + r * RIGHT) * VN as i64)
        .sum();
    assert_eq!(
        tasm_rr.memory().read_int(DATA.into(), Width::W27).unwrap(),
        expected_acc
    );
    assert_eq!(
        tasm_par.memory().read_int(DATA.into(), Width::W27).unwrap(),
        expected_acc
    );

    let tril_vec_src = format!(
        "func main() -> i27 {{
            var a: vec<i27, {VN}> = [{LEFT}; {VN}]
            val b: vec<i27, {VN}> = [{RIGHT}; {VN}]
            val w: vec<trit, {VN}> = [0t+; {VN}]
            var acc: i27 = 0
            var r: i27 = 0
            while r < {VROUNDS} {{
                a = a + b
                acc += a tdot w
                r += 1
            }}
            if acc == {expected_acc} {{ return 0 }}
            return 1
        }}"
    );
    let tril_vec_bytes = tril::compile_to_tef_bytes(&tril_vec_src).unwrap();
    let tril_vec_prog = TefProgram::from_bytes(&tril_vec_bytes).unwrap();
    let [mut tril_rr, mut tril_par] =
        [ScheduleMode::RoundRobin, ScheduleMode::BankParallel].map(|mode| {
            let mut vm = Vm::load(&tril_vec_prog).unwrap();
            vm.set_schedule_mode(mode);
            vm
        });
    let tril_v_rr = timed_run(&mut tril_rr);
    let tril_v_par = timed_run(&mut tril_par);
    assert_eq!(tril_rr.exit_code(), Some(0));
    assert_eq!(tril_par.exit_code(), Some(0));
    println!(
        "  Vector ({VN} elems x {VROUNDS} rounds ADD+TDOT): TASM RR/Par {:.3}/{:.3} ms ({} B TEF) vs Tril RR/Par {:.3}/{:.3} ms ({} B TEF)",
        millis(tasm_v_rr),
        millis(tasm_v_par),
        tasm_vec_bytes.len(),
        millis(tril_v_rr),
        millis(tril_v_par),
        tril_vec_bytes.len(),
    );

    // 3. Tril std.algo heapsort + binary search workload (512 integers)
    let tril_algo_src = r#"
        use std.algo

        func main() -> Result<i27, Error> {
            var xs: list<i27> = list<i27>.with_capacity(512)?
            var seed: i27 = 13579
            var i: i27 = 0
            while i < 512 {
                seed = (seed * 110351 + 12345) % 999983
                xs.try_push(seed - 500000)?
                i += 1
            }
            algo.sort(xs)
            if !algo.is_sorted(xs) { return Ok(1) }
            val mn = algo.min(xs).unwrap_or(0)
            val mx = algo.max(xs).unwrap_or(0)
            if algo.binary_search(xs, mn).is_none { return Ok(2) }
            if algo.binary_search(xs, mx).is_none { return Ok(3) }
            return Ok(0)
        }
    "#;
    let tril_algo_bytes = tril::compile_to_tef_bytes(tril_algo_src).unwrap();
    let (algo_ms, algo_insns, algo_exit) = measure_tril_tef(&tril_algo_bytes);
    assert_eq!(algo_exit, Some(0));
    println!(
        "  Tril std.algo (512 i27 sort + verify + bsearch): {:.3} ms ({algo_insns} insns, {:.2} M insns/s, {} B pruned TEF)",
        millis(algo_ms),
        algo_insns as f64 / algo_ms.as_secs_f64() * 1e-6,
        tril_algo_bytes.len(),
    );
}

fn tril_compile_and_stdlib_bench() {
    let stdlib_src = r#"
        use std.algo
        use std.collections.Map
        use std.json

        func main() -> Result<i27, Error> {
            var m = Map<string, i27>.new()
            var xs: list<i27> = list<i27>.with_capacity(64)?
            var seed: i27 = 4242
            var i: i27 = 0
            while i < 64 {
                seed = (seed * 110351 + 12345) % 999983
                xs.try_push(seed)?
                val _ins = m.insert("k_${i}", seed)?
                i += 1
            }
            algo.sort(xs)
            val raw = "{\"items\":[10,20,30,40,50],\"meta\":{\"ok\":true,\"scale\":1.5}}"
            var sum_ok: i27 = 0
            var r: i27 = 0
            while r < 8 {
                val parsed = json.parse(raw)?
                val s = parsed.stringify()?
                val reparsed = json.parse(s)?
                if reparsed.get("meta").unwrap_or(json.JsonValue.Null).get("ok").unwrap_or(json.JsonValue.Null).as_bool().unwrap_or(false) {
                    sum_ok += 1
                }
                r += 1
            }
            if sum_ok == 8 && m.len() == 64 && xs[0] <= xs[63] {
                return Ok(0)
            }
            return Ok(1)
        }
    "#;

    let t_check = Instant::now();
    let typed = tril::check(stdlib_src).unwrap();
    let check_dur = t_check.elapsed();

    let t_lower = Instant::now();
    let mut mir = tril::lower::lower_program(&typed);
    let lower_dur = t_lower.elapsed();

    let t_opt = Instant::now();
    tril::opt::optimize_program(&mut mir);
    let opt_dur = t_opt.elapsed();

    let t_cg = Instant::now();
    let tasm_src = tril::codegen::emit_tasm(&mir);
    let tef_bytes = assemble_to_bytes(&tasm_src).unwrap();
    let cg_dur = t_cg.elapsed();

    let total_compile = check_dur + lower_dur + opt_dur + cg_dur;
    println!(
        "  Tril compile (Map+algo+json): {:.3} ms (check {:.3}, lower {:.3}, opt {:.3}, codegen+asm {:.3}; {} B TEF)",
        millis(total_compile),
        millis(check_dur),
        millis(lower_dur),
        millis(opt_dur),
        millis(cg_dur),
        tef_bytes.len(),
    );

    let (rt_dur, rt_insns, rt_exit) = measure_tril_tef(&tef_bytes);
    assert_eq!(rt_exit, Some(0));
    println!(
        "  Tril std.collections+json runtime: {:.3} ms ({rt_insns} insns, {:.2} M insns/s)",
        millis(rt_dur),
        rt_insns as f64 / rt_dur.as_secs_f64() * 1e-6,
    );

    let math_src = r#"
        use std.math

        func main() -> i27 {
            var acc: f54 = 0.0
            var i: i27 = 1
            while i <= 256 {
                val x = (i as f54) * 0.01
                acc += math.sin_f54(x) + math.exp_f54(x * 0.25)
                i += 1
            }
            if acc > 0.0 { return 0 }
            return 1
        }
    "#;
    let math_tef = tril::compile_to_tef_bytes(math_src).unwrap();
    let (math_dur, math_insns, math_exit) = measure_tril_tef(&math_tef);
    assert_eq!(math_exit, Some(0));
    println!(
        "  Tril std.math BTF (256x sin+exp): {:.3} ms ({math_insns} insns, {:.2} M insns/s)",
        millis(math_dur),
        math_insns as f64 / math_dur.as_secs_f64() * 1e-6,
    );
}

fn gpu_offload_bench(gpu_active: bool) {
    if !gpu_active {
        println!("GPU offload bench skipped (no compatible GPU adapter available)");
        return;
    }
    use btvm::backend::{BackendConfig, BackendPolicy};

    const N: usize = 262_144;
    const WORD_TRITS: usize = N * 27;

    let mul_prog = assemble(&format!(
        ".entry 0\n.segment code, 0, rx\n{}    HALT\n.segment data, {DATA}, rw\n\
         a: .reserve {WORD_TRITS}\nb: .reserve {WORD_TRITS}\nout: .reserve {WORD_TRITS}\n",
        "    MUL.27 [out], [a], [b], 262144\n".repeat(4),
    ));
    let init_mul = |vm: &mut Vm| {
        let mem = vm.memory_mut();
        for i in 0..N as i64 {
            let va = (i.wrapping_mul(1_000_003) % (2 * H + 1)) - H;
            let vb = -((i.wrapping_mul(777_777) % H) + 1);
            mem.write_int((DATA + i * 27).into(), Width::W27, va)
                .unwrap();
            mem.write_int((DATA + WORD_TRITS as i64 + i * 27).into(), Width::W27, vb)
                .unwrap();
        }
    };
    let mut cpu_vm = Vm::load(&mul_prog).unwrap();
    cpu_vm.set_backend_config(BackendConfig::from_policy(BackendPolicy::Simd));
    init_mul(&mut cpu_vm);
    let cpu_dur = timed_run(&mut cpu_vm);

    let mut gpu_vm = Vm::load(&mul_prog).unwrap();
    gpu_vm.set_backend_config(BackendConfig::auto());
    init_mul(&mut gpu_vm);
    let gpu_dur = timed_run(&mut gpu_vm);

    assert_eq!(
        cpu_vm.inspect_memory(DATA.into(), 3 * WORD_TRITS).unwrap(),
        gpu_vm.inspect_memory(DATA.into(), 3 * WORD_TRITS).unwrap(),
    );

    // Cross-check all GPU kernels end-to-end under BackendPolicy::Gpu.
    let all_src = format!(
        ".entry 0\n.segment code, 0, rx\n\
         ADD.27 [out_add], [a], [b], {N}\nMUL.27 [out_mul], [a], [b], {N}\n\
         TDOT.27 [out_tdot], [a], [w], {N}\nDOT.27 [out_dot], [a], [b], {N}\n\
         LUT3 [out_lut], [tbl], [la], [lb], [lc], {N}\nHALT\n\
         .segment data, {DATA}, rw\n\
         a: .reserve {WORD_TRITS}\nb: .reserve {WORD_TRITS}\n\
         out_add: .reserve {WORD_TRITS}\nout_mul: .reserve {WORD_TRITS}\n\
         out_tdot: .reserve 27\nout_dot: .reserve 27\n\
         w: .reserve {N}\nla: .reserve {N}\nlb: .reserve {N}\nlc: .reserve {N}\n\
         out_lut: .reserve {N}\ntbl: .reserve 27\n"
    );
    let all_prog = assemble(&all_src);
    let init_all = |vm: &mut Vm| {
        init_mul(vm);
        let mem = vm.memory_mut();
        let w_trits: Vec<Trit> = (0..N).map(|i| ((i * 7 + 1) % 3) as Trit - 1).collect();
        let lut: [Trit; 27] = std::array::from_fn(|i| ((i * 5 + 2) % 3) as Trit - 1);
        let base = DATA + 4 * WORD_TRITS as i64 + 54;
        for k in 0..4i64 {
            mem.write_trits((base + k * N as i64).into(), &w_trits)
                .unwrap();
        }
        mem.write_trits((base + 5 * N as i64).into(), &lut).unwrap();
    };
    let mut ref_all = Vm::load(&all_prog).unwrap();
    ref_all.set_backend_config(BackendConfig::from_policy(BackendPolicy::Simd));
    init_all(&mut ref_all);
    let _ = timed_run(&mut ref_all);

    let mut gpu_all = Vm::load(&all_prog).unwrap();
    gpu_all.set_backend_config(BackendConfig::from_policy(BackendPolicy::Gpu));
    init_all(&mut gpu_all);
    let _ = timed_run(&mut gpu_all);

    assert_eq!(
        ref_all
            .inspect_memory(DATA.into(), 4 * WORD_TRITS + 54 + 5 * N)
            .unwrap(),
        gpu_all
            .inspect_memory(DATA.into(), 4 * WORD_TRITS + 54 + 5 * N)
            .unwrap(),
    );
    println!(
        "GPU offload (MUL.27 {N} elems x 4, verified all 5 GPU ops): CPU {:.3} ms vs GPU {:.3} ms ({:.2}x speedup)",
        millis(cpu_dur),
        millis(gpu_dur),
        cpu_dur.as_secs_f64() / gpu_dur.as_secs_f64(),
    );

    // Chained multi-op GPU-resident pipeline (262,144 elems x 4 rounds of ADD.27 + MUL.27 + TDOT.27).
    let chain_body = "    ADD.27 [out], [a], [b], 262144\n    MUL.27 [out], [out], [b], 262144\n    TDOT.27 [out_tdot], [out], [w], 262144\n".repeat(4);
    let chain_prog = assemble(&format!(
        ".entry 0\n.segment code, 0, rx\n{chain_body}    HALT\n.segment data, {DATA}, rw\n\
         a: .reserve {WORD_TRITS}\nb: .reserve {WORD_TRITS}\nout: .reserve {WORD_TRITS}\n\
         out_tdot: .reserve 27\nw: .reserve {N}\n"
    ));
    let init_chain = |vm: &mut Vm| {
        init_mul(vm);
        let w_trits: Vec<Trit> = (0..N).map(|i| ((i * 7 + 1) % 3) as Trit - 1).collect();
        vm.memory_mut()
            .write_trits((DATA + 3 * WORD_TRITS as i64 + 27).into(), &w_trits)
            .unwrap();
    };
    let mut cpu_chain = Vm::load(&chain_prog).unwrap();
    cpu_chain.set_backend_config(BackendConfig::from_policy(BackendPolicy::Simd));
    init_chain(&mut cpu_chain);
    let cpu_chain_dur = timed_run(&mut cpu_chain);

    let mut gpu_chain = Vm::load(&chain_prog).unwrap();
    gpu_chain.set_backend_config(BackendConfig::auto());
    init_chain(&mut gpu_chain);
    let gpu_chain_dur = timed_run(&mut gpu_chain);

    assert_eq!(
        cpu_chain
            .inspect_memory(DATA.into(), 3 * WORD_TRITS + 27)
            .unwrap(),
        gpu_chain
            .inspect_memory(DATA.into(), 3 * WORD_TRITS + 27)
            .unwrap(),
    );
    println!(
        "GPU resident chain (4x [ADD.27+MUL.27+TDOT.27] {N} elems): CPU {:.3} ms vs GPU {:.3} ms ({:.2}x speedup)",
        millis(cpu_chain_dur),
        millis(gpu_chain_dur),
        cpu_chain_dur.as_secs_f64() / gpu_chain_dur.as_secs_f64(),
    );

    // GPU BTF Float54 offload benchmark (65,536 elems x 2 rounds of FADD.54 + FMUL.54 + FSQRT.54).
    const FN: usize = 65_536;
    const FTRITS: usize = FN * 54;
    let f_body = format!(
        "    FADD.54 [fout], [fa], [fb], {FN}\n    FMUL.54 [fout], [fout], [fb], {FN}\n    FSQRT.54 [fout], [fout], {FN}\n"
    )
    .repeat(2);
    let f_prog = assemble(&format!(
        ".entry 0\n.segment code, 0, rx\n{f_body}    HALT\n.segment data, {DATA}, rw\n\
         fa: .reserve {FTRITS}\nfb: .reserve {FTRITS}\nfout: .reserve {FTRITS}\n"
    ));
    let init_float = |vm: &mut Vm| {
        let mem = vm.memory_mut();
        let mut buf = [0 as Trit; 54];
        for i in 0..FN as i64 {
            let va = btf::fdiv(
                btf::itof((i % 10_000) + 100, Float54),
                btf::itof(17, Float54),
                Float54,
            );
            let vb = btf::fdiv(
                btf::itof((i % 97) + 3, Float54),
                btf::itof(5, Float54),
                Float54,
            );
            Float54.encode_into(va, &mut buf);
            mem.write_trits((DATA + i * 54).into(), &buf).unwrap();
            Float54.encode_into(vb, &mut buf);
            mem.write_trits((DATA + FTRITS as i64 + i * 54).into(), &buf)
                .unwrap();
        }
    };
    let mut cpu_float = Vm::load(&f_prog).unwrap();
    cpu_float.set_backend_config(BackendConfig::from_policy(BackendPolicy::Simd));
    init_float(&mut cpu_float);
    let cpu_float_dur = timed_run(&mut cpu_float);

    let mut gpu_float = Vm::load(&f_prog).unwrap();
    gpu_float.set_backend_config(BackendConfig::from_policy(BackendPolicy::Gpu));
    init_float(&mut gpu_float);
    let gpu_float_dur = timed_run(&mut gpu_float);

    assert_eq!(
        cpu_float.inspect_memory(DATA.into(), 3 * FTRITS).unwrap(),
        gpu_float.inspect_memory(DATA.into(), 3 * FTRITS).unwrap(),
    );
    println!(
        "GPU BTF Float54 offload (2x [FADD+FMUL+FSQRT] {FN} elems): CPU {:.3} ms vs GPU {:.3} ms ({:.2}x speedup)",
        millis(cpu_float_dur),
        millis(gpu_float_dur),
        cpu_float_dur.as_secs_f64() / gpu_float_dur.as_secs_f64(),
    );
}

fn main() {
    let start = Instant::now();
    let threads = std::thread::available_parallelism().map_or(1, |count| count.get());
    let caps = btvm::backend::resolve_caps(btvm::backend::BackendConfig::auto());
    println!(
        "BTVM benchmark | logical CPUs available: {threads} | SIMD: {} (active: {}) | JIT: {} (active: {}) | GPU: {} (active: {})",
        caps.simd_isa,
        caps.simd_active,
        caps.jit_arch,
        caps.jit_active,
        caps.gpu_backend,
        caps.gpu_active,
    );
    let scalar_stats = scalar_loop();
    println!("Single controller | execution time excludes loading, setup and result checks");
    println!(
        "{:<9} {:>8} {:>7} {:>10} {:>10}  speedup   throughput (RR / parallel)",
        "operation", "size", "repeats", "rr_ms", "par_ms"
    );
    integer_add_and_tdot();
    copy_and_lut();
    floats();
    parallel(start);
    gpu_offload_bench(caps.gpu_active);
    tril_vs_tasm(scalar_stats);
    tril_compile_and_stdlib_bench();
    println!(
        "Wall time including assembly, loading and verification: {:.3} s",
        start.elapsed().as_secs_f64()
    );
}
