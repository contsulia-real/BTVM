use super::*;
use crate::core::H;
use crate::memory::{Memory, MemoryError, MemoryRegion, Permissions};

fn decode_slice(trits: &[Trit]) -> Result<(Instruction, usize), DecodeError<(usize, usize)>> {
    let mut cursor = 0;
    decode_instruction(&mut |n| {
        let field = trits.get(cursor..cursor + n).ok_or((cursor, n))?;
        cursor += n;
        Ok(field.to_vec())
    })
}

fn header(id: u8, mode: i64) -> Vec<Trit> {
    let mut trits = encode_balanced_i64(i64::from(id) - 40, 4).unwrap();
    trits.extend(encode_balanced_i64(mode, 2).unwrap());
    trits
}

fn address_forms() -> [AddrDesc; 8] {
    [
        AddrDesc::Absolute27(2),
        AddrDesc::Absolute9(2),
        AddrDesc::PcRelative27(-2),
        AddrDesc::PcRelative9(-2),
        AddrDesc::IndirectAbsolute27(-9_841),
        AddrDesc::IndirectAbsolute9(-9_841),
        AddrDesc::IndirectPcRelative27(9_841),
        AddrDesc::IndirectPcRelative9(9_841),
    ]
}

#[test]
fn opcode_table_matches_the_specification_and_round_trips_all_modes() {
    use OpcodeGroup::*;
    let groups = [
        (Data, 0, "FILL:AIQ COPY:aaQ"),
        (
            Arithmetic,
            9,
            "ADD:AAAQ SUB:AAAQ MUL:AAAQ DIV:AAAQ REM:AAAQ NEG:AAQ ABS:AAQ SIGN:AAQ",
        ),
        (
            ExtendedPrecision,
            18,
            "ADDO:AAAAQ SUBO:AAAAQ ADDC:AAAAAQ SUBC:AAAAAQ MULW:AAAAQ DIVR:AAAAQ",
        ),
        (Logic, 27, "NOT:aaQ AND:aaaQ OR:aaaQ XOR:aaaQ LUT3:aaaaaQ"),
        (Shift, 36, "SHL:AAQQ SHR:AAQQ ROL:AAQQ ROR:AAQQ REV:AAQ"),
        (Relation, 45, "CMP:AAAQ EQ:AAAQ SEL3:AAAAAQ"),
        (Reduction, 54, "SUM:AAQ DOT:AAAQ TDOT:AAAQ"),
        (
            ControlFlow,
            63,
            "JMP:j JAL:aj BR3:attt BRS:ATTT BRCMP:AATTT",
        ),
        (System, 72, "NOP: HALT: TRAP:i SYSCALL:aa"),
    ];
    let mut checked = 0;
    let addresses = address_forms();
    for (group, first_id, entries) in groups {
        for (offset, entry) in entries.split_whitespace().enumerate() {
            let (mnemonic, signature) = entry.split_once(':').unwrap();
            let id = first_id + offset as u8;
            let opcode = Opcode::from_id(id).unwrap();
            let spec = opcode.spec();
            let has_width = signature.contains('A');
            assert_eq!(
                (
                    spec.opcode,
                    spec.id,
                    spec.group,
                    spec.mnemonic,
                    spec.has_width
                ),
                (opcode, id, group, mnemonic, has_width)
            );
            assert_eq!(spec.operands.len(), signature.len());
            assert_eq!(&OPCODE_SPECS[checked], spec);
            checked += 1;
            for (mode, width) in [Width::W27, Width::W1, Width::W3, Width::W9]
                .into_iter()
                .enumerate()
            {
                if mode != 0 && !has_width {
                    continue;
                }
                let mut expected = header(id, mode as i64);
                let mut operands = Vec::new();
                for (i, field) in signature.bytes().enumerate() {
                    let addr = addresses[i];
                    let (kind, operand) = match field {
                        b'A' | b'a' => {
                            encode_address(&mut expected, addr);
                            (A, Operand::Addr(addr))
                        }
                        b'Q' => {
                            expected.push(-1);
                            expected.extend(encode_balanced_i64((i + 1) as i64, 9).unwrap());
                            (Q, Operand::Quantity(QtyDesc::Imm9((i + 1) as i16)))
                        }
                        b'j' => {
                            encode_address(&mut expected, addr);
                            (TGT, Operand::Target(TargetDesc::Addr(addr)))
                        }
                        b'T' | b't' => {
                            expected.extend([1, 1, 0, 0]);
                            (BRANCH_TGT, Operand::Target(TargetDesc::Next))
                        }
                        b'I' | b'i' => {
                            let field_width = if field == b'I' { width } else { Width::W27 };
                            expected.extend(vec![-1; field_width.trits() as usize]);
                            let kind = if field == b'I' { IW } else { I27 };
                            (kind, Operand::Immediate(-field_width.half_bound()))
                        }
                        _ => unreachable!(),
                    };
                    assert_eq!(spec.operands[i], kind);
                    operands.push(operand);
                }
                let instruction = Instruction {
                    opcode,
                    mode: InstructionMode::Int(width),
                    operands,
                };
                assert_eq!(encode_instruction(&instruction), expected);
                assert!((MIN_INSTRUCTION_TRITS..=MAX_INSTRUCTION_TRITS).contains(&expected.len()));
                let length = expected.len();
                expected.push(0);
                assert_eq!(decode_slice(&expected), Ok((instruction, length)));
            }
        }
    }
    assert_eq!(checked, 41);
}

