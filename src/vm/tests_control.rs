use super::tests::*;
use super::*;
use crate::core::{BANK_SIZE, Width, encode_balanced_i64};
use crate::isa::{AddrDesc, Opcode, Operand, QtyDesc, TargetDesc};
use AddrDesc::*;
use Opcode::*;
use Operand::{Addr, Immediate, Quantity, Target};

#[test]
fn jal_checks_target_return_destination_pointer_and_write_in_that_order() {
    let bad_target = target(IndirectAbsolute9(50));
    let good_target = target(Absolute9(100));
    let bad_destination = Addr(IndirectAbsolute9(150));
    let read_only_destination = Addr(Absolute9(0));
    for (destination, target, expected_kind, expected_address) in [
        (bad_destination, bad_target, FaultKind::UnmappedMemory, 50),
        (
            bad_destination,
            good_target,
            FaultKind::AddressOverflow,
            i128::from(H) + 1,
        ),
        (
            read_only_destination,
            good_target,
            FaultKind::AddressOverflow,
            i128::from(H) + 1,
        ),
    ] {
        let mut memory = Memory::new();
        load(&mut memory, 0, 27, R, &[1]);
        let jal = code(JAL, Width::W27, vec![destination, target]);
        let mut vm = at_upper_bound(memory, &jal);
        address_fault(
            &mut vm,
            H + 1 - jal.len() as i64,
            expected_kind,
            expected_address,
        );
        assert_eq!(vm.memory().read_int(0, Width::W27), Ok(1));
    }

    for (destination, expected_kind, expected_address) in [
        (bad_destination, FaultKind::UnmappedMemory, 150),
        (read_only_destination, FaultKind::AccessViolation, 0),
        (
            Addr(Absolute27(H)),
            FaultKind::AddressOverflow,
            i128::from(H) + 1,
        ),
    ] {
        let mut memory = Memory::new();
        load(&mut memory, 0, 27, R, &[1]);
        let jal = code(JAL, Width::W27, vec![destination, good_target]);
        let mut vm = execute(memory, &jal, PC);
        address_fault(&mut vm, PC, expected_kind, expected_address);
        assert_eq!(vm.memory().read_int(0, Width::W27), Ok(1));
    }
}

#[test]
fn jal_reads_the_old_target_before_overwriting_its_pointer() {
    let destination = BANK_SIZE / 2;
    let old_target = -900;
    let jal = code(
        JAL,
        Width::W27,
        vec![
            Addr(Absolute27(destination)),
            target(IndirectAbsolute27(destination)),
        ],
    );
    let pc = -2;
    let mut memory = Memory::new();
    let pointer = encode_balanced_i64(old_target, 27).unwrap();
    load(&mut memory, destination, 1, RW, &pointer[..1]);
    load(&mut memory, destination + 1, 26, RW, &pointer[1..]);
    let mut vm = execute(memory, &jal, pc);
    assert_eq!(vm.exec_state(), ExecState::Running);
    assert_eq!(vm.pc(), old_target);
    assert_eq!(
        vm.memory().read_int(destination.into(), Width::W27),
        Ok(pc + jal.len() as i64)
    );
    vm.step();
    address_fault(
        &mut vm,
        old_target,
        FaultKind::UnmappedMemory,
        i128::from(old_target),
    );
}

fn branch(opcode: Opcode, width: Width, a: i64, b: i64, targets: [Operand; 3]) -> Vec<Trit> {
    let mut conditions = vec![Addr(Absolute27(a))];
    if opcode == BRCMP {
        conditions.push(Addr(Absolute27(b)));
    }
    conditions.extend(targets);
    code(opcode, width, conditions)
}

fn branch_data(opcode: Opcode, width: Width, direction: i64) -> Memory {
    let condition_width = if opcode == BR3 { Width::W1 } else { width };
    let value = if condition_width == Width::W1 {
        direction
    } else {
        2 * direction
    };
    let mut memory = Memory::new();
    let digits = encode_balanced_i64(value, condition_width.trits() as usize).unwrap();
    let a = BANK_SIZE / 2;
    load(&mut memory, a, 1, R, &digits[..1]);
    let remaining_perms = if opcode == BR3 { W } else { R };
    load(&mut memory, a + 1, 26, remaining_perms, &digits[1..]);
    load(&mut memory, -1, 27, R, &[]);
    memory
}

