use super::exec::scalar_logic;
use super::planner::Planner;
use super::*;
use crate::backend::{ScalarBackend, logic_table};
use crate::core::{BANK_SIZE, H, encode_balanced_i64};
use crate::isa::{AddrDesc, Instruction, Operand, QtyDesc, TargetDesc, encode_instruction};
use crate::memory::{MemoryRegion, Permissions};
use crate::vm::{ExecState, Fault, FaultDetail, FaultKind, Vm};
use Opcode::*;

// A full CID space cannot be allocated in a test. Exercise the same planner
// with its next ID at the boundary, including a simultaneously invalid Dcid.
#[test]
fn spawn_cid_exhaustion_is_checked_last() {
    use AddrDesc::Absolute9;
    let mut memory = Memory::new();
    memory
        .add_region(MemoryRegion {
            start: 0,
            len: 27,
            perms: RW,
        })
        .unwrap();
    let mut planner = Planner {
        memory: &mut memory,
        pc: 0,
        fp: 0,
        len: 42,
        read_banks: None,
        operation: Operation::None,
    };
    let target = TargetDesc::Addr(Absolute9(100));
    for (dest, kind) in [
        (30, FaultKind::UnmappedMemory),
        (0, FaultKind::IllegalOperand),
    ] {
        assert!(
            matches!(planner.spawn(Absolute9(dest), target, Absolute9(200), H+1), Err(fault) if fault.kind == kind)
        );
        assert!(matches!(planner.operation, Operation::None));
    }
    assert!(
        planner
            .spawn(Absolute9(0), target, Absolute9(200), H)
            .is_ok()
    );
}

pub(super) const WIDTHS: [Width; 4] = [Width::W1, Width::W3, Width::W9, Width::W27];
pub(super) const RW: Permissions = Permissions {
    read: true,
    write: true,
    exec: false,
};
pub(super) const PC: i64 = -1000;
pub(super) const BANK_EDGE: i64 = BANK_SIZE / 2 + 1;
pub(super) const D: i64 = -1;
pub(super) const EXTRA: i64 = 100;
pub(super) const A: i64 = BANK_EDGE - 1;
pub(super) const B: i64 = BANK_EDGE + 100;
pub(super) const C: i64 = BANK_EDGE + 200;
pub(super) const P: i64 = BANK_EDGE + 300;

pub(super) fn map(memory: &mut Memory, start: i64, len: i64, perms: Permissions) {
    memory
        .add_region(MemoryRegion { start, len, perms })
        .unwrap();
}

pub(super) fn memory() -> Memory {
    let mut memory = Memory::new();
    for (start, len) in [(-96, 96), (0, 196), (BANK_EDGE - 64, 64), (BANK_EDGE, 480)] {
        map(&mut memory, start, len, RW);
    }
    memory
}

pub(super) fn addr(address: i64) -> Operand {
    Operand::Addr(AddrDesc::Absolute27(address))
}

pub(super) fn qty(value: i16) -> Operand {
    Operand::Quantity(QtyDesc::Imm9(value))
}

pub(super) fn step(mut memory: Memory, opcode: Opcode, width: Width, operands: Vec<Operand>) -> Vm {
    let code = encode_instruction(&Instruction {
        opcode,
        mode: Int(width),
        operands,
    });
    memory
        .load_region(
            MemoryRegion {
                start: PC,
                len: code.len() as i64,
                perms: Permissions {
                    exec: true,
                    ..Permissions::default()
                },
            },
            &code,
        )
        .unwrap();
    let mut vm = Vm::new(memory, PC);
    if vm.step() == ExecState::Running {
        assert_eq!(vm.pc(), PC + code.len() as i64);
        assert_eq!(vm.fault(), None);
    }
    vm
}

pub(super) fn vector(
    memory: Memory,
    opcode: Opcode,
    width: Width,
    addresses: &[i64],
    n: usize,
) -> Vm {
    let mut operands: Vec<_> = addresses.iter().copied().map(addr).collect();
    operands.push(qty(n as i16));
    step(memory, opcode, width, operands)
}

pub(super) fn set(memory: &mut Memory, start: i64, width: Width, values: &[i64]) {
    for (i, &value) in values.iter().enumerate() {
        memory
            .write_int(
                i128::from(start) + i as i128 * i128::from(width.trits()),
                width,
                value,
            )
            .unwrap();
    }
}