#[test]
fn descriptor_tags_and_widths_round_trip_without_canonicalization() {
    for (i, addr) in address_forms().into_iter().enumerate() {
        let (tag, width, value) = [
            (-4, 27, 2),
            (-3, 9, 2),
            (-2, 27, -2),
            (-1, 9, -2),
            (0, 27, -9_841),
            (1, 9, -9_841),
            (2, 27, 9_841),
            (3, 9, 9_841),
        ][i];
        let mut addr_fields = encode_balanced_i64(tag, 2).unwrap();
        addr_fields.extend(encode_balanced_i64(value, width).unwrap());

        let jump = Instruction {
            opcode: Opcode::JMP,
            mode: InstructionMode::Int(Width::W27),
            operands: vec![Operand::Target(TargetDesc::Addr(addr))],
        };
        let mut expected = header(63, 0);
        expected.extend_from_slice(&addr_fields);
        assert_eq!(encode_instruction(&jump), expected);
        assert_eq!(decode_slice(&expected), Ok((jump, expected.len())));

        for (qty, mark, imm) in [
            (QtyDesc::Imm9(9_841), -1, Some((9_841, 9))),
            (QtyDesc::Imm27(9_841), 1, Some((9_841, 27))),
            (QtyDesc::Imm27(H), 1, Some((H, 27))),
            (QtyDesc::Indirect(addr), 0, None),
        ] {
            let fill = Instruction {
                opcode: Opcode::FILL,
                mode: InstructionMode::Int(Width::W1),
                operands: vec![
                    Operand::Addr(addr),
                    Operand::Immediate(1),
                    Operand::Quantity(qty),
                ],
            };
            let mut expected = header(0, 1);
            expected.extend_from_slice(&addr_fields);
            expected.extend([1, mark]);
            if let Some((value, width)) = imm {
                expected.extend(encode_balanced_i64(value, width).unwrap());
            } else {
                expected.extend_from_slice(&addr_fields);
            }
            assert_eq!(encode_instruction(&fill), expected);
            assert_eq!(decode_slice(&expected), Ok((fill, expected.len())));
        }
    }
}

#[test]
fn reserved_opcodes_and_illegal_modes_are_rejected() {
    let mut reserved = 0;
    for id in 0..=80 {
        if !OPCODE_SPECS.iter().any(|spec| spec.id == id) {
            let mut trits = header(id, 0);
            trits.truncate(4);
            assert_eq!(decode_slice(&trits), Err(DecodeError::IllegalInstruction));
            reserved += 1;
        }
    }
    assert_eq!(reserved, 38);
    assert_eq!(Opcode::from_id(CONCURRENCY_OPCODE_ID), None);
    assert_eq!(Opcode::from_id(80), None);
    for spec in OPCODE_SPECS.iter().filter(|spec| spec.subop.is_none()) {
        for mode in -4..=4 {
            if !(0..=3).contains(&mode) || (!spec.has_width && mode != 0) {
                assert_eq!(
                    decode_slice(&header(spec.id, mode)),
                    Err(DecodeError::IllegalInstruction)
                );
            }
        }
    }
}

