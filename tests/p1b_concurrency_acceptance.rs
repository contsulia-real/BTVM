use std::fmt::Write;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

use btvm::core::{BANK_SIZE, H, Trit, decode_balanced_i64, encode_balanced_i64};
use btvm::tef::TefProgram;
use btvm::vm::{ExecState, Fault, FaultDetail, FaultKind, ScheduleMode, Vm};
use tasm::{assemble, assemble_to_bytes, disassemble_bytes};

const MODES: [ScheduleMode; 2] = [ScheduleMode::RoundRobin, ScheduleMode::BankParallel];

fn round_trip(source: &str) -> (TefProgram, String) {
    let bytes = assemble_to_bytes(source).unwrap_or_else(|error| panic!("{error}\n{source}"));
    let disassembly = disassemble_bytes(&bytes).unwrap();
    assert_eq!(assemble_to_bytes(&disassembly).unwrap(), bytes);
    (TefProgram::from_bytes(&bytes).unwrap(), disassembly)
}

fn run(program: &TefProgram, mode: ScheduleMode, expected: ExecState) -> Vm {
    let mut vm = Vm::load(program).unwrap();
    assert_eq!(vm.schedule_mode(), ScheduleMode::RoundRobin);
    vm.set_schedule_mode(mode);
    assert_eq!(vm.schedule_mode(), mode);
    assert_eq!(vm.run(), expected, "{:?}", vm.controllers());
    assert!(vm.controllers().iter().all(|controller| {
        controller.exec_state() != ExecState::Running && !controller.is_waiting()
    }));
    vm
}

fn clean(vm: &Vm, count: usize) {
    assert_eq!(vm.controllers().len(), count);
    assert!(!vm.any_faulted(), "{:?}", vm.controllers());
    for (id, controller) in vm.controllers().iter().enumerate() {
        assert_eq!(controller.id(), id as i64);
        assert_eq!(controller.exec_state(), ExecState::Halted);
        assert_eq!(controller.fault(), None);
    }
}

fn words(vm: &Vm, address: i64, expected: &[i64]) {
    let trits = vm
        .inspect_memory(address.into(), 27 * expected.len())
        .unwrap();
    let actual: Vec<_> = trits
        .as_chunks::<27>()
        .0
        .iter()
        .map(|word| decode_balanced_i64(word).unwrap())
        .collect();
    assert_eq!(actual, expected, "at {address}");
}

fn trits(vm: &Vm, address: i64, expected: &[Trit]) {
    assert_eq!(
        vm.inspect_memory(address.into(), expected.len()).unwrap(),
        expected,
        "at {address}"
    );
}

fn expect_fault(source: &str, kind: FaultKind, detail: Option<FaultDetail>) {
    let (program, _) = round_trip(source);
    for mode in MODES {
        let vm = run(&program, mode, ExecState::Faulted);
        assert_eq!(vm.controllers().len(), 1);
        assert_eq!(vm.pc(), program.entry);
        assert_eq!(
            vm.fault(),
            Some(&Fault {
                kind,
                pc: program.entry,
                detail
            })
        );
        for segment in &program.segments {
            let mut initial = segment.data.clone();
            initial.resize(segment.memory_size as usize, 0);
            trits(&vm, segment.address, &initial);
        }
    }
}

#[test]
fn all_six_instructions_and_scalar_snapshots() {
    let (program, disassembly) = round_trip(
        ".entry 1000
        .segment main, 1000, x
        CID [parent_id]
        CAS [old], [status], [cell], [cell], [old]
        CAS [miss], [status+1], [cell], [old], [replacement]
        XCHG [swap], [cell], [swap]
        SPAWN [child_id], [abs27(child_ptr)], [0]
        JOIN [status+2], [child_id]
        HALT
        .segment child, 20000, x
        worker: YIELD
        CID [actual_id]
        HALT
        .segment data, 40000, rw
        parent_id: .word -5
        old: .word 12
        cell: .word 7
        replacement: .word 15
        miss: .word -5
        swap: .word -9
        child_ptr: .word worker
        child_id: .word -5
        actual_id: .word -5
        status: .trits \"000+\"
        ",
    );
    for line in [
        "CID [abs27(40000)]",
        "SPAWN [abs27(40189)], [abs27(40162)], [abs9(0)]",
        "\nYIELD\n",
    ] {
        assert!(disassembly.contains(line), "{disassembly}");
    }
    for mode in MODES {
        let vm = run(&program, mode, ExecState::Halted);
        clean(&vm, 2);
        words(&vm, 40000, &[0, 7, -9, 15, 12, 12, 20000, 1, 1]);
        trits(&vm, 40243, &[1, -1, 0, 1]);
        assert!(vm.controller(-1).is_none());
        assert!(vm.controller(2).is_none());
    }
}

