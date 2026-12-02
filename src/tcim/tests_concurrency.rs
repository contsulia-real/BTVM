use super::tests::*;
use super::*;
use crate::core::{H, decode_balanced_i64, encode_balanced_i64};
use crate::isa::{Instruction, Operand, QtyDesc, encode_instruction};
use crate::memory::{MemoryRegion, Permissions};
use crate::vm::{ExecState, FaultDetail, FaultKind, Vm};
use Opcode::*;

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