pub(super) fn output(vm: &Vm, start: i64, width: Width, expected: &[i64]) {
    assert_eq!(vm.exec_state(), ExecState::Running, "{:?}", vm.fault());
    for (i, &value) in expected.iter().enumerate() {
        let address = start + i as i64 * i64::from(width.trits());
        assert_eq!(
            vm.memory().read_int(address.into(), width).unwrap(),
            value,
            "element {i} at {address}"
        );
    }
}

pub(super) fn fault(vm: &Vm, kind: FaultKind, detail: Option<FaultDetail>) {
    assert_eq!(vm.exec_state(), ExecState::Faulted);
    assert_eq!(vm.pc(), PC);
    assert_eq!(
        vm.fault(),
        Some(&Fault {
            kind,
            pc: PC,
            detail
        })
    );
}

pub(super) fn wrap(value: i128, half: i64) -> i64 {
    let half = i128::from(half);
    ((value + half).rem_euclid(2 * half + 1) - half) as i64
}

pub(super) fn commit_vector(memory: &mut Memory, instruction: &str, shared: bool) {
    let source = format!(".entry {PC}\n.segment code, {PC}, x\n{instruction}");
    let bytes = tasm::assemble_to_bytes(&source).unwrap();
    let program = crate::tef::TefProgram::from_bytes(&bytes).unwrap();
    let code = &program.segments[0];
    memory
        .load_region(
            MemoryRegion {
                start: code.address,
                len: code.memory_size,
                perms: code.perms,
            },
            &code.data,
        )
        .unwrap();
    let vm = Vm::new(Memory::new(), PC);
    let mut cache = DecodeCache::new();
    let plan = plan(memory, &mut cache, vm.controllers(), 0, shared).unwrap();
    if shared {
        plan.commit(MemoryAccess::Shared(memory), &ScalarBackend);
    } else {
        plan.commit(MemoryAccess::Exclusive(memory), &ScalarBackend);
    }
}

#[test]
fn packed_logic_tables_match_all_five_individual_digits() {
    for op in [AND, OR, XOR] {
        let table = logic_table(op);
        for (a, row) in table.iter().enumerate() {
            let lhs = core::unpack_5trits(a as u8).unwrap();
            for (b, &result) in row.iter().enumerate() {
                let rhs = core::unpack_5trits(b as u8).unwrap();
                assert_eq!(
                    core::unpack_5trits(result).unwrap(),
                    std::array::from_fn(|i| scalar_logic(op, lhs[i], rhs[i]))
                );
            }
        }
    }
}

#[test]
fn packed_operations_switch_phase_when_one_operand_crosses_a_bank() {
    let n = 405;
    let dst = BANK_EDGE - 103;
    let lhs = dst - BANK_SIZE - 25;
    for shared in [false, true] {
        for delta in [0, 1] {
            let src = lhs + delta;
            for op in [COPY, NOT, AND, OR, XOR, FILL] {
                let mut memory = Memory::new();
                let a: Vec<Trit> = (0..n).map(|i| ((i / 5 + i / 7) % 3) as Trit - 1).collect();
                let b: Vec<Trit> = (0..n).map(|i| ((i / 9 + i) % 3) as Trit - 1).collect();
                map(&mut memory, dst - 1, n as i64 + 2, RW);
                map(&mut memory, src, n as i64, RW);
                memory.write_trits_unchecked(src, &a);
                memory.write_trits_unchecked(dst, &b);
                memory.write_trit_unchecked(dst - 1, 1);
                memory.write_trit_unchecked(dst + n as i64, -1);
                let asm = match op {
                    COPY | NOT => format!("{op:?} [{dst}], [{src}], {n}"),
                    FILL => format!("FILL.1 [{dst}], 1, {n}"),
                    _ => format!("{op:?} [{dst}], [{src}], [{dst}], {n}"),
                };
                commit_vector(&mut memory, &asm, shared);
                let mut expected = vec![1];
                expected.extend((0..n).map(|i| match op {
                    COPY => a[i],
                    FILL => 1,
                    _ => scalar_logic(op, a[i], b[i]),
                }));
                expected.push(-1);
                assert_eq!(memory.read_trits_unchecked(dst - 1, n + 2), expected);
            }
        }
    }
}