#[test]
fn branches_select_all_three_directions_at_each_supported_width() {
    for opcode in [BR3, BRS, BRCMP] {
        let widths = [Width::W27, Width::W1, Width::W3, Width::W9];
        for &width in &widths[..if opcode == BR3 { 1 } else { widths.len() }] {
            for direction in -1..=1 {
                let memory = branch_data(opcode, width, direction);
                let targets = [
                    target(Absolute9(-50)),
                    target(Absolute9(50)),
                    target(Absolute9(100)),
                ];
                let code = branch(opcode, width, BANK_SIZE / 2, -1, targets);
                let vm = execute(memory, &code, PC);
                assert_eq!(vm.exec_state(), ExecState::Running);
                assert_eq!(vm.pc(), [-50, 50, 100][(direction + 1) as usize]);
            }
        }
    }
}

#[test]
fn branches_parse_only_the_selected_target_and_only_check_selected_next() {
    let a = BANK_SIZE / 2;
    let width = Width::W27;
    for opcode in [BR3, BRS, BRCMP] {
        let code = branch(
            opcode,
            width,
            a,
            -1,
            [
                target(IndirectAbsolute9(600)),
                target(PcRelative27(H)),
                target(Absolute9(-30)),
            ],
        );
        for (direction, expected) in [
            (-1, Some((FaultKind::UnmappedMemory, 600))),
            (
                0,
                Some((FaultKind::AddressOverflow, i128::from(H) + i128::from(PC))),
            ),
            (1, None),
        ] {
            let mut vm = execute(branch_data(opcode, width, direction), &code, PC);
            if let Some((kind, address)) = expected {
                address_fault(&mut vm, PC, kind, address);
            } else {
                assert_eq!(vm.exec_state(), ExecState::Running);
                assert_eq!(vm.pc(), -30);
            }
        }

        let code = branch(
            opcode,
            width,
            a,
            -1,
            [
                Target(TargetDesc::Next),
                target(IndirectAbsolute9(600)),
                target(PcRelative9(-5)),
            ],
        );
        let mut vm = at_upper_bound(branch_data(opcode, width, -1), &code);
        let pc = H + 1 - code.len() as i64;
        address_fault(&mut vm, pc, FaultKind::AddressOverflow, i128::from(H) + 1);
        let vm = at_upper_bound(branch_data(opcode, width, 1), &code);
        assert_eq!(vm.exec_state(), ExecState::Running);
        assert_eq!(vm.pc(), pc - 5);
        let vm = execute(branch_data(opcode, width, -1), &code, PC);
        assert_eq!(vm.exec_state(), ExecState::Running);
        assert_eq!(vm.pc(), PC + code.len() as i64);
    }
}

#[test]
fn branch_conditions_are_fully_decoded_and_resolved_before_data_reads() {
    let width = Width::W27;
    let targets = [Target(TargetDesc::Next); 3];
    let missing = Addr(Absolute9(450));
    let blocked = 500;
    for (second, kind, address) in [
        (
            Addr(IndirectAbsolute9(blocked)),
            FaultKind::AccessViolation,
            i128::from(blocked),
        ),
        (Addr(Absolute9(blocked)), FaultKind::UnmappedMemory, 450),
    ] {
        let mut memory = Memory::new();
        load(&mut memory, blocked.into(), 27, W, &[]);
        let mut operands = vec![missing, second];
        operands.extend(targets);
        let mut vm = execute(memory, &code(BRCMP, width, operands), PC);
        address_fault(&mut vm, PC, kind, address);
    }

    let memory = branch_data(BR3, width, -1);
    let code = branch(BR3, width, BANK_SIZE / 2, -1, targets);
    let truncated = &code[..code.len() - 1];
    let mut vm = execute(memory, truncated, PC);
    address_fault(
        &mut vm,
        PC,
        FaultKind::UnmappedMemory,
        i128::from(PC) + truncated.len() as i128,
    );
}