#[test]
fn atomic_and_spawn_fault_precedence() {
    for (instruction, address, permissions) in [
        ("CAS [0], [27], [100], [28], [55]", 100, "r"),
        ("CAS [0], [27], [100], [28], [55]", 100, "w"),
        ("XCHG [0], [100], [55]", 100, "r"),
    ] {
        let source = format!(
            ".entry 1000\n.segment code, 1000, x\n{instruction}\n
            .segment data, 0, rw\n.reserve 82\n
            .segment cell, {address}, {permissions}\n.word 9\n",
        );
        expect_fault(
            &source,
            FaultKind::AccessViolation,
            Some(FaultDetail::Address(address)),
        );
    }
    for instruction in [
        "CAS [0], [26], [54], [81], [108]",
        "CAS [0], [27], [26], [81], [108]",
        "CAS [0], [27], [27], [81], [108]",
        "XCHG [0], [26], [81]",
    ] {
        let source = format!(
            ".entry 1000\n.segment code, 1000, x\n{instruction}\n
            .segment data, 0, rw\n.reserve 135\n",
        );
        expect_fault(&source, FaultKind::IllegalOperand, None);
    }

    for (instruction, entry, kind, address) in [
        (
            "SPAWN [[abs9(150)]], [abs9(50)], [0]",
            H - 41,
            FaultKind::UnmappedMemory,
            50,
        ),
        (
            "SPAWN [[abs9(150)]], abs9(100), [0]",
            H - 41,
            FaultKind::AddressOverflow,
            i128::from(H) + 1,
        ),
        (
            "SPAWN [[abs9(150)]], abs9(100), [0]",
            1000,
            FaultKind::UnmappedMemory,
            150,
        ),
        (
            "SPAWN [abs9(0)], abs9(100), [0]",
            1000,
            FaultKind::AccessViolation,
            0,
        ),
    ] {
        let source = format!(
            ".entry {entry}\n.segment code, {entry}, x\n{instruction}\n
            .segment data, 0, r\n.word -5\n",
        );
        expect_fault(&source, kind, Some(FaultDetail::Address(address)));
    }

    let (program, _) = round_trip(
        ".entry 1000
        .segment main, 1000, x
        SPAWN [0], 100, [0]
        JOIN [27], [0]
        HALT
        .segment data, 0, rw
        .word -5
        .trit 1
        .segment target, 100, r
        .reserve 6
        ",
    );
    for mode in MODES {
        let vm = run(&program, mode, ExecState::Halted);
        words(&vm, 0, &[1]);
        trits(&vm, 27, &[-1]);
        assert_eq!(
            vm.controller(1).unwrap().fault(),
            Some(&Fault {
                kind: FaultKind::AccessViolation,
                pc: 100,
                detail: Some(FaultDetail::Address(100))
            }),
        );
    }
}

#[test]
fn p1b_headers_and_tasm_descriptors_round_trip() {
    for (mnemonic, operands) in [
        ("CAS", "[0], [27], [54], [81], [108]"),
        ("XCHG", "[0], [27], [54]"),
        ("SPAWN", "[0], [rel9(9)], [0]"),
        ("JOIN", "[0], [27]"),
        ("CID", "[0]"),
        ("YIELD", ""),
    ] {
        for width in [1, 3, 9, 27] {
            assert!(
                assemble(&format!(
                    ".entry 0\n.segment code, 0, x\n{mnemonic}.{width} {operands}"
                ))
                .is_err()
            );
        }
    }
    let source = ".entry 0\n.segment code, 0, x\n";
    assert!(assemble(&format!("{source}SPAWN [0], next, [0]")).is_err());
    for target in [
        "start",
        "abs9(9)",
        "abs27(9)",
        "PC",
        "PC+7",
        "PC-7",
        "rel(start)",
        "rel9(-2)",
        "rel27(-2)",
        "[start]",
        "[abs9(9)]",
        "[abs27(9)]",
        "[PC+7]",
        "[rel(start)]",
        "[rel9(-2)]",
        "[rel27(-2)]",
    ] {
        round_trip(&format!(
            "{source}start: SPAWN [[rel27(200)]], {target}, [0]\nHALT"
        ));
    }
    for (mode, subop) in (-4..=4)
        .filter(|&mode| mode != 0)
        .map(|mode| (mode, 5))
        .chain((-13..=-1).chain(8..=13).map(|subop| (0, subop)))
    {
        let mut header = encode_balanced_i64(39, 4).unwrap();
        header.extend(encode_balanced_i64(mode, 2).unwrap());
        header.extend(encode_balanced_i64(subop, 3).unwrap());
        let sequence: String = header
            .iter()
            .map(|&t| ['-', '0', '+'][(t + 1) as usize])
            .collect();
        let raw = format!(".trits \"{sequence}\"");
        let bad = format!("{source}{raw}\nYIELD\nHALT\n");
        let (_, disassembly) = round_trip(&bad);
        assert!(
            disassembly.contains(&format!("{raw}\nYIELD\nHALT\n")),
            "{disassembly}"
        );
        expect_fault(&bad, FaultKind::IllegalInstruction, None);
    }
}

