use super::*;
use crate::core::{Width, encode_balanced_i64};
use crate::isa::{AddrDesc, Instruction, Opcode, Operand, QtyDesc, TargetDesc, encode_instruction};
use crate::memory::{MemoryRegion, Permissions};
use AddrDesc::*;
use Opcode::*;
use Operand::{Addr, Immediate, Quantity, Target};

pub(super) const PC: i64 = 2000;
pub(super) const X: Permissions = Permissions {
    read: false,
    write: false,
    exec: true,
};
pub(super) const RW: Permissions = Permissions {
    read: true,
    write: true,
    exec: false,
};
pub(super) const RWX: Permissions = Permissions { exec: true, ..RW };
pub(super) const W: Permissions = Permissions {
    read: false,
    write: true,
    exec: false,
};
pub(super) const R: Permissions = Permissions {
    read: true,
    write: false,
    exec: false,
};

pub(super) fn load(memory: &mut Memory, start: i64, len: i64, perms: Permissions, data: &[Trit]) {
    memory
        .load_region(MemoryRegion { start, len, perms }, data)
        .unwrap();
}

pub(super) fn code(opcode: Opcode, width: Width, operands: Vec<Operand>) -> Vec<Trit> {
    encode_instruction(&Instruction {
        opcode,
        mode: crate::isa::InstructionMode::Int(width),
        operands,
    })
}

pub(super) fn system(opcode: Opcode) -> Vec<Trit> {
    code(opcode, Width::W27, vec![])
}

pub(super) fn execute(mut memory: Memory, code: &[Trit], pc: i64) -> Vm {
    load(&mut memory, pc, code.len() as i64, X, code);
    let mut vm = Vm::new(memory, pc);
    vm.step();
    vm
}

pub(super) fn at_upper_bound(memory: Memory, code: &[Trit]) -> Vm {
    execute(memory, code, H + 1 - code.len() as i64)
}

pub(super) fn target(desc: AddrDesc) -> Operand {
    Target(TargetDesc::Addr(desc))
}

pub(super) fn assert_fault(vm: &mut Vm, pc: i64, kind: FaultKind, detail: Option<FaultDetail>) {
    let expected = Fault { kind, pc, detail };
    assert_eq!(vm.exec_state(), ExecState::Faulted);
    assert_eq!(vm.pc(), pc);
    assert_eq!(vm.fault(), Some(&expected));
    assert_eq!(vm.step(), ExecState::Faulted);
    assert_eq!(vm.run(), ExecState::Faulted);
    assert_eq!(vm.pc(), pc);
    assert_eq!(vm.fault(), Some(&expected));
}

pub(super) fn address_fault(vm: &mut Vm, pc: i64, kind: FaultKind, address: i128) {
    assert_fault(vm, pc, kind, Some(FaultDetail::Address(address)));
}

#[test]
fn controller_steps_runs_and_stays_stopped() {
    assert_eq!(
        [
            ExecState::Faulted.to_trit(),
            ExecState::Halted.to_trit(),
            ExecState::Running.to_trit()
        ],
        [-1, 0, 1]
    );
    let first = system(NOP);
    let next_pc = -2 + first.len() as i64;
    let program = [first, system(NOP), system(HALT)].concat();
    let halt_pc = -2 + (program.len() - system(HALT).len()) as i64;
    let mut memory = Memory::new();
    load(&mut memory, -2, 2, X, &program[..2]);
    load(&mut memory, 0, program.len() as i64 - 2, X, &program[2..]);
    let mut vm = Vm::new(memory, -2);
    assert_eq!(vm.exec_state(), ExecState::Running);
    assert_eq!(vm.fault(), None);
    assert_eq!(vm.step(), ExecState::Running);
    assert_eq!(vm.pc(), next_pc);
    assert_eq!(vm.run(), ExecState::Halted);
    assert_eq!(vm.pc(), halt_pc);
    assert_eq!(vm.fault(), None);
    assert_eq!(vm.step(), ExecState::Halted);
    assert_eq!(vm.pc(), halt_pc);
}

