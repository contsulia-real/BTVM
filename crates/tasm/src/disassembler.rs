//! Lossless TASM rendering of TEF images.

use std::fmt::Write;

use btvm::btf::FloatFormat::Float27;
use btvm::core::{Trit, decode_balanced_i64, trit_chars};
use btvm::isa::{
    AddrDesc, CONCURRENCY_OPCODE_ID, DecodeError, FLOAT_OPCODE_ID, Instruction, InstructionMode,
    Opcode, Operand, QtyDesc, TargetDesc, decode_instruction,
};
use btvm::tef::{TefError, TefProgram};

use crate::directives::{
    format_dyna_import_directive, format_dyna_need_directive, format_meta_directive,
    format_perm_directive,
};

/// Renders a valid TEF program, retaining segment order and every initialized trit.
pub fn disassemble(program: &TefProgram) -> String {
    let mut output = String::new();
    if let Some(meta) = &program.meta {
        format_meta_directive(&mut output, meta);
    }
    for rule in program.permissions.rules() {
        format_perm_directive(&mut output, rule);
    }
    for need in &program.dyna_needs {
        format_dyna_need_directive(&mut output, need);
    }
    for imp in &program.dyna_imports {
        let seg_addr = program
            .segments
            .get(imp.slot_seg_idx as usize)
            .map(|s| s.address)
            .unwrap_or(0);
        format_dyna_import_directive(&mut output, imp, seg_addr + imp.slot_offset);
    }
    writeln!(output, ".entry {}", program.entry).unwrap();
    for (index, segment) in program.segments.iter().enumerate() {
        let perms: String = [
            (segment.perms.read, 'r'),
            (segment.perms.write, 'w'),
            (segment.perms.exec, 'x'),
        ]
        .into_iter()
        .filter_map(|(enabled, ch)| enabled.then_some(ch))
        .collect();
        let perms = if perms.is_empty() { "none" } else { &perms };
        writeln!(
            output,
            "\n.segment seg_{index}, {}, {perms}",
            segment.address
        )
        .unwrap();
        if segment.perms.exec {
            write_code(&mut output, &segment.data);
        } else {
            write_raw(&mut output, &segment.data);
        }
        let reserved = segment.memory_size - segment.data.len() as i64;
        if reserved > 0 {
            writeln!(output, ".reserve {reserved}").unwrap();
        }
    }
    output
}

pub fn disassemble_bytes(bytes: &[u8]) -> Result<String, TefError> {
    Ok(disassemble(&TefProgram::from_bytes(bytes)?))
}

fn write_raw(output: &mut String, trits: &[Trit]) {
    for chunk in trits.chunks(81) {
        output.push_str(".trits \"");
        output.extend(trit_chars(chunk));
        output.push_str("\"\n");
    }
}

fn write_code(output: &mut String, data: &[Trit]) {
    let mut cursor = 0;
    let mut raw_start = 0;
    while cursor < data.len() {
        let mut field_start = cursor;
        let decoded = decode_instruction(&mut |width| -> Result<_, ()> {
            let field = data.get(field_start..field_start + width).ok_or(())?;
            field_start += width;
            Ok(field.to_vec())
        });
        match decoded {
            Ok((instruction, len)) => {
                write_raw(output, &data[raw_start..cursor]);
                write_instruction(output, &instruction);
                cursor += len;
                raw_start = cursor;
            }
            Err(DecodeError::IllegalInstruction) if matches!(field_start - cursor, 6 | 9) => {
                let id = (decode_balanced_i64(&data[cursor..cursor + 4]).unwrap() + 40) as u8;
                let end = match id {
                    // Execution rejects a bad Mode before fetching SubOp. The offline
                    // disassembler can still retain the full P1-B header as raw data.
                    CONCURRENCY_OPCODE_ID => (cursor + 9).min(data.len()),
                    FLOAT_OPCODE_ID => field_start,
                    _ => {
                        cursor += 1;
                        continue;
                    }
                };
                write_raw(output, &data[raw_start..cursor]);
                write_raw(output, &data[cursor..end]);
                cursor = end;
                raw_start = end;
            }
            // An invalid escape subtag has a known end. Keep the entire
            // rejected prefix raw and resume at the next unconsumed trit.
            Err(DecodeError::IllegalInstruction) if field_start - cursor > 9 => {
                cursor = field_start
            }
            Err(_) => cursor += 1,
        }
    }
    write_raw(output, &data[raw_start..]);
}