#[test]
fn independent_integer_and_btf_vectors_use_multiple_banks() {
    const WORKERS: i64 = 5;
    const ELEMENTS: i64 = 32;
    let mut source = String::from(".entry 0\n.segment main, 0, x\n");
    for i in 1..=WORKERS {
        writeln!(source, "SPAWN [cid{i}], work{i}, [0]").unwrap();
    }
    for i in 1..=WORKERS {
        writeln!(
            source,
            "JOIN [joined{i}], [cid{i}]\nADD.27 [total], [total], [sum{i}], 1"
        )
        .unwrap();
    }
    source.push_str("HALT\n.segment results, 2000, rw\ntotal: .word 0\n");
    for i in 1..=WORKERS {
        writeln!(source, "cid{i}: .word 0\njoined{i}: .trit 1").unwrap();
    }

    for i in 1..=WORKERS {
        let code = i * BANK_SIZE;
        let data = code + 1000;
        let vector_trits = ELEMENTS * 27;
        writeln!(
            source,
            ".segment code{i}, {code}, x
            work{i}: FILL.27 [a{i}], {i}, {ELEMENTS}
            FILL.27 [b{i}], 2, {ELEMENTS}
            ADD.27 [c{i}], [a{i}], [b{i}], {ELEMENTS}
            ITOF.27 [fa{i}], [a{i}], {ELEMENTS}
            ITOF.27 [fc{i}], [c{i}], {ELEMENTS}
            FADD.27 [fc{i}], [fc{i}], [fa{i}], {ELEMENTS}
            FTOI.27 [c{i}], [fc{i}], {ELEMENTS}
            SUM.27 [sum{i}], [c{i}], {ELEMENTS}
            HALT
            .segment data{i}, {data}, rw
            sum{i}: .word 0
            a{i}: .reserve {vector_trits}
            b{i}: .reserve {vector_trits}
            c{i}: .reserve {vector_trits}
            fa{i}: .reserve {vector_trits}
            fc{i}: .reserve {vector_trits}",
        )
        .unwrap();
    }

    let (program, _) = round_trip(&source);
    let serial = run(&program, MODES[0], ExecState::Halted);
    let parallel = run(&program, MODES[1], ExecState::Halted);
    for vm in [&serial, &parallel] {
        clean(vm, (WORKERS + 1) as usize);
        words(
            vm,
            2000,
            &[ELEMENTS * (1..=WORKERS).map(|i| 2 * i + 2).sum::<i64>()],
        );
        for i in 1..=WORKERS {
            let data = i * BANK_SIZE + 1000;
            words(vm, data, &[ELEMENTS * (2 * i + 2)]);
            words(
                vm,
                data + 27 + 2 * ELEMENTS * 27,
                &[2 * i + 2; ELEMENTS as usize],
            );
            trits(vm, 2000 + 27 + (i - 1) * 28 + 27, &[0]);
        }
    }
    for segment in &program.segments {
        let start = segment.address.into();
        let len = segment.memory_size as usize;
        assert_eq!(
            serial.inspect_memory(start, len),
            parallel.inspect_memory(start, len)
        );
    }
    assert_eq!(serial.parallel_batches_executed(), 0);
    assert!(parallel.parallel_batches_executed() > 0);
    assert!(parallel.max_parallel_batch_size() >= 2);
}

fn worker_main(workers: usize) -> String {
    let mut source = String::from(".entry 0\n.segment main, 0, x\n");
    for i in 0..workers {
        writeln!(source, "SPAWN [cid{i}], work{i}, [0]").unwrap();
    }
    for i in 0..workers {
        writeln!(source, "JOIN [joined{i}], [cid{i}]").unwrap();
    }
    source.push_str("HALT\n.segment main_data, 4000, rw\n");
    for i in 0..workers {
        writeln!(source, "cid{i}: .word 0\njoined{i}: .trit 1").unwrap();
    }
    source
}

#[test]
fn adjacent_trits_in_one_packed_byte_keep_every_update() {
    const ITERATIONS: i64 = 200;
    let values = [1, -1, 1, 1, -1];
    let mut source = worker_main(values.len());
    let packed = 10 * BANK_SIZE - H.rem_euclid(BANK_SIZE) + 100;
    writeln!(source, ".segment packed, {packed}, rw\n.reserve 5").unwrap();
    for (i, &value) in values.iter().enumerate() {
        let code = (i as i64 + 1) * BANK_SIZE;
        let private = code + 1000;
        let trit = packed + i as i64;
        let opposite = -value;
        writeln!(
            source,
            ".segment code{i}, {code}, x
            work{i}: FILL.1 [{trit}], {opposite}, 1
            FILL.1 [{trit}], {value}, 1
            SUB.27 [left{i}], [left{i}], [one{i}], 1
            BRS.27 [left{i}], next, next, rel(work{i})
            HALT
            .segment private{i}, {private}, rw
            left{i}: .word {ITERATIONS}
            one{i}: .word 1",
        )
        .unwrap();
    }
    let (program, _) = round_trip(&source);
    for mode in MODES {
        let vm = run(&program, mode, ExecState::Halted);
        clean(&vm, values.len() + 1);
        trits(&vm, packed, &values);
        for i in 1..=values.len() {
            words(&vm, i as i64 * BANK_SIZE + 1000, &[0, 1]);
        }
    }
}