#[test]
fn fetch_distinguishes_invalid_fields_from_mapping_permission_and_bounds() {
    let reserved_opcode = encode_balanced_i64(2 - 40, 4).unwrap();
    let mut vm = execute(Memory::new(), &reserved_opcode, PC);
    assert_fault(&mut vm, PC, FaultKind::IllegalInstruction, None);

    let mut nop = system(NOP);
    nop[4] = 1; // NOP cannot use width mode 1.
    let mut vm = execute(Memory::new(), &nop, PC);
    assert_fault(&mut vm, PC, FaultKind::IllegalInstruction, None);

    let mut jmp = code(JMP, Width::W27, vec![target(Absolute9(0))]);
    jmp.truncate(6);
    jmp.extend([1, 1, 0, 0]); // next is forbidden for JMP.
    let mut vm = execute(Memory::new(), &jmp, PC);
    assert_fault(&mut vm, PC, FaultKind::IllegalInstruction, None);

    let nop = system(NOP);
    let mut vm = execute(Memory::new(), &nop[..5], PC);
    address_fault(&mut vm, PC, FaultKind::UnmappedMemory, i128::from(PC + 5));

    let mut memory = Memory::new();
    load(&mut memory, PC, 5, X, &nop[..5]);
    load(&mut memory, PC + 5, 1, R, &nop[5..]);
    let mut vm = Vm::new(memory, PC);
    vm.step();
    address_fault(&mut vm, PC, FaultKind::AccessViolation, i128::from(PC + 5));

    let pc = H - 4;
    let mut vm = execute(Memory::new(), &nop[..4], pc);
    address_fault(&mut vm, pc, FaultKind::AddressOverflow, i128::from(H) + 1);

    let pc = i64::MIN;
    let mut vm = Vm::new(Memory::new(), pc);
    vm.step();
    address_fault(&mut vm, pc, FaultKind::AddressOverflow, i128::from(pc));
}

#[test]
fn all_address_and_quantity_forms_resolve_from_instruction_start() {
    let d = -2;
    let ptr = 80;
    let count = 120;
    let count_ptr = 160;
    for desc in [
        Absolute27(d),
        Absolute9(d as i16),
        PcRelative27(d - PC),
        PcRelative9((d - PC) as i16),
        IndirectAbsolute27(ptr),
        IndirectAbsolute9(ptr as i16),
        IndirectPcRelative27(ptr - PC),
        IndirectPcRelative9((ptr - PC) as i16),
    ] {
        for qty in [
            QtyDesc::Imm9(2),
            QtyDesc::Imm27(2),
            QtyDesc::Indirect(Absolute27(count)),
            QtyDesc::Indirect(IndirectPcRelative9((count_ptr - PC) as i16)),
        ] {
            let mut memory = Memory::new();
            load(&mut memory, -4, 12, RW, &[]);
            load(
                &mut memory,
                ptr,
                27,
                R,
                &encode_balanced_i64(d, 27).unwrap(),
            );
            load(
                &mut memory,
                count,
                27,
                R,
                &encode_balanced_i64(2, 27).unwrap(),
            );
            load(
                &mut memory,
                count_ptr,
                27,
                R,
                &encode_balanced_i64(count, 27).unwrap(),
            );
            let fill = code(
                FILL,
                Width::W3,
                vec![Addr(desc), Immediate(-5), Quantity(qty)],
            );
            let vm = execute(memory, &fill, PC);
            assert_eq!(vm.exec_state(), ExecState::Running, "{desc:?} {qty:?}");
            assert_eq!(vm.memory().read_int(d.into(), Width::W3), Ok(-5));
            assert_eq!(vm.memory().read_int((d + 3).into(), Width::W3), Ok(-5));
            assert_eq!(vm.memory().read_trit((d + 6).into()), Ok(0));
        }
    }
}

#[test]
fn indirect_addresses_and_quantities_are_fixed_before_overlapping_writes() {
    let mut memory = Memory::new();
    load(&mut memory, -4, 96, RW, &[]);
    memory.write_int(0, Width::W27, -1).unwrap();
    memory.write_int(27, Width::W27, 2).unwrap();
    let fill = code(
        FILL,
        Width::W27,
        vec![
            Addr(IndirectAbsolute9(0)),
            Immediate(19),
            Quantity(QtyDesc::Indirect(Absolute9(27))),
        ],
    );
    let vm = execute(memory, &fill, PC);
    assert_eq!(vm.exec_state(), ExecState::Running);
    assert_eq!(vm.memory().read_int(-1, Width::W27), Ok(19));
    assert_eq!(vm.memory().read_int(26, Width::W27), Ok(19));
    assert_ne!(vm.memory().read_int(0, Width::W27), Ok(-1));
    assert_ne!(vm.memory().read_int(27, Width::W27), Ok(2));

    let mut memory = Memory::new();
    load(&mut memory, -2, 32, RW, &[]);
    memory.write_int(-2, Width::W27, 2).unwrap();
    let shl = code(
        SHL,
        Width::W3,
        vec![
            Addr(Absolute9(-2)),
            Addr(Absolute9(-2)),
            Quantity(QtyDesc::Indirect(Absolute9(-2))),
            Quantity(QtyDesc::Indirect(Absolute9(-2))),
        ],
    );
    let vm = execute(memory, &shl, PC);
    assert_eq!(vm.exec_state(), ExecState::Running);
    assert_eq!(vm.memory().read_int(-2, Width::W3), Ok(-9));
    assert_eq!(vm.memory().read_int(1, Width::W3), Ok(0));
}