#[test]
fn float_subopcodes_match_the_wire_format_in_both_modes() {
    let signatures = [
        ("FADD", 3),
        ("FSUB", 3),
        ("FMUL", 3),
        ("FDIV", 3),
        ("FNEG", 2),
        ("FABS", 2),
        ("FSQRT", 2),
        ("FCMP", 4),
        ("FCLASS", 2),
        ("ITOF", 2),
        ("FTOI", 2),
        ("FCVT", 2),
    ];
    let specs = OPCODE_SPECS
        .iter()
        .filter(|spec| spec.group == OpcodeGroup::Float);
    assert_eq!(specs.clone().count(), signatures.len());
    for (subop, (spec, (mnemonic, addresses))) in specs.zip(signatures).enumerate() {
        assert_eq!(
            (spec.id, spec.subop, spec.mnemonic),
            (78, Some(subop as u8), mnemonic)
        );
        assert_eq!(spec.operands[..addresses], vec![A; addresses]);
        assert_eq!(&spec.operands[addresses..], &[Q]);
        for (mode, format) in [FloatFormat::Float27, FloatFormat::Float54]
            .into_iter()
            .enumerate()
        {
            let mut expected = header(78, mode as i64);
            expected.extend(encode_balanced_i64(subop as i64, 3).unwrap());
            for _ in 0..addresses {
                expected.extend([-1; 29]); // Absolute27(-H)
            }
            expected.extend([0, -1, -1]);
            expected.extend([1; 27]); // Indirect(Absolute27(H))
            let mut operands = vec![Operand::Addr(AddrDesc::Absolute27(-H)); addresses];
            operands.push(Operand::Quantity(QtyDesc::Indirect(AddrDesc::Absolute27(
                H,
            ))));
            let instruction = Instruction {
                opcode: spec.opcode,
                mode: InstructionMode::Float(format),
                operands,
            };
            assert_eq!(encode_instruction(&instruction), expected);
            assert_eq!(
                decode_slice(&expected),
                Ok((instruction, 9 + addresses * 29 + 30))
            );
            for (end, cursor, width) in [(4, 4, 2), (6, 6, 3), (9, 9, 2)] {
                assert_eq!(
                    decode_slice(&expected[..end]),
                    Err(DecodeError::Fetch((cursor, width)))
                );
            }
        }
    }
    assert_eq!(9 + 4 * 29 + 30, 155);
    assert_eq!(MAX_INSTRUCTION_TRITS, 193);
}

#[test]
fn float_header_rejects_each_invalid_field_before_fetching_the_next() {
    for mode in (-4..=4).filter(|mode| !matches!(mode, 0 | 1)) {
        assert_eq!(
            decode_slice(&header(78, mode)),
            Err(DecodeError::IllegalInstruction)
        );
    }
    for mode in [0, 1] {
        for subop in (-13..=13).filter(|subop| !(0..=11).contains(subop)) {
            let mut trits = header(78, mode);
            trits.extend(encode_balanced_i64(subop, 3).unwrap());
            assert_eq!(decode_slice(&trits), Err(DecodeError::IllegalInstruction));
        }
    }
}

#[test]
fn concurrency_instructions_match_the_wire_format_and_fetch_fields_in_order() {
    use Opcode::*;
    let signatures: &[(Opcode, &str, &[OperandKind], usize)] = &[
        (CAS, "CAS", &[A, A, A, A, A], 154),
        (XCHG, "XCHG", &[A, A, A], 96),
        (SPAWN, "SPAWN", &[A, TGT, A], 96),
        (JOIN, "JOIN", &[A, A], 67),
        (CID, "CID", &[A], 38),
        (YIELD, "YIELD", &[], 9),
        (GETFP, "GETFP", &[A], 38),
        (SETFP, "SETFP", &[A], 38),
    ];
    let addresses = [
        (AddrDesc::Absolute27(-H), -4, -H),
        (AddrDesc::PcRelative27(9), -2, 9),
        (AddrDesc::IndirectAbsolute27(11), 0, 11),
        (AddrDesc::IndirectPcRelative27(-12), 2, -12),
        (AddrDesc::Absolute27(H), -4, H),
    ];
    assert_eq!(OPCODE_SPECS.len(), 61);
    assert_eq!(
        OPCODE_SPECS
            .iter()
            .filter(|spec| spec.group == OpcodeGroup::Concurrency)
            .count(),
        signatures.len()
    );
    for (subop, &(opcode, mnemonic, kinds, len)) in signatures.iter().enumerate() {
        assert_eq!(
            *opcode.spec(),
            OpcodeSpec {
                opcode,
                mnemonic,
                id: 79,
                group: OpcodeGroup::Concurrency,
                has_width: false,
                subop: Some(subop as u8),
                operands: kinds,
            }
        );
        let mut expected = vec![0, 1, 1, 1, 0, 0]; // Opcode +39, Mode 0
        expected.extend(encode_balanced_i64(subop as i64, 3).unwrap());
        let mut operands = Vec::new();
        let mut widths = vec![4, 2, 3];
        for (&kind, (addr, tag, value)) in kinds.iter().zip(addresses) {
            expected.extend(encode_balanced_i64(tag, 2).unwrap());
            expected.extend(encode_balanced_i64(value, 27).unwrap());
            widths.extend([2, 27]);
            operands.push(if kind == TGT {
                Operand::Target(TargetDesc::Addr(addr))
            } else {
                Operand::Addr(addr)
            });
        }
        let instruction = Instruction {
            opcode,
            mode: InstructionMode::Int(Width::W27),
            operands,
        };
        assert_eq!(encode_instruction(&instruction), expected);
        assert_eq!(decode_slice(&expected), Ok((instruction, len)));
        let mut cursor = 0;
        for width in widths {
            assert_eq!(
                decode_slice(&expected[..cursor + width - 1]),
                Err(DecodeError::Fetch((cursor, width)))
            );
            cursor += width;
        }
    }
}