#[test]
fn spinlock_cas_retry_and_in_place_add_preserve_exact_totals() {
    const WORKERS: usize = 4;
    const ITERATIONS: i64 = 48;
    let mut source = worker_main(WORKERS);
    writeln!(
        source,
        ".segment shared, 2000, rw
        lock: .word 0
        locked_count: .word 0
        cas_count: .word 0
        add_count: .word 0
        zero: .word 0
        one: .word 1
        arrived: .word 0
        workers: .word {WORKERS}
        ",
    )
    .unwrap();
    for i in 0..WORKERS {
        let code = (i as i64 + 1) * BANK_SIZE;
        let private = code + 2000;
        writeln!(
            source,
            ".segment code{i}, {code}, x
            work{i}: CAS [old{i}], [ok{i}], [lock], [zero], [one]
            BR3 [ok{i}], rel(work{i}), rel(work{i}), next
            COPY [scratch{i}], [locked_count], 27
            ADD.27 [scratch{i}], [scratch{i}], [one], 1
            COPY [locked_count], [scratch{i}], 27
            XCHG [old{i}], [lock], [zero]
            SUB.27 [left{i}], [left{i}], [one], 1
            BRS.27 [left{i}], next, next, rel(work{i})
            ADD.27 [arrived], [arrived], [one], 1
            BRCMP.27 [arrived], [workers], PC, next, PC
            retry{i}: COPY [expect{i}], [cas_count], 27
            ADD.27 [scratch{i}], [expect{i}], [one], 1
            CAS [old{i}], [ok{i}], [cas_count], [expect{i}], [scratch{i}]
            BR3 [ok{i}], rel(failed{i}), rel(failed{i}), next
            ADD.27 [add_count], [add_count], [one], 1
            SUB.27 [left_cas{i}], [left_cas{i}], [one], 1
            BRS.27 [left_cas{i}], next, next, rel(retry{i})
            HALT
            failed{i}: ADD.27 [retries{i}], [retries{i}], [one], 1
            JMP rel(retry{i})
            .segment data{i}, {private}, rw
            retries{i}: .word 0
            left{i}: .word {ITERATIONS}
            left_cas{i}: .word {ITERATIONS}
            old{i}: .word 0
            scratch{i}: .word 0
            expect{i}: .word 0
            ok{i}: .trit 0",
        )
        .unwrap();
    }
    let (program, _) = round_trip(&source);
    for mode in MODES {
        let vm = run(&program, mode, ExecState::Halted);
        clean(&vm, WORKERS + 1);
        let total = WORKERS as i64 * ITERATIONS;
        words(&vm, 2000, &[0, total, total, total]);
        let mut retries = 0;
        for i in 1..=WORKERS {
            let private = i as i64 * BANK_SIZE + 2000;
            retries += vm
                .memory()
                .read_int(private.into(), btvm::core::Width::W27)
                .unwrap();
            words(&vm, private + 27, &[0, 0]);
        }
        assert!(
            retries > 0,
            "the lock-free increment never retried in {mode:?}"
        );
    }
}

#[test]
fn child_faults_are_isolated_and_join_observes_each_exit_state() {
    let (program, _) = round_trip(
        ".entry 0
        .segment main, 0, x
        SPAWN [good_id], good, [0]
        SPAWN [bad_id], bad, [0]
        JOIN [status], [good_id]
        JOIN [status+1], [bad_id]
        FILL.27 [main_result], 77, 1
        HALT
        .segment good_code, 20000, x
        good: YIELD
        YIELD
        YIELD
        YIELD
        FILL.27 [good_result], 66, 1
        HALT
        .segment bad_code, 40000, x
        bad: YIELD
        YIELD
        YIELD
        YIELD
        YIELD
        YIELD
        TRAP -17
        .segment data, 60000, rw
        good_id: .word 0
        bad_id: .word 0
        good_result: .word 0
        main_result: .word 0
        status: .trits \"++\"
        ",
    );
    let mut stepping = Vm::with_schedule_mode(
        program.to_memory().unwrap(),
        program.entry,
        ScheduleMode::BankParallel,
    );
    assert_eq!(stepping.schedule_mode(), ScheduleMode::BankParallel);
    for _ in 0..6 {
        assert_eq!(stepping.step(), ExecState::Running);
    }
    let parent = stepping.controller(0).unwrap();
    assert!(parent.is_waiting());
    assert_eq!(parent.exec_state().to_trit(), 1);
    assert_eq!(parent.fault(), None);
    trits(&stepping, 60108, &[1, 1]);
    for _ in 0..9 {
        assert_eq!(stepping.step(), ExecState::Running);
    }
    let pending_pc = stepping.pc();
    assert!(stepping.controller(0).unwrap().is_waiting());
    trits(&stepping, 60108, &[0, 1]);
    stepping.step();
    assert_eq!(stepping.pc(), pending_pc);
    stepping.step();
    assert!(!stepping.controller(0).unwrap().is_waiting());
    assert_eq!(stepping.pc(), pending_pc + 67);
    trits(&stepping, 60108, &[0, -1]);
    for mode in MODES {
        let vm = run(&program, mode, ExecState::Halted);
        assert_eq!(vm.fault(), None);
        assert!(vm.any_faulted());
        assert_eq!(vm.controller(1).unwrap().exec_state(), ExecState::Halted);
        assert_eq!(
            vm.controller(2).unwrap().fault(),
            Some(&Fault {
                kind: FaultKind::SoftwareTrap,
                pc: 40054,
                detail: Some(FaultDetail::TrapCode(-17))
            }),
        );
        words(&vm, 60000, &[1, 2, 66, 77]);
        trits(&vm, 60108, &[0, -1]);
    }
}

#[test]
fn run_keeps_scheduling_after_the_entry_controller_stops() {
    for (last_instruction, state) in [("HALT", ExecState::Halted), ("TRAP 12", ExecState::Faulted)]
    {
        let (program, _) = round_trip(&format!(
            ".entry 0
            .segment main, 0, x
            SPAWN [1000], child, [0]
            {last_instruction}
            .segment worker, 20000, x
            child: YIELD
            YIELD
            FILL.27 [1027], 99, 1
            HALT
            .segment data, 1000, rw
            .reserve 54",
        ));
        for mode in MODES {
            let vm = run(&program, mode, state);
            assert_eq!(vm.controller(1).unwrap().exec_state(), ExecState::Halted);
            words(&vm, 1000, &[1, 99]);
        }
    }
}