#[test]
fn batched_copy_preserves_overlaps_across_unaligned_chunks() {
    const COUNT: usize = 3 * TRIT_CHUNK + 37;
    const GAP: usize = 41;
    let initial: [Trit; COUNT + GAP + 2] =
        std::array::from_fn(|i| ((i * i / 17 + i / 7) % 3) as Trit - 1);
    for shared in [false, true] {
        for base in [-73, BANK_EDGE - 119] {
            for (dst, src) in [(1, GAP + 1), (GAP + 1, 1)] {
                let mut memory = Memory::new();
                map(&mut memory, base, initial.len() as i64, RW);
                memory.write_trits(base.into(), &initial).unwrap();
                commit_vector(
                    &mut memory,
                    &format!(
                        "COPY [{}], [{}], {COUNT}",
                        base + dst as i64,
                        base + src as i64
                    ),
                    shared,
                );
                let mut expected = initial;
                expected.copy_within(src..src + COUNT, dst);
                assert_eq!(
                    memory.read_trits(base.into(), initial.len()).unwrap(),
                    expected
                );
            }
        }
    }
}

#[test]
fn batched_fill_tiles_elements_and_leaves_guard_trits() {
    let start = BANK_EDGE - 13;
    for shared in [false, true] {
        for width in WIDTHS {
            let w = width.trits() as usize;
            let count = 1080 / w + 3;
            let value = -width.half_bound() / 2 - 1;
            let mut expected = vec![1];
            expected.extend(encode_balanced_i64(value, w).unwrap().repeat(count));
            expected.push(-1);
            let mut memory = Memory::new();
            map(&mut memory, start - 1, expected.len() as i64, RW);
            memory.write_trit((start - 1).into(), 1).unwrap();
            memory
                .write_trit((start + (count * w) as i64).into(), -1)
                .unwrap();
            commit_vector(
                &mut memory,
                &format!("FILL.{w} [{start}], {value}, {count}"),
                shared,
            );
            assert_eq!(
                memory
                    .read_trits((start - 1).into(), expected.len())
                    .unwrap(),
                expected
            );
        }
    }
}

#[test]
fn batched_logic_keeps_aliases_and_the_original_lut_table() {
    const COUNT: usize = 2 * TRIT_CHUNK + 13;
    let a: [Trit; COUNT] = std::array::from_fn(|i| (i / 9 % 3) as Trit - 1);
    let b: [Trit; COUNT] = std::array::from_fn(|i| (i / 3 % 3) as Trit - 1);
    let c: [Trit; COUNT] = std::array::from_fn(|i| (i % 3) as Trit - 1);
    let table: [Trit; 27] = std::array::from_fn(|i| ((i + 1) % 3) as Trit - 1);
    let start = BANK_EDGE - 87;
    for shared in [false, true] {
        for (instruction, output, operation) in [
            (format!("NOT [{start}], [{start}], {COUNT}"), start, NOT),
            (
                format!("AND [-20000], [{start}], [-20000], {COUNT}"),
                -20000,
                AND,
            ),
            (
                format!("OR [{start}], [{start}], [-20000], {COUNT}"),
                start,
                OR,
            ),
            (
                format!("XOR [-20000], [{start}], [-20000], {COUNT}"),
                -20000,
                XOR,
            ),
            (
                format!(
                    "LUT3 [{start}], [{}], [{start}], [-20000], [-40000], {COUNT}",
                    start - 11
                ),
                start,
                LUT3,
            ),
        ] {
            let mut memory = Memory::new();
            map(&mut memory, start - 11, COUNT as i64 + 11, RW);
            for (address, data) in [(start, &a), (-20000, &b), (-40000, &c)] {
                if address != start {
                    map(&mut memory, address, COUNT as i64, RW);
                }
                memory.write_trits(address.into(), data).unwrap();
            }
            let mut lhs = a;
            if operation == LUT3 {
                memory.write_trits((start - 11).into(), &table).unwrap();
                lhs[..16].copy_from_slice(&table[11..]);
            }
            let expected: [Trit; COUNT] = std::array::from_fn(|i| match operation {
                NOT => core::trit_not(lhs[i]),
                AND => core::trit_and(lhs[i], b[i]),
                OR => core::trit_or(lhs[i], b[i]),
                XOR => core::trit_xor(lhs[i], b[i]),
                LUT3 => core::lut3(&table, lhs[i], b[i], c[i]),
                _ => unreachable!(),
            });
            commit_vector(&mut memory, &instruction, shared);
            assert_eq!(memory.read_trits(output.into(), COUNT).unwrap(), expected);
        }
    }
}