#[test]
fn concurrency_decoder_rejects_illegal_mode_subop_and_spawn_next() {
    for mode in (-4..=4).filter(|&mode| mode != 0) {
        assert_eq!(
            decode_slice(&header(CONCURRENCY_OPCODE_ID, mode)),
            Err(DecodeError::IllegalInstruction)
        );
    }
    for subop in (-13..=13).filter(|subop| !(0..=7).contains(subop)) {
        let mut trits = header(CONCURRENCY_OPCODE_ID, 0);
        trits.extend(encode_balanced_i64(subop, 3).unwrap());
        assert_eq!(decode_slice(&trits), Err(DecodeError::IllegalInstruction));
    }

    let mut trits = header(CONCURRENCY_OPCODE_ID, 0);
    trits.extend(encode_balanced_i64(2, 3).unwrap());
    encode_address(&mut trits, AddrDesc::Absolute9(0));
    trits.extend([1, 1, 0, 0]); // next
    assert_eq!(decode_slice(&trits), Err(DecodeError::IllegalInstruction));
}

#[test]
fn concurrency_encoder_rejects_illegal_modes_and_spawn_next() {
    for mode in [
        InstructionMode::Int(Width::W1),
        InstructionMode::Int(Width::W3),
        InstructionMode::Int(Width::W9),
        InstructionMode::Float(FloatFormat::Float27),
        InstructionMode::Float(FloatFormat::Float54),
    ] {
        assert!(
            std::panic::catch_unwind(|| encode_instruction(&Instruction {
                opcode: Opcode::YIELD,
                mode,
                operands: vec![],
            }))
            .is_err()
        );
    }
    assert!(
        std::panic::catch_unwind(|| encode_instruction(&Instruction {
            opcode: Opcode::SPAWN,
            mode: InstructionMode::Int(Width::W27),
            operands: vec![
                Operand::Addr(AddrDesc::Absolute9(0)),
                Operand::Target(TargetDesc::Next),
                Operand::Addr(AddrDesc::Absolute9(0)),
            ],
        }))
        .is_err()
    );
}

#[test]
fn next_is_rejected_for_jumps_and_plain_addresses() {
    let mut jmp = header(63, 0);
    jmp.extend([1, 1, 0, 0]);
    assert_eq!(decode_slice(&jmp), Err(DecodeError::IllegalInstruction));

    let mut jal = header(64, 0);
    encode_address(&mut jal, AddrDesc::Absolute9(0));
    jal.extend([1, 1, 0, 0]);
    assert_eq!(decode_slice(&jal), Err(DecodeError::IllegalInstruction));

    let mut fill = header(0, 0);
    fill.extend([1, 1, 0, 0]);
    assert_eq!(decode_slice(&fill), Err(DecodeError::IllegalInstruction));

    let mut indirect_qty = header(0, 1);
    encode_address(&mut indirect_qty, AddrDesc::Absolute9(0));
    indirect_qty.extend([1, 0, 1, 1, 0, 0]);
    assert_eq!(
        decode_slice(&indirect_qty),
        Err(DecodeError::IllegalInstruction)
    );
}

