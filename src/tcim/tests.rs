use super::exec::{logic_table, scalar_logic};
use super::planner::Planner;
use super::*;
use crate::core::{decode_balanced_i64, encode_balanced_i64, BANK_SIZE, H};
use crate::isa::{encode_instruction, AddrDesc, Instruction, Operand, QtyDesc, TargetDesc};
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
    assert!(planner
        .spawn(Absolute9(0), target, Absolute9(200), H)
        .is_ok());
}

const WIDTHS: [Width; 4] = [Width::W1, Width::W3, Width::W9, Width::W27];
const RW: Permissions = Permissions {
    read: true,
    write: true,
    exec: false,
};
const PC: i64 = -1000;
const BANK_EDGE: i64 = BANK_SIZE / 2 + 1;
const D: i64 = -1;
const EXTRA: i64 = 100;
const A: i64 = BANK_EDGE - 1;
const B: i64 = BANK_EDGE + 100;
const C: i64 = BANK_EDGE + 200;
const P: i64 = BANK_EDGE + 300;

fn map(memory: &mut Memory, start: i64, len: i64, perms: Permissions) {
    memory
        .add_region(MemoryRegion { start, len, perms })
        .unwrap();
}

fn memory() -> Memory {
    let mut memory = Memory::new();
    for (start, len) in [(-96, 96), (0, 196), (BANK_EDGE - 64, 64), (BANK_EDGE, 480)] {
        map(&mut memory, start, len, RW);
    }
    memory
}

fn addr(address: i64) -> Operand {
    Operand::Addr(AddrDesc::Absolute27(address))
}

fn qty(value: i16) -> Operand {
    Operand::Quantity(QtyDesc::Imm9(value))
}