fn write_instruction(output: &mut String, instruction: &Instruction) {
    let spec = instruction.opcode.spec();
    output.push_str(spec.mnemonic);
    match instruction.mode {
        InstructionMode::Float(format) if instruction.opcode == Opcode::FCVT => {
            output.push_str(if format == Float27 {
                ".27to54"
            } else {
                ".54to27"
            });
        }
        InstructionMode::Float(format) => write!(output, ".{}", format.total()).unwrap(),
        InstructionMode::Int(width) if spec.has_width => {
            write!(output, ".{}", width.trits()).unwrap();
        }
        InstructionMode::Int(_) => {}
    }
    for (index, operand) in instruction.operands.iter().enumerate() {
        output.push_str(if index == 0 { " " } else { ", " });
        match *operand {
            Operand::Addr(addr) | Operand::Quantity(QtyDesc::Indirect(addr)) => {
                write_address(output, addr, false);
            }
            Operand::Target(TargetDesc::Addr(addr)) => write_address(output, addr, true),
            Operand::Target(TargetDesc::Next) => output.push_str("next"),
            Operand::Quantity(QtyDesc::Imm9(value)) => write!(output, "q9({value})").unwrap(),
            Operand::Quantity(QtyDesc::Imm27(value)) => write!(output, "q27({value})").unwrap(),
            Operand::Immediate(value) => write!(output, "{value}").unwrap(),
        }
    }
    output.push('\n');
}