#[test]
fn decoder_requests_one_field_at_a_time_and_preserves_fetch_errors() {
    let fill = Instruction {
        opcode: Opcode::FILL,
        mode: InstructionMode::Int(Width::W3),
        operands: vec![
            Operand::Addr(AddrDesc::PcRelative9(3)),
            Operand::Immediate(-13),
            Operand::Quantity(QtyDesc::Indirect(AddrDesc::IndirectAbsolute27(-H))),
        ],
    };
    let fields = [4, 2, 2, 9, 3, 1, 2, 27];
    let trits = encode_instruction(&fill);
    let mut cursor = 0;
    let mut requests = Vec::new();
    let decoded = decode_instruction(&mut |n| -> Result<_, (usize, usize)> {
        requests.push(n);
        let field = trits.get(cursor..cursor + n).ok_or((cursor, n))?;
        cursor += n;
        Ok(field.to_vec())
    });
    assert_eq!(requests, fields);
    assert_eq!(decoded, Ok((fill, trits.len())));
    let mut cursor = 0;
    for n in fields {
        assert_eq!(
            decode_slice(&trits[..cursor + n - 1]),
            Err(DecodeError::Fetch((cursor, n)))
        );
        cursor += n;
    }
    let mut invalid_trit = trits;
    invalid_trit[3] = 2;
    assert_eq!(
        decode_slice(&invalid_trit[..4]),
        Err(DecodeError::IllegalInstruction)
    );
    assert_eq!(
        decode_instruction(&mut |_| Ok::<_, ()>(vec![0; 3])),
        Err(DecodeError::IllegalInstruction)
    );
}

#[test]
fn minimum_maximum_and_shift_instruction_lengths() {
    for opcode in [
        Opcode::NOP,
        Opcode::HALT,
        Opcode::ADDC,
        Opcode::SUBC,
        Opcode::LUT3,
        Opcode::SEL3,
        Opcode::SHL,
        Opcode::SHR,
        Opcode::ROL,
        Opcode::ROR,
    ] {
        let mut operands = Vec::new();
        let addr = Operand::Addr(AddrDesc::IndirectFpRelative27(-H));
        let qty = Operand::Quantity(QtyDesc::Indirect(AddrDesc::IndirectFpRelative27(H)));
        let length = match opcode {
            Opcode::NOP | Opcode::HALT => MIN_INSTRUCTION_TRITS,
            Opcode::SHL | Opcode::SHR | Opcode::ROL | Opcode::ROR => {
                operands.extend([addr, addr, qty, qty]);
                132
            }
            _ => {
                operands.extend([addr; 5]);
                operands.push(qty);
                MAX_INSTRUCTION_TRITS
            }
        };
        let instruction = Instruction {
            opcode,
            mode: InstructionMode::Int(Width::W27),
            operands,
        };
        let trits = encode_instruction(&instruction);
        assert_eq!(trits.len(), length);
        assert_eq!(decode_slice(&trits), Ok((instruction, length)));
    }
}

#[test]
fn decoder_uses_execute_permission_and_checks_complete_field_ranges() {
    let mut memory = Memory::new();
    let nop = header(72, 0);
    let exec = Permissions {
        exec: true,
        ..Permissions::default()
    };
    let no_exec = Permissions {
        read: true,
        ..Permissions::default()
    };
    memory
        .load_region(
            MemoryRegion {
                start: -3,
                len: 2,
                perms: exec,
            },
            &nop[..2],
        )
        .unwrap();
    memory
        .load_region(
            MemoryRegion {
                start: -1,
                len: 4,
                perms: exec,
            },
            &nop[2..],
        )
        .unwrap();
    memory
        .load_region(
            MemoryRegion {
                start: H - 4,
                len: 4,
                perms: exec,
            },
            &nop[..4],
        )
        .unwrap();
    memory
        .load_region(
            MemoryRegion {
                start: 10,
                len: 4,
                perms: exec,
            },
            &nop[..4],
        )
        .unwrap();
    memory
        .load_region(
            MemoryRegion {
                start: 14,
                len: 2,
                perms: no_exec,
            },
            &nop[4..],
        )
        .unwrap();
    let fetch_at = |mut pc| {
        decode_instruction(&mut |n| {
            let trits = memory.fetch_trits(pc, n)?;
            pc += n as i128;
            Ok(trits)
        })
    };
    assert_eq!(
        fetch_at(-3).map(|(inst, n)| (inst.opcode, n)),
        Ok((Opcode::NOP, 6))
    );
    assert_eq!(
        fetch_at(i128::from(H) - 4),
        Err(DecodeError::Fetch(MemoryError::AddressOverflow(
            i128::from(H) + 1
        )))
    );
    assert_eq!(
        fetch_at(10),
        Err(DecodeError::Fetch(MemoryError::AccessViolation(14)))
    );
}