fn step(mut memory: Memory, opcode: Opcode, width: Width, operands: Vec<Operand>) -> Vm {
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

fn vector(memory: Memory, opcode: Opcode, width: Width, addresses: &[i64], n: usize) -> Vm {
    let mut operands: Vec<_> = addresses.iter().copied().map(addr).collect();
    operands.push(qty(n as i16));
    step(memory, opcode, width, operands)
}

fn set(memory: &mut Memory, start: i64, width: Width, values: &[i64]) {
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

fn output(vm: &Vm, start: i64, width: Width, expected: &[i64]) {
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

fn fault(vm: &Vm, kind: FaultKind, detail: Option<FaultDetail>) {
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

fn wrap(value: i128, half: i64) -> i64 {
    let half = i128::from(half);
    ((value + half).rem_euclid(2 * half + 1) - half) as i64
}

fn commit_vector(memory: &mut Memory, instruction: &str, shared: bool) {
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
        plan.commit(MemoryAccess::Shared(memory));
    } else {
        plan.commit(MemoryAccess::Exclusive(memory));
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
    const COUNT: usize = 2 * ELEMENT_CHUNK + 5;
    let a: [i64; COUNT] = std::array::from_fn(|i| H - i as i64);
    let b: [i64; COUNT] = std::array::from_fn(|i| (i % 3) as i64 - 1);
    let start = BANK_EDGE - 153;
    let dest = start + 27 * (COUNT as i64 - 2) + 4;
    for shared in [false, true] {
        for (opcode, width, scale, rhs) in [
            ("SUM", Width::W1, 1, ""),
            ("DOT", Width::W27, H, ", [2000]"),
            ("TDOT", Width::W1, 1, ", [2000]"),
        ] {
            let mut memory = Memory::new();
            map(&mut memory, start, COUNT as i64 * 27, RW);
            set(&mut memory, start, Width::W27, &a);
            let mut expected = memory.read_trits(start.into(), COUNT * 27).unwrap();
            if !rhs.is_empty() {
                map(
                    &mut memory,
                    2000,
                    COUNT as i64 * i64::from(width.trits()),
                    RW,
                );
                set(&mut memory, 2000, width, &b.map(|value| value * scale));
            }
            let sum = a
                .iter()
                .zip(b)
                .map(|(&a, b)| {
                    i128::from(a) * i128::from(if rhs.is_empty() { 1 } else { b * scale })
                })
                .sum();
            let offset = (dest - start) as usize;
            expected[offset..offset + 27]
                .copy_from_slice(&encode_balanced_i64(wrap(sum, H), 27).unwrap());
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

#[test]
fn extended_results_at_every_width() {
    for width in WIDTHS {
        let h = width.half_bound();
        let a = [h, -h, h];
        let b = [h, 2.min(h), -1];
        let carry = [1, -1, 1];
        for n in [1, 3] {
            for opcode in [ADDO, SUBO, ADDC, SUBC, MULW, DIVR] {
                let mut memory = memory();
                set(&mut memory, A, width, &a);
                set(&mut memory, B, width, &b);
                set(&mut memory, C, Width::W1, &carry);
                let addresses = if matches!(opcode, ADDC | SUBC) {
                    &[D, EXTRA, A, B, C][..]
                } else {
                    &[D, EXTRA, A, B][..]
                };
                let vm = vector(memory, opcode, width, addresses, n);
                let (first, second): (Vec<_>, Vec<_>) = (0..n)
                    .map(|i| {
                        let (a, b, c) = (i128::from(a[i]), i128::from(b[i]), i128::from(carry[i]));
                        let x = match opcode {
                            ADDO => a + b,
                            SUBO => a - b,
                            ADDC => a + b + c,
                            SUBC => a - b + c,
                            MULW => a * b,
                            DIVR => return ((a / b) as i64, (a - b * (a / b)) as i64),
                            _ => unreachable!(),
                        };
                        let low = wrap(x, h);
                        (
                            low,
                            ((x - i128::from(low)) / (2 * i128::from(h) + 1)) as i64,
                        )
                    })
                    .unzip();
                let high_width = if matches!(opcode, MULW | DIVR) {
                    width
                } else {
                    Width::W1
                };
                output(&vm, D, width, &first);
                output(&vm, EXTRA, high_width, &second);
            }
        }
    }
}

#[test]
fn explicit_carries_chain_across_words_and_banks() {
    let width = Width::W27;
    for (low_op, high_op, sign) in [(ADDO, ADDC, 1), (SUBO, SUBC, -1)] {
        let mut memory = memory();
        set(&mut memory, A, width, &[sign * H; 3]);
        set(&mut memory, B, width, &[1, 0, 0]);
        let output = |i| D + i * i64::from(width.trits());
        let source = |base, i| base + i * i64::from(width.trits());
        let mut program = Vec::new();
        for i in 0..3 {
            let mut operands = vec![
                addr(output(i)),
                addr(EXTRA + i),
                addr(source(A, i)),
                addr(source(B, i)),
            ];
            let opcode = if i == 0 {
                low_op
            } else {
                operands.push(addr(EXTRA + i - 1));
                high_op
            };
            operands.push(qty(1));
            program.extend(encode_instruction(&Instruction {
                opcode,
                mode: Int(width),
                operands,
            }));
        }
        program.extend(encode_instruction(&Instruction {
            opcode: HALT,
            mode: Int(width),
            operands: vec![],
        }));
        memory
            .load_region(
                MemoryRegion {
                    start: PC,
                    len: program.len() as i64,
                    perms: Permissions {
                        exec: true,
                        ..Permissions::default()
                    },
                },
                &program,
            )
            .unwrap();
        let mut vm = Vm::new(memory, PC);
        assert_eq!(vm.run(), ExecState::Halted);
        for i in 0..3 {
            assert_eq!(vm.memory().read_int(output(i).into(), width), Ok(-sign * H));
            assert_eq!(vm.memory().read_trit((EXTRA + i).into()), Ok(sign as Trit));
        }
    }
}

#[test]
fn logic_tables_and_lut_snapshot_with_destination_inside_table() {
    let a = [-1, -1, -1, 0, 0, 0, 1, 1, 1];
    let b = [-1, 0, 1, -1, 0, 1, -1, 0, 1];
    for (opcode, expected) in [
        (NOT, [1, 1, 1, 0, 0, 0, -1, -1, -1]),
        (AND, [-1, -1, -1, -1, 0, 0, -1, 0, 1]),
        (OR, [-1, 0, 1, 0, 0, 1, 1, 1, 1]),
        (XOR, [1, -1, 0, -1, 0, 1, 0, 1, -1]),
    ] {
        for n in [1, 9] {
            let mut memory = memory();
            set(&mut memory, A, Width::W1, &a);
            set(&mut memory, B, Width::W1, &b);
            let addresses = if opcode == NOT {
                &[D, A][..]
            } else {
                &[D, A, B][..]
            };
            let vm = vector(memory, opcode, Width::W27, addresses, n);
            output(&vm, D, Width::W1, &expected[..n]);
        }
    }

    let mut table: [i64; 27] = std::array::from_fn(|i| ((i * i + i / 3) % 3) as i64 - 1);
    table[1] = 1;
    let mut indices = vec![0, 1];
    indices.extend(0..27);
    let a: Vec<_> = indices.iter().map(|i| i / 9 - 1).collect();
    let b: Vec<_> = indices.iter().map(|i| i / 3 % 3 - 1).collect();
    let c: Vec<_> = indices.iter().map(|i| i % 3 - 1).collect();
    let expected: Vec<_> = indices.iter().map(|&i| table[i as usize]).collect();
    for n in [1, indices.len()] {
        let mut memory = memory();
        set(&mut memory, A, Width::W1, &table);
        set(&mut memory, B, Width::W1, &a);
        set(&mut memory, C, Width::W1, &b);
        set(&mut memory, P, Width::W1, &c);
        let vm = vector(memory, LUT3, Width::W27, &[A + 1, A, B, C, P], n);
        output(&vm, A + 1, Width::W1, &expected[..n]);
    }
}

#[test]
fn shifts_and_reversal_follow_low_trit_first_order() {
    for width in WIDTHS {
        let w = width.trits() as usize;
        let digits: Vec<Trit> = (0..w).map(|i| [1, -1, 0, -1][i % 4]).collect();
        let original = decode_balanced_i64(&digits).unwrap();
        for opcode in [SHL, SHR, ROL, ROR, REV] {
            let shifts = [0, 1, w as i64, w as i64 + 1, H];
            let tested_shifts = if opcode == REV {
                &shifts[..1]
            } else {
                &shifts[..]
            };
            let trit_at = |i| {
                usize::try_from(i)
                    .ok()
                    .and_then(|i| digits.get(i))
                    .copied()
                    .unwrap_or(0)
            };
            for &k in tested_shifts {
                let expected: Vec<_> = (0..w)
                    .map(|i| match opcode {
                        SHL => trit_at(i as i64 - k),
                        SHR => trit_at(i as i64 + k),
                        ROL => digits[(i + w - (k % w as i64) as usize) % w],
                        ROR => digits[(i + (k % w as i64) as usize) % w],
                        REV => digits[w - i - 1],
                        _ => unreachable!(),
                    })
                    .collect();
                let value = decode_balanced_i64(&expected).unwrap();
                for n in [1, 2] {
                    let mut memory = memory();
                    set(&mut memory, A, width, &[original, -original]);
                    let mut operands = vec![addr(D), addr(A)];
                    if opcode != REV {
                        operands.push(Operand::Quantity(QtyDesc::Imm27(k)));
                    }
                    operands.push(qty(n as i16));
                    let vm = step(memory, opcode, width, operands);
                    output(&vm, D, width, &[value, -value][..n]);
                }
            }
        }
    }
}

#[test]
fn compare_equality_and_selection_use_their_mixed_widths() {
    for width in WIDTHS {
        let h = width.half_bound();
        for n in [1, 3] {
            for (opcode, expected) in [(CMP, [-1, 0, 1]), (EQ, [-1, 1, -1])] {
                let mut memory = memory();
                set(&mut memory, A, width, &[-h, h, h]);
                set(&mut memory, B, width, &[h, h, -h]);
                let vm = vector(memory, opcode, width, &[D, A, B], n);
                output(&vm, D, Width::W1, &expected[..n]);
            }
            let mut memory = memory();
            set(&mut memory, EXTRA, Width::W1, &[-1, 0, 1]);
            set(&mut memory, A, width, &[-h, h, 0]);
            set(&mut memory, B, width, &[0, -h, h]);
            set(&mut memory, C, width, &[h, 0, h]);
            let vm = vector(memory, SEL3, width, &[D, EXTRA, A, B, C], n);
            output(&vm, D, width, &[-h, -h, h][..n]);
        }
    }
}

#[test]
fn copy_uses_trit_counts_and_memmove_in_both_directions() {
    for base in [-2, BANK_EDGE - 2] {
        for (dst, src, count) in [(0, 1, 5), (1, 0, 5), (0, 0, 5), (5, 4, 1)] {
            let initial = [-1, 1, 0, -1, 1, 0];
            let mut expected = initial;
            expected.copy_within(src..src + count, dst);
            let mut memory = memory();
            set(&mut memory, base, Width::W1, &initial);
            let vm = vector(
                memory,
                COPY,
                Width::W27,
                &[base + dst as i64, base + src as i64],
                count,
            );
            output(&vm, base, Width::W1, &expected);
        }
    }
}

#[test]
fn reductions_write_one_word_after_reading_an_overlapping_vector() {
    for width in WIDTHS {
        let h = width.half_bound();
        let a = [h, h, h];
        for (opcode, b_width, b) in [
            (SUM, width, [1, 1, 1]),
            (DOT, width, [h, h, -h]),
            (TDOT, Width::W1, [1, 0, -1]),
        ] {
            for n in [1, 3] {
                let mut memory = memory();
                set(&mut memory, A, width, &a);
                set(&mut memory, B, b_width, &b);
                let destination = A + 1;
                let addresses = if opcode == SUM {
                    &[destination, A][..]
                } else {
                    &[destination, A, B][..]
                };
                let sum = (0..n).map(|i| i128::from(a[i]) * i128::from(b[i])).sum();
                let vm = vector(memory, opcode, width, addresses, n);
                output(&vm, destination, width, &[wrap(sum, h)]);
                let end = i128::from(destination) + i128::from(width.trits());
                assert_eq!(
                    vm.memory().read_trit(end),
                    Ok(1),
                    "only one output word is written"
                );
            }
        }
    }
}

#[test]
fn division_scans_for_the_first_zero_and_leaves_both_outputs_intact() {
    for width in WIDTHS {
        let h = width.half_bound();
        for opcode in [DIV, REM, DIVR] {
            let mut memory = memory();
            set(&mut memory, D, width, &[h, -h, h]);
            set(&mut memory, EXTRA, width, &[-h, h, -h]);
            set(&mut memory, A, width, &[-h, h, 0]);
            set(&mut memory, B, width, &[1, 0, 0]);
            let addresses = if opcode == DIVR {
                &[D, EXTRA, A, B][..]
            } else {
                &[D, A, B][..]
            };
            let vm = vector(memory, opcode, width, addresses, 3);
            fault(
                &vm,
                FaultKind::DivisionByZero,
                Some(FaultDetail::ElementIndex(1)),
            );
            for (start, values) in [(D, [h, -h, h]), (EXTRA, [-h, h, -h])] {
                let expected: Vec<_> = values
                    .into_iter()
                    .flat_map(|v| encode_balanced_i64(v, width.trits() as usize).unwrap())
                    .collect();
                assert_eq!(
                    vm.inspect_memory(start.into(), expected.len()),
                    Ok(expected)
                );
            }
        }
    }
}

#[test]
fn partial_aliases_fault_and_exact_aliases_use_old_element_values() {
    let width = Width::W27;
    for (opcode, addresses) in [
        (SIGN, &[A, A][..]),
        (CMP, &[A, A, B]),
        (EQ, &[A, A, B]),
        (ADDO, &[D, A, A, B]),
        (SUBC, &[D, A, A, B, C]),
        (SEL3, &[D, D, A, B, C]),
        (MULW, &[D, D + 1, A, B]),
        (DIVR, &[D, D, A, B]),
    ] {
        let mut memory = memory();
        set(&mut memory, D, width, &[1]);
        set(&mut memory, A, width, &[H]);
        let vm = vector(memory, opcode, width, addresses, 1);
        fault(&vm, FaultKind::IllegalOperand, None);
        assert_eq!(vm.memory().read_int(D.into(), width), Ok(1));
        assert_eq!(vm.memory().read_int(A.into(), width), Ok(H));
    }

    for (opcode, addresses, expected) in [
        (ADD, &[A, A, B][..], [-H, H]),
        (ADDC, &[A, C, A, B, C], [-H + 1, H - 1]),
    ] {
        let mut memory = memory();
        set(&mut memory, A, width, &[H, -H]);
        set(&mut memory, B, width, &[1, -1]);
        set(&mut memory, C, Width::W1, &[1, -1]);
        let vm = vector(memory, opcode, width, addresses, 2);
        output(&vm, A, width, &expected);
        if opcode == ADDC {
            output(&vm, C, Width::W1, &[1, -1]);
        }
    }

    let mut data = memory();
    set(&mut data, A, width, &[H, -H]);
    set(&mut data, B, width, &[-H, -H]);
    let square = i128::from(H) * i128::from(H);
    let low = wrap(square, H);
    let high = ((square - i128::from(low)) / (2 * i128::from(H) + 1)) as i64;
    let vm = vector(data, MULW, width, &[A, B, A, B], 2);
    output(&vm, A, width, &[-low, low]);
    output(&vm, B, width, &[-high, high]);

    let mut memory = memory();
    set(&mut memory, A, width, &[H]);
    set(&mut memory, B, width, &[1]);
    let vm = vector(memory, ADDO, width, &[D, D + 27, A, B], 1);
    output(&vm, D, width, &[-H]);
    output(&vm, D + 27, Width::W1, &[1]);
}

#[test]
fn sel3_checks_unselected_candidates_in_operand_order() {
    let mut memory = memory();
    let blocked = 800;
    map(&mut memory, blocked, 27, Permissions::default());
    set(&mut memory, D, Width::W27, &[-H]);
    set(&mut memory, EXTRA, Width::W1, &[-1]);
    set(&mut memory, A, Width::W27, &[H]);
    let vm = vector(memory, SEL3, Width::W27, &[D, EXTRA, A, blocked, H], 1);
    fault(
        &vm,
        FaultKind::AccessViolation,
        Some(FaultDetail::Address(blocked.into())),
    );
    assert_eq!(vm.memory().read_int(D.into(), Width::W27), Ok(-H));

    let vm = vector(self::memory(), SEL3, Width::W27, &[D, EXTRA, A, B, H], 1);
    fault(
        &vm,
        FaultKind::AddressOverflow,
        Some(FaultDetail::Address(i128::from(H) + 1)),
    );
}

#[test]
fn exact_alias_requires_both_permissions_and_inputs_may_overlap() {
    let mut data = memory();
    let write_only = -500;
    map(&mut data, write_only, 3, Permissions { read: false, ..RW });
    let vm = vector(data, NEG, Width::W3, &[write_only, write_only], 1);
    fault(
        &vm,
        FaultKind::AccessViolation,
        Some(FaultDetail::Address(write_only.into())),
    );
    assert_eq!(vm.inspect_memory(write_only.into(), 3), Ok(vec![0; 3]));

    let mut data = memory();
    data.write_trits(A.into(), &[-1, 0, 0, 1]).unwrap();
    let vm = vector(data, ADD, Width::W3, &[D, A, A + 1], 1);
    output(&vm, D, Width::W3, &[8]);
}