fn write_address(output: &mut String, addr: AddrDesc, target: bool) {
    let (name, value, indirect) = match addr {
        AddrDesc::Absolute9(v) => ("abs9", i64::from(v), false),
        AddrDesc::Absolute27(v) => ("abs27", v, false),
        AddrDesc::PcRelative9(v) => ("rel9", i64::from(v), false),
        AddrDesc::FpRelative9(v) => ("fp9", i64::from(v), false),
        AddrDesc::PcRelative27(v) => ("rel27", v, false),
        AddrDesc::FpRelative27(v) => ("fp27", v, false),
        AddrDesc::IndirectAbsolute9(v) => ("abs9", i64::from(v), true),
        AddrDesc::IndirectAbsolute27(v) => ("abs27", v, true),
        AddrDesc::IndirectPcRelative9(v) => ("rel9", i64::from(v), true),
        AddrDesc::IndirectFpRelative9(v) => ("fp9", i64::from(v), true),
        AddrDesc::IndirectPcRelative27(v) => ("rel27", v, true),
        AddrDesc::IndirectFpRelative27(v) => ("fp27", v, true),
    };
    let brackets = usize::from(!target) + usize::from(indirect);
    let open = ["", "[", "[["][brackets];
    let close = ["", "]", "]]"][brackets];
    write!(output, "{open}{name}({value}){close}").unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assembler::{assemble, assemble_to_bytes};
    use btvm::btf::FloatFormat::Float54;
    use btvm::core::{H, M, Width, encode_balanced_i64};
    use btvm::isa::{OPCODE_SPECS, OpcodeGroup, OperandKind, encode_instruction};
    use btvm::memory::Permissions;
    use btvm::tef::TefSegment;

    #[test]
    fn round_trips_every_opcode_mode_and_descriptor_from_encoded_trits() {
        use AddrDesc::*;
        let addresses = [
            Absolute9(-9841),
            Absolute27(1),
            PcRelative9(9841),
            PcRelative27(0),
            IndirectAbsolute9(1),
            IndirectAbsolute27(-3),
            IndirectPcRelative9(-1),
            IndirectPcRelative27(2),
            FpRelative9(-3),
            FpRelative27(3),
            IndirectFpRelative9(0),
            IndirectFpRelative27(-2),
        ];
        let mut data = Vec::new();
        let mut count = 0;
        assert_eq!(
            OPCODE_SPECS
                .iter()
                .filter(|spec| spec.subop.is_none())
                .count(),
            41
        );
        for spec in OPCODE_SPECS {
            use InstructionMode::{Float, Int};
            let modes: &[InstructionMode] = match (spec.group, spec.has_width) {
                (OpcodeGroup::Float, _) => &[Float(Float27), Float(Float54)],
                (_, true) => &[
                    Int(Width::W27),
                    Int(Width::W1),
                    Int(Width::W3),
                    Int(Width::W9),
                ],
                (_, false) => &[Int(Width::W27)],
            };
            for &mode in modes {
                for variant in 0..14 {
                    let operands = spec
                        .operands
                        .iter()
                        .enumerate()
                        .map(|(i, kind)| {
                            let form = (i + variant) % 14;
                            let addr = addresses[form % addresses.len()];
                            match kind {
                                OperandKind::Addr => Operand::Addr(addr),
                                OperandKind::Target { allow_next: true } if form == 12 => {
                                    Operand::Target(TargetDesc::Next)
                                }
                                OperandKind::Target { .. } => {
                                    Operand::Target(TargetDesc::Addr(addr))
                                }
                                OperandKind::Quantity => Operand::Quantity(match form {
                                    12 => QtyDesc::Imm9(0),
                                    13 => QtyDesc::Imm27(-1),
                                    _ => QtyDesc::Indirect(addr),
                                }),
                                OperandKind::ModeImmediate => {
                                    let InstructionMode::Int(width) = mode else {
                                        unreachable!("integer width requested for a float mode")
                                    };
                                    Operand::Immediate(-width.half_bound())
                                }
                                OperandKind::WordImmediate => Operand::Immediate(H),
                            }
                        })
                        .collect();
                    let instruction = Instruction {
                        opcode: spec.opcode,
                        mode,
                        operands,
                    };
                    data.extend(encode_instruction(&instruction));
                    count += 1;
                }
            }
        }

        // The one-trit gap cannot decode a complete instruction even with the tail.
        data.push(-1);
        data.extend(encode_instruction(&Instruction {
            opcode: Opcode::NOP,
            mode: InstructionMode::Int(Width::W27),
            operands: vec![],
        }));
        // A complete JMP header with the operand missing must remain raw.
        data.extend(encode_balanced_i64(63 - 40, 4).unwrap());
        data.extend([0, 0]);
        let program = TefProgram {
            entry: -200_000,
            segments: vec![
                TefSegment {
                    address: 1000,
                    memory_size: 130,
                    perms: Permissions {
                        read: true,
                        write: true,
                        exec: false,
                    },
                    data: vec![1; 92],
                },
                TefSegment {
                    address: -200_000,
                    memory_size: data.len() as i64 + 7,
                    perms: Permissions {
                        exec: true,
                        ..Permissions::default()
                    },
                    data,
                },
                TefSegment {
                    address: -10,
                    memory_size: 11,
                    perms: Permissions::default(),
                    data: vec![0, 1, -1],
                },
            ],
            meta: None,
            permissions: Default::default(),
            dyna_needs: Vec::new(),
            dyna_imports: Vec::new(),
        };
        let source = disassemble(&program);
        assert_eq!(
            source
                .lines()
                .filter(|line| line.starts_with(|c: char| c.is_ascii_uppercase()))
                .count(),
            count + 1
        );
        assert!(source.contains("\n.trits \"-\"\nNOP\n.trits \"--0+00\"\n.reserve 7\n"));
        assert!(source.contains("\n.segment seg_0, 1000, rw\n"));
        assert!(source.contains("\n.segment seg_1, -200000, x\n"));
        assert!(source.ends_with("\n.segment seg_2, -10, none\n.trits \"0+-\"\n.reserve 8\n"));
        assert!(source.contains("q27(-1)"));
        assert!(source.contains("q9(0)"));
        assert!(source.contains("[[rel27(2)]]"));
        assert!(source.contains("next"));
        assert_eq!(assemble(&source).unwrap(), program);
        let bytes = program.to_bytes().unwrap();
        assert_eq!(assemble_to_bytes(&source).unwrap(), bytes);
        assert_eq!(disassemble_bytes(&bytes).unwrap(), source);
    }

    #[test]
    fn round_trips_sparse_extremes_and_all_padding_lengths() {
        let mut program = TefProgram {
            entry: H,
            segments: vec![TefSegment {
                address: -H,
                memory_size: M,
                perms: Permissions {
                    read: true,
                    write: true,
                    exec: true,
                },
                data: Vec::new(),
            }],
            meta: None,
            permissions: Default::default(),
            dyna_needs: Vec::new(),
            dyna_imports: Vec::new(),
        };
        for _ in 0..5 {
            let bytes = program.to_bytes().unwrap();
            let source = disassemble_bytes(&bytes).unwrap();
            assert_eq!(assemble_to_bytes(&source).unwrap(), bytes);
            program.segments[0].data.push(1);
        }
        let mut bytes = program.to_bytes().unwrap();
        bytes[0] = 255;
        assert_eq!(
            disassemble_bytes(&bytes),
            Err(TefError::InvalidPackedByte {
                offset: 0,
                byte: 255
            })
        );
    }

    #[test]
    fn illegal_opcode_mode_and_target_tag_are_preserved_as_raw_trits() {
        for (opcode, mode, tag) in [
            (80, 0, None),
            (73, 1, None),
            (63, 0, Some(4)),
            (79, -1, None),
            (79, 0, Some(6)),
        ] {
            let mut data = encode_balanced_i64(opcode - 40, 4).unwrap();
            data.extend(encode_balanced_i64(mode, 2).unwrap());
            if let Some(tag) = tag {
                let width = if opcode == 79 { 3 } else { 2 };
                data.extend(encode_balanced_i64(tag, width).unwrap());
            }
            let program = TefProgram {
                entry: 0,
                segments: vec![TefSegment {
                    address: 0,
                    memory_size: data.len() as i64,
                    perms: Permissions {
                        exec: true,
                        ..Permissions::default()
                    },
                    data,
                }],
                meta: None,
                permissions: Default::default(),
                dyna_needs: Vec::new(),
                dyna_imports: Vec::new(),
            };
            let bytes = program.to_bytes().unwrap();
            let source = disassemble_bytes(&bytes).unwrap();
            assert!(source.contains(", x\n.trits \""));
            assert_eq!(assemble_to_bytes(&source).unwrap(), bytes);
        }
    }

    #[test]
    fn tef_v2_metadata_and_dyna_imports_round_trip() {
        let src = r#"
.meta "my_app", "1.2.3"
.perm "fs:read:assets"
.perm "net:connect:127.0.0.1:8080"
.dyna_need "math", ">=1.0.0, <2.0.0"
.dyna_import 0, "add", 12345, __iat_add
.entry __start
.segment code, 0, rx
__start:
    JMP [__iat_add]
.segment data, -4096, rw
__iat_add:
    .word 0
"#;
        let mut program = assemble(src).unwrap();
        program.finalize_hash().unwrap();
        let bytes = program.to_bytes().unwrap();
        let decoded = TefProgram::from_bytes(&bytes).unwrap();
        assert_eq!(decoded, program);
        assert_eq!(decoded.format_version(), 2);

        let disasm = disassemble(&decoded);
        assert!(disasm.contains(".meta \"my_app\", \"1.2.3\","));
        assert!(disasm.contains(".perm \"fs:read:assets\""));
        assert!(disasm.contains(".perm \"net:connect:127.0.0.1:8080\""));
        assert!(disasm.contains(".dyna_need \"math\", \">=1.0.0, <2.0.0\","));
        assert!(disasm.contains(".dyna_import 0, \"add\", 12345, -4096"));
        let reassembled = assemble(&disasm).unwrap();
        assert_eq!(reassembled, decoded);
        assert_eq!(reassembled.to_bytes().unwrap(), bytes);
    }
}