#[test]
fn ordinary_faults_follow_descriptor_quantity_access_overlap_arithmetic_and_pc_order() {
    let count = Quantity(QtyDesc::Imm9(1));
    let d = Addr(Absolute9(0));
    let a = Addr(Absolute9(30));
    let b = Addr(Absolute9(60));
    let mut vm = execute(
        Memory::new(),
        &code(
            ADD,
            Width::W27,
            vec![
                Addr(IndirectAbsolute9(90)),
                Addr(IndirectAbsolute9(120)),
                b,
                count,
            ],
        ),
        PC,
    );
    address_fault(&mut vm, PC, FaultKind::UnmappedMemory, 90);

    let negative = Quantity(QtyDesc::Imm9(-1));
    let mut vm = execute(
        Memory::new(),
        &code(
            SHL,
            Width::W27,
            vec![d, a, negative, Quantity(QtyDesc::Indirect(Absolute9(90)))],
        ),
        PC,
    );
    address_fault(&mut vm, PC, FaultKind::UnmappedMemory, 90);

    for (opcode, operands) in [
        (FILL, vec![d, Immediate(1), Quantity(QtyDesc::Imm9(0))]),
        (SHR, vec![d, a, negative, count]),
        (ROL, vec![d, a, count, negative]),
        (ROR, vec![d, a, negative, negative]),
    ] {
        let mut vm = execute(Memory::new(), &code(opcode, Width::W27, operands), PC);
        assert_fault(&mut vm, PC, FaultKind::IllegalOperand, None);
    }

    let mut memory = Memory::new();
    load(&mut memory, 0, 27, R, &[]);
    let mut vm = execute(memory, &code(ADD, Width::W27, vec![d, a, b, count]), PC);
    address_fault(&mut vm, PC, FaultKind::AccessViolation, 0);

    let mut memory = Memory::new();
    load(&mut memory, 0, 56, RW, &[]);
    load(&mut memory, 60, 27, W, &[]);
    let overlapping = Addr(Absolute9(1));
    let mut vm = execute(
        memory,
        &code(DIV, Width::W27, vec![d, overlapping, b, count]),
        PC,
    );
    address_fault(&mut vm, PC, FaultKind::AccessViolation, 60);

    let mut memory = Memory::new();
    load(&mut memory, 0, 100, RW, &[]);
    let mut vm = execute(
        memory,
        &code(DIV, Width::W27, vec![d, overlapping, b, count]),
        PC,
    );
    assert_fault(&mut vm, PC, FaultKind::IllegalOperand, None);

    let mut memory = Memory::new();
    load(&mut memory, 0, 100, RW, &[]);
    let div = code(DIV, Width::W27, vec![d, a, b, count]);
    let mut vm = at_upper_bound(memory, &div);
    assert_fault(
        &mut vm,
        H + 1 - div.len() as i64,
        FaultKind::DivisionByZero,
        Some(FaultDetail::ElementIndex(0)),
    );

    let mut memory = Memory::new();
    load(&mut memory, 0, 5, RW, &[]);
    load(&mut memory, 30, 6, RW, &[]);
    load(&mut memory, 60, 5, RW, &[]);
    let div = code(DIV, Width::W3, vec![d, a, b, Quantity(QtyDesc::Imm9(2))]);
    let mut vm = execute(memory, &div, PC);
    address_fault(&mut vm, PC, FaultKind::UnmappedMemory, 5);

    let mut memory = Memory::new();
    load(&mut memory, 0, 6, RW, &[]);
    load(&mut memory, 30, 6, RW, &[]);
    load(&mut memory, 60, 5, RW, &[]);
    let mut vm = execute(memory, &div, PC);
    address_fault(&mut vm, PC, FaultKind::UnmappedMemory, 65);

    let fill = code(
        FILL,
        Width::W27,
        vec![d, Immediate(1), Quantity(QtyDesc::Imm27(H))],
    );
    let mut vm = execute(Memory::new(), &fill, PC);
    address_fault(&mut vm, PC, FaultKind::AddressOverflow, i128::from(H) + 1);
}

#[test]
fn pc_relative_overflow_preserves_the_full_mathematical_address() {
    let high = code(JMP, Width::W27, vec![target(IndirectPcRelative27(H))]);
    let mut vm = execute(Memory::new(), &high, PC);
    address_fault(
        &mut vm,
        PC,
        FaultKind::AddressOverflow,
        i128::from(PC) + i128::from(H),
    );

    let low = code(JMP, Width::W27, vec![target(PcRelative9(-1))]);
    let mut vm = execute(Memory::new(), &low, -H);
    address_fault(&mut vm, -H, FaultKind::AddressOverflow, -i128::from(H) - 1);
}