#[test]
fn join_deadlocks_fault_only_cycle_members_and_wake_external_waiters() {
    for (targets, cycle_members) in [
        (&[1, 0][..], &[0, 1][..]),
        (&[1, 2, 0], &[0, 1, 2]),
        (&[1, 2, 1], &[1, 2]),
        (&[1, 2, 3, 2], &[2, 3]),
        (&[1, 0, 3, 2], &[0, 1, 2, 3]),
    ] {
        let mut source = String::from(".entry 0\n.segment main, 0, x\n");
        for i in 1..targets.len() {
            writeln!(source, "SPAWN [spawned], start{i}, [0]").unwrap();
        }
        source.push_str(
            "FILL.1 [ready], 1, 1\nJMP join0\n
            .segment data, 4000, rw\nspawned: .word 0\nready: .trit 0\n",
        );
        for (i, target) in targets.iter().enumerate() {
            writeln!(source, "target{i}: .word {target}\nstatus{i}: .trit 1").unwrap();
        }
        for i in 0..targets.len() {
            let join_pc = 10000 + i as i64 * BANK_SIZE;
            if i != 0 {
                writeln!(
                    source,
                    ".segment start_code{i}, {}, x
                    start{i}: BR3 [ready], PC, PC, join{i}",
                    join_pc - 1000,
                )
                .unwrap();
            }
            writeln!(
                source,
                ".segment join_code{i}, {join_pc}, x
                join{i}: JOIN [status{i}], [target{i}]
                HALT",
            )
            .unwrap();
        }
        let (program, _) = round_trip(&source);
        let entry_state = if cycle_members.contains(&0) {
            ExecState::Faulted
        } else {
            ExecState::Halted
        };
        for mode in MODES {
            let vm = run(&program, mode, entry_state);
            assert_eq!(vm.controllers().len(), targets.len());
            for controller in vm.controllers() {
                let id = controller.id();
                let join_pc = 10000 + id * BANK_SIZE;
                let result = 4000 + 28 + id * 28 + 27;
                if cycle_members.contains(&id) {
                    assert_eq!(controller.exec_state(), ExecState::Faulted);
                    assert_eq!(controller.pc(), join_pc);
                    assert_eq!(
                        controller.fault(),
                        Some(&Fault {
                            kind: FaultKind::ControllerDeadlock,
                            pc: join_pc,
                            detail: None
                        }),
                    );
                    trits(&vm, result, &[1]);
                } else {
                    assert_eq!(controller.exec_state(), ExecState::Halted);
                    assert_eq!(controller.fault(), None);
                    assert_eq!(controller.pc(), join_pc + 67);
                    trits(
                        &vm,
                        result,
                        &[if cycle_members.contains(&targets[id as usize]) {
                            -1
                        } else {
                            0
                        }],
                    );
                }
            }
        }
    }
}

#[test]
fn join_rejects_self_and_missing_ids_without_writing() {
    for cid in [0, 1, -1, H] {
        expect_fault(
            &format!(
                ".entry 0\n.segment main, 0, x\nJOIN [status], [cid]\n
                .segment data, 1000, rw\ncid: .word {cid}\nstatus: .trit 1",
            ),
            FaultKind::IllegalOperand,
            None,
        );
    }
}

#[test]
fn parallel_plans_recheck_conflicting_indirect_reads_and_cross_bank_writes() {
    let split = 4 * BANK_SIZE - H.rem_euclid(BANK_SIZE);
    let before_split = split - 1;
    for (writer, reader, storage, expected) in [
        (
            "FILL.1 [edge], 1, 2",
            "COPY [result], [edge+1], 1",
            format!(".segment edge_data, {before_split}, rw\nedge: .reserve 2"),
            vec![1],
        ),
        (
            "FILL.27 [quantity], 2, 1",
            "FILL.1 [result], -1, [[qptr]]",
            format!(
                ".segment separate, {split}, rw\nquantity: .word 1
                .segment indirect, 130000, r\nqptr: .word quantity",
            ),
            vec![-1, -1],
        ),
        (
            "FILL.27 [ptr], 130000, 1",
            "COPY [result], [[ptr]], 1",
            format!(
                ".segment separate, {split}, rw\nptr: .word 140000
                .segment indirect, 130000, r\n.trit 1",
            ),
            vec![1],
        ),
    ] {
        let (program, _) = round_trip(&format!(
            ".entry 0
            .segment main, 0, x
            SPAWN [child_id], writer, [0]
            {reader}
            JOIN [status], [child_id]
            HALT
            .segment worker, 20000, x
            writer: {writer}
            HALT
            .segment main_data, 2000, rw
            child_id: .word 0
            status: .trit 1
            .segment output, 100000, rw
            result: .reserve 2
            {storage}",
        ));
        for mode in MODES {
            let vm = run(&program, mode, ExecState::Halted);
            clean(&vm, 2);
            trits(&vm, 100000, &expected);
        }
    }
}