#[test]
fn instructions_ending_at_h_only_check_sequential_pc_when_required() {
    let mut vm = at_upper_bound(Memory::new(), &system(HALT));
    assert_eq!(vm.exec_state(), ExecState::Halted);
    assert_eq!(vm.pc(), H - 5);
    assert_eq!(vm.step(), ExecState::Halted);

    let trap = code(TRAP, Width::W27, vec![Immediate(-H)]);
    let mut vm = at_upper_bound(Memory::new(), &trap);
    assert_fault(
        &mut vm,
        H + 1 - trap.len() as i64,
        FaultKind::SoftwareTrap,
        Some(FaultDetail::TrapCode(-H)),
    );

    let jmp = code(JMP, Width::W27, vec![target(Absolute9(0))]);
    let mut memory = Memory::new();
    load(&mut memory, 0, 27, RW, &[]);
    let mut vm = at_upper_bound(memory, &jmp);
    assert_eq!(vm.exec_state(), ExecState::Running);
    assert_eq!(vm.pc(), 0);
    vm.step();
    address_fault(&mut vm, 0, FaultKind::AccessViolation, 0);

    let mut vm = at_upper_bound(Memory::new(), &system(NOP));
    address_fault(
        &mut vm,
        H - 5,
        FaultKind::AddressOverflow,
        i128::from(H) + 1,
    );

    let fill = code(
        FILL,
        Width::W27,
        vec![
            Addr(Absolute9(0)),
            Immediate(13),
            Quantity(QtyDesc::Imm9(1)),
        ],
    );
    let mut memory = Memory::new();
    load(&mut memory, 0, 27, RW, &[-1]);
    let mut vm = at_upper_bound(memory, &fill);
    address_fault(
        &mut vm,
        H + 1 - fill.len() as i64,
        FaultKind::AddressOverflow,
        i128::from(H) + 1,
    );
    assert_eq!(vm.memory().read_int(0, Width::W27), Ok(-1));
}

#[test]
fn self_modifying_code_uses_decoded_current_instruction_and_refetches_modified_trits() {
    let halt = system(HALT);
    let patch = |destination| {
        code(
            COPY,
            Width::W27,
            vec![
                Addr(Absolute9(destination)),
                Addr(Absolute9(0)),
                Quantity(QtyDesc::Imm9(halt.len() as i16)),
            ],
        )
    };
    let first = patch(PC as i16);
    let second_pc = PC + first.len() as i64;
    let trap_pc = second_pc + first.len() as i64;
    let second = patch(trap_pc as i16);
    let trap = code(TRAP, Width::W27, vec![Immediate(19)]);
    let program = [first, second, trap].concat();
    let mut memory = Memory::new();
    load(&mut memory, 0, halt.len() as i64, R, &halt);
    load(&mut memory, PC, program.len() as i64, RWX, &program);
    let mut vm = Vm::new(memory, PC);
    assert_eq!(vm.step(), ExecState::Running);
    assert_eq!(vm.pc(), second_pc);
    assert_eq!(vm.inspect_memory(PC.into(), halt.len()), Ok(halt.clone()));
    assert_eq!(vm.step(), ExecState::Running);
    assert_eq!(vm.pc(), trap_pc);
    assert_eq!(vm.inspect_memory(trap_pc.into(), halt.len()), Ok(halt));
    assert_eq!(vm.step(), ExecState::Halted);
    assert_eq!(vm.pc(), trap_pc);
    assert_eq!(vm.fault(), None);
}

#[test]
fn host_reads_mapped_memory_independently_of_guest_permissions() {
    let mut memory = Memory::new();
    load(&mut memory, -2, 2, W, &[1, -1]);
    load(&mut memory, 0, 2, X, &[0, 1]);
    let mut vm = Vm::new(memory, PC);
    vm.memory_mut().write_trit(-2, -1).unwrap();
    assert_eq!(vm.inspect_memory(-2, 4), Ok(vec![-1, -1, 0, 1]));
    assert_eq!(
        vm.memory().read_trit(-2),
        Err(MemoryError::AccessViolation(-2))
    );
    assert_eq!(
        vm.inspect_memory(-2, 5),
        Err(MemoryError::UnmappedMemory(2))
    );
    assert_eq!(vm.inspect_memory(0, 0), Err(MemoryError::InvalidLength(0)));
    assert_eq!(
        vm.inspect_memory(i128::from(H), 2),
        Err(MemoryError::AddressOverflow(i128::from(H) + 1))
    );
}