#[test]
fn batched_reductions_read_all_inputs_before_overlapping_write() {
    const COUNT: usize = 2 * INT_ELEMENT_CHUNK + 5;
    let a: [i64; COUNT] = std::array::from_fn(|i| H - i as i64);
    let b: [i64; COUNT] = std::array::from_fn(|i| (i % 3) as i64 - 1);
    let start = BANK_EDGE - 153;
    let dest = start + 27 * (COUNT as i64 - 2) + 4;
    const RHS: i64 = 30_000;
    for shared in [false, true] {
        for (opcode, width, scale, has_rhs) in [
            ("SUM", Width::W1, 1, false),
            ("DOT", Width::W27, H, true),
            ("TDOT", Width::W1, 1, true),
        ] {
            let mut memory = Memory::new();
            map(&mut memory, start, COUNT as i64 * 27, RW);
            set(&mut memory, start, Width::W27, &a);
            let mut expected = memory.read_trits(start.into(), COUNT * 27).unwrap();
            if has_rhs {
                map(
                    &mut memory,
                    RHS,
                    COUNT as i64 * i64::from(width.trits()),
                    RW,
                );
                set(&mut memory, RHS, width, &b.map(|value| value * scale));
            }
            let sum = a
                .iter()
                .zip(b)
                .map(|(&a, b)| i128::from(a) * i128::from(if has_rhs { b * scale } else { 1 }))
                .sum();
            let offset = (dest - start) as usize;
            expected[offset..offset + 27]
                .copy_from_slice(&encode_balanced_i64(wrap(sum, H), 27).unwrap());
            let rhs = if has_rhs {
                format!(", [{RHS}]")
            } else {
                String::new()
            };
            commit_vector(
                &mut memory,
                &format!("{opcode}.27 [{dest}], [{start}]{rhs}, {COUNT}"),
                shared,
            );
            assert_eq!(
                memory.read_trits(start.into(), COUNT * 27).unwrap(),
                expected
            );
        }
    }
}

#[test]
fn fill_and_integer_arithmetic_at_every_width() {
    for width in WIDTHS {
        let h = width.half_bound();
        let a = [-h, 0, h];
        let b = [2.min(h), -1, h];
        for n in [1, 3] {
            let vm = step(
                memory(),
                FILL,
                width,
                vec![addr(D), Operand::Immediate(-h), qty(n as i16)],
            );
            output(&vm, D, width, &[-h; 3][..n]);
            assert_eq!(
                vm.memory()
                    .read_int(i128::from(D) + n as i128 * i128::from(width.trits()), width),
                Ok(0)
            );

            for opcode in [ADD, SUB, MUL, DIV, REM, NEG, ABS, SIGN] {
                let mut memory = memory();
                set(&mut memory, A, width, &a);
                set(&mut memory, B, width, &b);
                let addresses = if matches!(opcode, NEG | ABS | SIGN) {
                    &[D, A][..]
                } else {
                    &[D, A, B][..]
                };
                let vm = vector(memory, opcode, width, addresses, n);
                let expected: Vec<_> = (0..n)
                    .map(|i| {
                        let (a, b) = (i128::from(a[i]), i128::from(b[i]));
                        match opcode {
                            ADD => wrap(a + b, h),
                            SUB => wrap(a - b, h),
                            MUL => wrap(a * b, h),
                            DIV => (a / b) as i64,
                            REM => (a - b * (a / b)) as i64,
                            NEG => -a as i64,
                            ABS => a.abs() as i64,
                            SIGN => a.signum() as i64,
                            _ => unreachable!(),
                        }
                    })
                    .collect();
                output(
                    &vm,
                    D,
                    if opcode == SIGN { Width::W1 } else { width },
                    &expected,
                );
            }
        }
    }
}