#[test]
fn concurrent_code_patch_is_fetched_only_after_complete_commit() {
    let (payload, _) =
        round_trip(".entry 0\n.segment text, 0, x\nFILL.27 [abs27(180000)], 91, 1\nHALT");
    let data = &payload.segments[0].data;
    let replacement: String = data
        .iter()
        .map(|&t| ['-', '0', '+'][(t + 1) as usize])
        .collect();
    let (program, _) = round_trip(&format!(
        ".entry 0
        .segment main, 0, x
        SPAWN [child_id], writer, [0]
        BR3 [ready], PC, PC, next
        JMP patch
        .segment child, 20000, x
        writer: YIELD
        COPY [patch], [replacement], {}
        FILL.1 [ready], 1, 1
        HALT
        .segment self_modifying, 40000, wx
        patch: FILL.27 [abs27(180000)], -91, 1
        HALT
        .segment image, 80000, r
        replacement: .trits \"{replacement}\"
        .segment data, 180000, rw
        .word 0
        child_id: .word 0
        ready: .trit 0",
        data.len(),
    ));
    for mode in MODES {
        let vm = run(&program, mode, ExecState::Halted);
        clean(&vm, 2);
        words(&vm, 180000, &[91, 1]);
        trits(&vm, 40000, data);
    }

    // The patch does not conflict with the parent's HALT by Bank, but W+X still bars the batch.
    let (program, _) = round_trip(
        ".entry 0
        .segment main, 0, x
        SPAWN [child_id], writer, [0]
        HALT
        .segment child, 20000, x
        writer: FILL.1 [40000], 1, 1
        JOIN [status], [parent_id]
        HALT
        .segment patch, 40000, wx
        .trit 0
        .segment data, 60000, rw
        parent_id: .word 0
        child_id: .word 0
        status: .trit 1",
    );
    let vm = run(&program, ScheduleMode::BankParallel, ExecState::Halted);
    clean(&vm, 2);
    trits(&vm, 40000, &[1]);
    assert_eq!(vm.parallel_batches_executed(), 0);
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("btvm-p1b-{}-{time}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn btvm(dir: &TempDir, args: &[&str], code: i32) -> Output {
    let result = Command::new(env!("CARGO_BIN_EXE_btvm"))
        .current_dir(&dir.0)
        .args(args)
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(code), "{args:?}\n{:?}", result);
    result
}

fn tasm_run(dir: &TempDir, disassemble: bool, input: &str, output: &str) {
    let input_path = dir.0.join(input);
    let output_path = dir.0.join(output);
    let mut args = Vec::new();
    if disassemble {
        args.push(std::ffi::OsStr::new("-d"));
    }
    args.extend([
        input_path.as_os_str(),
        std::ffi::OsStr::new("-o"),
        output_path.as_os_str(),
    ]);
    let mut out = Vec::new();
    let mut err = Vec::new();
    let status = tasm::cli::run_args(args, &mut out, &mut err);
    assert_eq!(status, 0, "{}", String::from_utf8_lossy(&err));
    assert!(out.is_empty());
    assert!(err.is_empty());
}

#[test]
fn cli_runs_real_binaries_and_reports_child_faults() {
    let dir = TempDir::new();
    let source = ".entry 0
        .segment main, 0, x
        SPAWN [cid], worker, [0]
        JOIN [status], [cid]
        HALT
        .segment child, 20000, x
        worker: CID [self_id]
        YIELD
        TRAP -7
        .segment data, 1000, rw
        cid: .word 0
        self_id: .word 0
        status: .trit 1";
    fs::write(dir.0.join("p.tasm"), source).unwrap();
    tasm_run(&dir, false, "p.tasm", "p.tef");
    tasm_run(&dir, true, "p.tef", "round.tasm");
    tasm_run(&dir, false, "round.tasm", "round.tef");
    assert_eq!(
        fs::read(dir.0.join("p.tef")).unwrap(),
        fs::read(dir.0.join("round.tef")).unwrap()
    );

    let parallel = btvm(
        &dir,
        &[
            "run",
            "p.tef",
            "--schedule",
            "parallel",
            "--memory",
            "1027:27",
            "--memory",
            "1054:1",
        ],
        1,
    );
    let stdout = String::from_utf8(parallel.stdout).unwrap();
    assert!(parallel.stderr.is_empty());
    for expected in [
        "EXEC=0 (Halted)\nController 0: PC=",
        "Controller 1: PC=20047 EXEC=-1 (Faulted) Fault=SoftwareTrap at PC=20047 trap code=-7",
        "Memory [1027..=1053]: +00000000000000000000000000 (value=1)",
        "Memory [1054..=1054]: - (value=-1)",
    ] {
        assert!(stdout.contains(expected), "{stdout}");
    }

    fs::write(dir.0.join("p.tasm"), source.replace("TRAP -7", "HALT")).unwrap();
    tasm_run(&dir, false, "p.tasm", "p.tef");
    let default = btvm(&dir, &["run", "p.tef"], 0);
    let robin = btvm(&dir, &["run", "p.tef", "--schedule", "round-robin"], 0);
    let parallel = btvm(&dir, &["run", "--schedule", "parallel", "p.tef"], 0);
    assert_eq!(default.stdout, robin.stdout);
    assert_eq!(default.stdout, parallel.stdout);
    for args in [
        &["run", "p.tef", "--schedule", "invalid"][..],
        &["run", "p.tef", "--schedule"],
        &[
            "run",
            "p.tef",
            "--schedule",
            "parallel",
            "--schedule",
            "round-robin",
        ],
    ] {
        let error = btvm(&dir, args, 2);
        assert!(error.stdout.is_empty());
        assert!(String::from_utf8(error.stderr).unwrap().contains("Usage:"));
    }
}

fn compare_single_controller(program: &TefProgram, sharded_instructions: u64) -> Vm {
    let serial = run(program, MODES[0], ExecState::Halted);
    let parallel = run(program, MODES[1], ExecState::Halted);
    clean(&serial, 1);
    clean(&parallel, 1);
    for segment in &program.segments {
        let start = segment.address.into();
        let len = segment.memory_size as usize;
        assert_eq!(
            serial.inspect_memory(start, len).unwrap(),
            parallel.inspect_memory(start, len).unwrap()
        );
    }
    assert_eq!(serial.single_instruction_parallel_runs(), 0);
    let multicore = std::thread::available_parallelism().is_ok_and(|n| n.get() > 1);
    assert_eq!(
        parallel.single_instruction_parallel_runs(),
        if multicore { sharded_instructions } else { 0 }
    );
    parallel
}