#[test]
fn enable_profiling_tracks_exact_counts_in_round_robin_and_parallel_modes() {
    let child_pc = 120_000i64;
    let parent_code = [
        code(
            SPAWN,
            Width::W27,
            vec![
                Addr(Absolute9(0)),
                Target(TargetDesc::Addr(Absolute27(child_pc))),
                Addr(Absolute9(27)),
            ],
        ),
        code(
            FILL,
            Width::W1,
            vec![
                Addr(Absolute9(100)),
                Immediate(1),
                Quantity(QtyDesc::Imm9(1)),
            ],
        ),
        code(
            JOIN,
            Width::W27,
            vec![Addr(Absolute9(54)), Addr(Absolute9(0))],
        ),
        code(
            FILL,
            Width::W1,
            vec![
                Addr(Absolute27(200_000)),
                Immediate(1),
                Quantity(QtyDesc::Imm27(2 * BANK_SIZE + 1)),
            ],
        ),
        system(HALT),
    ]
    .concat();
    let child_code = [
        code(
            FILL,
            Width::W1,
            vec![
                Addr(Absolute27(150_000)),
                Immediate(1),
                Quantity(QtyDesc::Imm9(1)),
            ],
        ),
        system(HALT),
    ]
    .concat();

    let make_vm = |mode| {
        let mut memory = Memory::new();
        load(&mut memory, 0, 200, RW, &[0; 200]);
        load(&mut memory, 150_000, 100, RW, &[0; 100]);
        memory
            .map_region(200_000, 2 * BANK_SIZE + 1, RW, true)
            .unwrap();
        load(&mut memory, PC, parent_code.len() as i64, X, &parent_code);
        load(
            &mut memory,
            child_pc,
            child_code.len() as i64,
            X,
            &child_code,
        );
        Vm::with_schedule_mode(memory, PC, mode)
    };

    let mut vm_off = make_vm(ScheduleMode::RoundRobin);
    assert!(vm_off.profile().is_none());
    assert_eq!(vm_off.run(), ExecState::Halted);
    assert!(vm_off.profile().is_none());

    for mode in [ScheduleMode::RoundRobin, ScheduleMode::BankParallel] {
        let mut vm = make_vm(mode);
        vm.enable_profiling(true);
        assert_eq!(vm.run(), ExecState::Halted);
        let prof = vm.profile().expect("profiling enabled");
        assert_eq!(prof.total_instructions, 7);
        assert_eq!(prof.opcode_counts[FILL as usize], 3);
        assert_eq!(prof.opcode_counts[HALT as usize], 2);
        assert_eq!(prof.opcode_counts[SPAWN as usize], 1);
        assert_eq!(prof.opcode_counts[JOIN as usize], 1);
        assert_eq!(prof.top_opcodes(2), vec![(FILL, 3), (HALT, 2)]);
        assert_eq!(prof.top_pcs(1)[0].1, 1);
        if mode == ScheduleMode::BankParallel {
            assert!(vm.parallel_batches_executed() >= 1);
            assert!(vm.single_instruction_parallel_runs() >= 1);
        }
        vm.enable_profiling(false);
        assert!(vm.profile().is_none());
    }
}

#[test]
fn tracing_and_max_steps_stop_cleanly_in_both_schedule_modes() {
    let child_pc = 120_000i64;
    let spawn = code(
        SPAWN,
        Width::W27,
        vec![
            Addr(Absolute9(0)),
            target(Absolute27(child_pc)),
            Addr(Absolute9(27)),
        ],
    );
    let parent_loop_pc = PC + spawn.len() as i64;
    let parent_code = [
        spawn,
        code(JMP, Width::W27, vec![target(Absolute27(parent_loop_pc))]),
    ]
    .concat();
    let loop_code = code(JMP, Width::W27, vec![target(Absolute27(child_pc))]);

    let make_two_controller_vm = |mode| {
        let mut memory = Memory::new();
        load(&mut memory, 0, 60, RW, &[0; 60]);
        load(&mut memory, PC, parent_code.len() as i64, X, &parent_code);
        load(&mut memory, child_pc, loop_code.len() as i64, X, &loop_code);
        Vm::with_schedule_mode(memory, PC, mode)
    };

    for mode in [ScheduleMode::RoundRobin, ScheduleMode::BankParallel] {
        let mut vm = make_two_controller_vm(mode);
        vm.enable_tracing(4);
        vm.set_max_steps(Some(7));
        assert_eq!(vm.run(), ExecState::Running);
        assert!(vm.step_limit_reached());
        assert_eq!(vm.executed_steps(), 7);
        assert_eq!(vm.trace_total(), 7);
        assert_eq!(vm.trace_events().len(), 4);
        assert_eq!(vm.trace_events()[0].step, 1);
        assert_eq!(vm.trace_events()[0].opcode, SPAWN);
    }
}
