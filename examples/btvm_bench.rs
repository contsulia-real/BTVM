use std::fmt::Write;
use std::time::{Duration, Instant};

use btvm::assembler::assemble_to_bytes;
use btvm::btf::{self, FloatFormat::Float54};
use btvm::core::{encode_balanced_i64, Trit, Width, BANK_SIZE, H};
use btvm::memory::Memory;
use btvm::tef::TefProgram;
use btvm::vm::{ExecState, ScheduleMode, Vm};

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
    assert!(vm
        .controllers()
        .iter()
        .all(|c| c.exec_state() == ExecState::Halted));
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
    println!("Bank scheduling | {WORKER_ELEMENTS} elements across {BANKS_PER_WORKER} Banks per controller, {WORKER_ROUNDS} rounds of ADD.27 + FMUL.54 + TDOT.27 per sample");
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

fn scalar_loop() {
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
    let program = assemble(&source);
    let mut vm = Vm::load(&program).unwrap();
    vm.set_schedule_mode(ScheduleMode::RoundRobin);
    let elapsed = timed_run(&mut vm);
    let expected = (ITERS as i64 * (ITERS as i64 + 1)) / 2;
    assert_eq!(
        vm.memory().read_int(DATA.into(), Width::W27).unwrap(),
        expected
    );
    let instrs = ITERS as f64 * 3.0 + 1.0;
    println!(
        "Scalar loop ({ITERS} iters, 3 insns/iter, RoundRobin): {:.3} ms ({:.2} M insns/s)",
        millis(elapsed),
        instrs / elapsed.as_secs_f64() * 1e-6
    );
}

fn main() {
    let start = Instant::now();
    let threads = std::thread::available_parallelism().map_or(1, |count| count.get());
    println!("BTVM benchmark | logical CPUs available: {threads}");
    scalar_loop();
    println!("Single controller | execution time excludes loading, setup and result checks");
    println!(
        "{:<9} {:>8} {:>7} {:>10} {:>10}  speedup   throughput (RR / parallel)",
        "operation", "size", "repeats", "rr_ms", "par_ms"
    );
    integer_add_and_tdot();
    copy_and_lut();
    floats();
    parallel(start);
    println!(
        "Wall time including assembly, loading and verification: {:.3} s",
        start.elapsed().as_secs_f64()
    );
}