#[test]
fn single_instruction_large_vectors_match_across_all_mapped_trits() {
    use btvm::btf::{FloatFormat::Float54, encode54, itof};
    const N: usize = 1500;
    const TRITS: usize = 27 * N;
    let a = 100_000;
    let b = 200_000;
    let d = 300_000;
    let c = 400_000;
    let carry = 500_000;
    for instruction in [
        format!("ADD.27 [{d}], [{a}], [{b}], {N}"),
        format!("ADD.27 [{a}], [{a}], [{b}], {N}"),
        format!("ADDC.27 [{d}], [{carry}], [{a}], [{b}], [{c}], {N}"),
        format!("LUT3 [{d}], [{}], [{a}], [{b}], [{c}], {TRITS}", d - 11),
        format!("COPY [{d}], [{a}], {TRITS}"),
        format!("COPY [{}], [{a}], {TRITS}", a + 5),
        format!("COPY [{a}], [{}], {TRITS}", a + 5),
        format!("FILL.1 [{d}], 0, {TRITS}"),
        format!("SUM.27 [{}], [{a}], {N}", a + 27),
        format!("DOT.27 [{}], [{a}], [{b}], {N}", b + 54),
        format!("TDOT.27 [{}], [{a}], [{c}], {N}", a + 81),
        format!("FMUL.54 [{a}], [{a}], [{b}], {N}"),
        format!("FSQRT.54 [{d}], [{a}], {N}"),
    ] {
        let mut source = format!(
            ".entry 0
.segment code, 0, x
{instruction}
HALT
"
        );
        for (name, base, size) in [
            ("a", a, 2 * TRITS),
            ("b", b, 2 * TRITS),
            ("d", d - 11, 2 * TRITS + 11),
            ("c", c, TRITS),
            ("carry", carry, N),
        ] {
            writeln!(
                source,
                ".segment {name}, {base}, rw
.reserve {size}"
            )
            .unwrap();
        }
        let mut program = assemble(&source).unwrap();
        for (index, seg) in program.segments.iter_mut().enumerate().skip(1) {
            if instruction.contains(".54") && index <= 2 {
                seg.data = (0..N)
                    .flat_map(|i| encode54(itof(((i + index) % 17 + 1) as i64, Float54)))
                    .collect();
            } else {
                let len = if index == 3 {
                    27
                } else {
                    seg.memory_size as usize
                };
                seg.data = (0..len)
                    .map(|i| ((i / 7 + i / (3 + index) + index * i) % 3) as Trit - 1)
                    .collect();
            }
        }
        let overlap =
            instruction.starts_with("COPY") && !instruction.starts_with(&format!("COPY [{d}]"));
        let vm = compare_single_controller(&program, u64::from(!overlap));
        if overlap {
            let mut expected = program.segments[1].data.clone();
            let (src, dst) = if instruction.starts_with(&format!("COPY [{a}]")) {
                (5, 0)
            } else {
                (0, 5)
            };
            expected.copy_within(src..src + TRITS, dst);
            trits(&vm, a, &expected);
        } else if instruction.starts_with("LUT3") {
            let data = &program.segments;
            let table = data[3].data.as_slice().try_into().unwrap();
            let expected: Vec<_> = (0..TRITS)
                .map(|i| btvm::core::lut3(table, data[1].data[i], data[2].data[i], data[4].data[i]))
                .collect();
            trits(&vm, d, &expected);
        } else if instruction.starts_with("FILL") {
            trits(&vm, d, &vec![0; TRITS]);
        }
    }
}

#[test]
fn shard_boundaries_split_each_interior_digit_of_a_packed_byte() {
    let len = 2 * BANK_SIZE;
    for phase in 1..=4 {
        // Exactly two lanes. Their midpoint is one Bank after the start.
        let start = -H + BANK_SIZE + phase;
        assert_eq!((start + len / 2 + H) % BANK_SIZE % 5, phase);
        let program = assemble(&format!(
            ".entry 0
.segment code, 0, x
FILL.1 [{start}], -1, {len}
NOT [{start}], [{start}], {len}
HALT
.segment data, {}, rw
.reserve {}",
            start - 1,
            len + 2
        ))
        .unwrap();
        let vm = compare_single_controller(&program, 2);
        trits(&vm, start, &vec![1; len as usize]);
        trits(&vm, start - 1, &[0]);
        trits(&vm, start + len, &[0]);
    }
}

#[test]
fn repeated_vm_drop_after_multiple_worker_batches_completes() {
    let len = 2 * BANK_SIZE;
    let program = assemble(&format!(
        ".entry 0
.segment code, 0, x
FILL.1 [40000], 1, {len}
NOT [40000], [40000], {len}
NOT [40000], [40000], {len}
HALT
.segment data, 40000, rw
.reserve {len}"
    ))
    .unwrap();
    let (done, finished) = std::sync::mpsc::channel();
    let runner = std::thread::spawn(move || {
        for _ in 0..16 {
            let vm = run(&program, ScheduleMode::BankParallel, ExecState::Halted);
            if std::thread::available_parallelism().is_ok_and(|n| n.get() > 1) {
                assert_eq!(vm.single_instruction_parallel_runs(), 3);
            }
            trits(&vm, 40000 + len / 2 - 1, &[1, 1]);
            drop(vm);
        }
        done.send(()).unwrap();
    });
    finished
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("VM teardown did not complete");
    runner.join().unwrap();
}

#[test]
fn zero_vectors_leave_all_data_banks_unallocated() {
    let n = 2 * BANK_SIZE / 27;
    let len = n * 27;
    let mut source = String::from(".entry 0\n.segment code, 0, x\n");
    let mut instructions = 0;
    for (ops, operands, count) in [
        (
            "ADD.27 SUB.27 MUL.27 FADD.54 FSUB.54 FMUL.54 DOT.27 TDOT.27",
            "[d], [a], [b]",
            n,
        ),
        ("ADDC.27", "[d], [carry], [a], [b], [c]", n),
        ("NEG.27 ABS.27 FSQRT.54 SUM.27", "[d], [a]", n),
        ("LUT3", "[d], [table], [a], [b], [c]", len),
        ("COPY NOT", "[d], [a]", len),
        ("AND OR XOR", "[d], [a], [b]", len),
        ("FILL.1", "[d], 0", len),
        ("FILL.27", "[d], 0", n),
    ] {
        for op in ops.split_whitespace() {
            writeln!(source, "{op} {operands}, {count}").unwrap();
            instructions += 1;
        }
    }
    source.push_str("HALT\n.segment data, 100000, rw\n");
    for (name, size) in [
        ("a", 2 * len),
        ("b", 2 * len),
        ("c", len),
        ("d", 2 * len),
        ("carry", n),
        ("table", 27),
    ] {
        writeln!(source, "{name}: .reserve {size}").unwrap();
    }
    let program = assemble(&source).unwrap();
    for mode in MODES {
        let mut vm = Vm::load(&program).unwrap();
        let initial = vm.memory().allocated_bank_count();
        vm.set_schedule_mode(mode);
        assert_eq!(vm.run(), ExecState::Halted);
        clean(&vm, 1);
        assert_eq!(vm.memory().allocated_bank_count(), initial);
        if mode == ScheduleMode::BankParallel
            && std::thread::available_parallelism().is_ok_and(|n| n.get() > 1)
        {
            assert_eq!(vm.single_instruction_parallel_runs(), instructions);
        }
    }
}

#[test]
fn only_nonzero_sums_allocate_a_destination_bank() {
    use btvm::btf::{FloatFormat::Float54, encode54, itof};
    let len = 6 * BANK_SIZE;
    let a = -H;
    let b = a + len;
    let d = b + len;
    for (op, width) in [("ADD.27", 27), ("FADD.54", 54)] {
        let n = len / width;
        let program = assemble(&format!(".entry 0\n.segment code, 0, x\n{op} [{d}], [{a}], [{b}], {n}\nHALT\n.segment data, {a}, rw\n.reserve {}", 3*len)).unwrap();
        let encode = |v| {
            if width == 54 {
                encode54(itof(v, Float54)).to_vec()
            } else {
                encode_balanced_i64(v, 27).unwrap()
            }
        };
        let mut expected = vec![0; len as usize];
        let mut results = Vec::new();
        for mode in MODES {
            let mut vm = Vm::load(&program).unwrap();
            let initial = vm.memory().allocated_bank_count();
            for (bank, rhs) in [(1, 1), (4, -1)] {
                let offset = ((bank * BANK_SIZE + width - 1) / width) * width;
                vm.memory_mut()
                    .write_trits_unchecked(a + offset, &encode(1));
                vm.memory_mut()
                    .write_trits_unchecked(b + offset, &encode(rhs));
                expected[offset as usize..(offset + width) as usize]
                    .copy_from_slice(&encode(1 + rhs));
            }
            assert_eq!(vm.memory().allocated_bank_count(), initial + 4);
            vm.set_schedule_mode(mode);
            assert_eq!(vm.run(), ExecState::Halted);
            clean(&vm, 1);
            assert_eq!(vm.memory().allocated_bank_count(), initial + 5);
            let result = vm.inspect_memory(d.into(), len as usize).unwrap();
            assert_eq!(result, expected);
            results.push((result, vm.memory().allocated_bank_count()));
        }
        assert_eq!(results[0], results[1]);
    }
}

#[test]
fn two_controller_zero_batches_leave_data_banks_unallocated() {
    let n = 1500;
    let mut source = String::from(".entry 0\n.segment code, 0, x\nSPAWN [cid], child, [0]\n");
    for i in 0..2 {
        if i == 1 {
            source.push_str("child:\n");
        }
        writeln!(source, "ADD.27 [d{i}], [a{i}], [b{i}], {n}\nFMUL.54 [d{i}], [a{i}], [b{i}], {n}\nTDOT.27 [d{i}], [a{i}], [b{i}], {n}\nHALT").unwrap();
    }
    source.push_str(".segment control, 30000, rw\ncid: .word -1\n");
    for i in 0..2 {
        writeln!(source, ".segment data{i}, {}, rw", 100_000 + i * 400_000).unwrap();
        for name in ["a", "b", "d"] {
            writeln!(source, "{name}{i}: .reserve {}", 54 * n).unwrap();
        }
    }
    let program = assemble(&source).unwrap();
    let mut vm = Vm::load(&program).unwrap();
    let initial = vm.memory().allocated_bank_count();
    vm.set_schedule_mode(ScheduleMode::BankParallel);
    assert_eq!(vm.run(), ExecState::Halted);
    clean(&vm, 2);
    assert_eq!(vm.max_parallel_batch_size(), 2);
    assert!(vm.parallel_batches_executed() >= 3);
    assert_eq!(vm.memory().allocated_bank_count(), initial);
}
