use super::*;
use btvm::core::decode_balanced_i64;
use btvm::isa::{
    AddrDesc, Instruction, InstructionMode, Opcode, Operand, QtyDesc, TargetDesc,
    decode_instruction,
};
use btvm::vm::ExecState;

fn code(source: &str) -> Result<TefProgram, AsmError> {
    assemble(&format!(".entry 100\n.segment code, 100, x\n{source}"))
}

fn instructions(data: &[Trit]) -> Vec<Instruction> {
    let mut cursor = 0;
    let mut result = Vec::new();
    while cursor < data.len() {
        let (instruction, _) = decode_instruction(&mut |width| -> Result<_, ()> {
            let field = data.get(cursor..cursor + width).ok_or(())?;
            cursor += width;
            Ok(field.to_vec())
        })
        .unwrap();
        result.push(instruction);
    }
    result
}

#[test]
fn specification_examples_execute() {
    let spec = include_str!("../../../../docs/BTVM-Specification.md");
    let (_, section) = spec.split_once("### 9.6 ").unwrap();
    let (section, _) = section.split_once("## 10. ").unwrap();
    let examples: Vec<_> = section
        .split("```asm")
        .skip(1)
        .map(|block| block.split_once("```").unwrap().0.trim())
        .collect();
    let [addition, loop_example] = examples.as_slice() else {
        panic!("expected both TASM examples");
    };
    let mut vm = assemble(addition).unwrap().load_vm().unwrap();
    assert_eq!(vm.run().to_trit(), 0);
    assert_eq!(
        decode_balanced_i64(&vm.inspect_memory(1054, 27).unwrap()),
        Ok(12)
    );
    assert_eq!(vm.fault(), None);

    let mut vm = assemble(loop_example).unwrap().load_vm().unwrap();
    assert_eq!(vm.step(), ExecState::Running);
    let loop_pc = vm.pc();
    for expected in (0..10).rev() {
        assert_eq!(vm.pc(), loop_pc);
        assert_eq!(vm.step(), ExecState::Running);
        assert_eq!(
            decode_balanced_i64(&vm.inspect_memory(2000, 27).unwrap()),
            Ok(expected)
        );
        assert_eq!(vm.step(), ExecState::Running);
    }
    assert_ne!(vm.pc(), loop_pc);
    assert_eq!(vm.step().to_trit(), 0);
    assert_eq!(vm.fault(), None);
}

#[test]
fn literals_expressions_and_raw_trits_use_their_respective_orders() {
    let program = code(
        r#"
.equ Base, +((4 - 1) - -10)
.equ base, -170141183460469231731687303715884105728
数字: .trit -(Base - (12 + 2)) ; UTF-8 label and comment
.triplet Base
.tryte 0t+-
.word 0t+- + 1
.word (0t+-)+1
.word base - base + 数字
.trits "+-"
.trits ""
.zero (2 + 1)
.reserve 2
"#,
    )
    .unwrap();
    let segment = &program.segments[0];
    let mut rest = segment.data.as_slice();
    for (width, expected) in [(1, 1), (3, 13), (9, 2), (27, 3), (27, 3), (27, 100)] {
        let (field, tail) = rest.split_at(width);
        assert_eq!(decode_balanced_i64(field), Ok(expected));
        rest = tail;
    }
    assert_eq!(rest, [1, -1, 0, 0, 0]);
    assert_eq!(decode_balanced_i64(&rest[..2]), Ok(-2));
    assert_eq!(segment.memory_size, segment.data.len() as i64 + 2);
}

#[test]
fn address_forms_and_shortest_widths_use_mathematical_pc_offsets() {
    use AddrDesc::*;
    let cases = [
        ("JMP 0t+-", Absolute9(2)),
        ("JMP 9841", Absolute9(9841)),
        ("JMP 9842", Absolute27(9842)),
        ("JMP abs9(-9841)", Absolute9(-9841)),
        ("JMP abs27(2)", Absolute27(2)),
        ("JMP [abs9(2)]", IndirectAbsolute9(2)),
        ("JMP [abs27(2)]", IndirectAbsolute27(2)),
        ("JMP PC", PcRelative9(0)),
        ("JMP PC+9842", PcRelative27(9842)),
        ("JMP PC-2+3", PcRelative9(1)),
        ("JMP [PC - (4 - 1)]", IndirectPcRelative9(-3)),
        ("JMP rel(9941)", PcRelative9(9841)),
        ("JMP rel(9942)", PcRelative27(9842)),
        ("JMP [rel(-9741)]", IndirectPcRelative9(-9841)),
        ("JMP rel9(100)", PcRelative9(100)),
        ("JMP rel27(100)", PcRelative27(100)),
        ("JMP [rel27(-100)]", IndirectPcRelative27(-100)),
    ];
    for (source, expected) in cases {
        let program = code(source).unwrap();
        assert_eq!(
            instructions(&program.segments[0].data)[0].operands,
            [Operand::Target(TargetDesc::Addr(expected))],
            "{source}"
        );
    }
    let program = code(
        "SHL [abs9(2)], [[rel27(-2)]], -1, 0\n\
         FILL.1 [PC], -1, q9(2)\n\
         FILL.3 [[PC-3]], 13, q27(2)\n\
         FILL.9 [[10]], 9841, 9842\n\
         COPY [0], [1], [abs27(10)]\n\
         COPY [0], [1], [[abs27(10)]]\n\
         BR3 [0], next, rel9(2), [3]",
    )
    .unwrap();
    let decoded = instructions(&program.segments[0].data);
    assert_eq!(decoded[0].mode, InstructionMode::Int(Width::W27));
    assert_eq!(
        decoded[0].operands,
        [
            Operand::Addr(Absolute9(2)),
            Operand::Addr(IndirectPcRelative27(-2)),
            Operand::Quantity(QtyDesc::Imm9(-1)),
            Operand::Quantity(QtyDesc::Imm9(0)),
        ]
    );
    assert_eq!(decoded[1].operands[2], Operand::Quantity(QtyDesc::Imm9(2)));
    assert_eq!(decoded[2].operands[2], Operand::Quantity(QtyDesc::Imm27(2)));
    assert_eq!(
        decoded[3].operands[2],
        Operand::Quantity(QtyDesc::Imm27(9842))
    );
    assert_eq!(
        decoded[4].operands[2],
        Operand::Quantity(QtyDesc::Indirect(Absolute27(10)))
    );
    assert_eq!(
        decoded[5].operands[2],
        Operand::Quantity(QtyDesc::Indirect(IndirectAbsolute27(10)))
    );
    assert_eq!(decoded[6].operands[1], Operand::Target(TargetDesc::Next));
}

#[test]
fn pc_offsets_use_left_associative_addition_and_subtraction() {
    for (offset, expected) in [
        ("PC", 0),
        ("PC - 27", -27),
        ("PC - (10 + 5)", -15),
        ("PC - 10 - 5", -15),
        ("PC - 10 + 5", -5),
        ("PC + 10 - 5", 5),
        ("PC - -5", 5),
    ] {
        let program = code(&format!("FILL.1 [{offset}], 0, 1")).unwrap();
        let first = &instructions(&program.segments[0].data)[0];
        assert_eq!(
            first.operands[0],
            Operand::Addr(AddrDesc::PcRelative9(expected)),
            "{offset}"
        );
    }
}

#[test]
fn labels_and_equ_chains_keep_widths_fixed_in_both_directions() {
    let program = assemble(
        r#"
.entry start
.equ base, 100
.equ adjustment, 1+2
.equ alias, forward - 3
.equ nested, alias + adjustment
.segment code, base, x
start: JMP forward
   JMP start
   FILL.1 [nested], 1, q9(nested - start)
   FILL.1 [PC+start-base], 1, nested - start
   JMP rel(nested)
   JMP [abs9(start)]
forward: HALT
.equ back, forward
.equ span, back - start
.segment second, base + 1000, xr
   FILL.1 [PC-span], 0, back - back
   JMP rel27(start)
   HALT
"#,
    )
    .unwrap();
    use AddrDesc::*;
    let decoded = instructions(&program.segments[0].data);
    assert_eq!(
        decoded[0].operands,
        [Operand::Target(TargetDesc::Addr(Absolute27(332)))]
    );
    assert_eq!(
        decoded[1].operands,
        [Operand::Target(TargetDesc::Addr(Absolute27(100)))]
    );
    assert_eq!(decoded[2].operands[0], Operand::Addr(Absolute27(332)));
    assert_eq!(
        decoded[2].operands[2],
        Operand::Quantity(QtyDesc::Imm9(232))
    );
    assert_eq!(decoded[3].operands[0], Operand::Addr(PcRelative27(0)));
    assert_eq!(
        decoded[3].operands[2],
        Operand::Quantity(QtyDesc::Imm27(232))
    );
    assert_eq!(
        decoded[4].operands,
        [Operand::Target(TargetDesc::Addr(PcRelative27(52)))]
    );
    assert_eq!(
        decoded[5].operands,
        [Operand::Target(TargetDesc::Addr(IndirectAbsolute9(100)))]
    );
    assert_eq!(decoded[6].opcode, Opcode::HALT);

    let decoded = instructions(&program.segments[1].data);
    assert_eq!(decoded[0].operands[0], Operand::Addr(PcRelative27(-232)));
    assert_eq!(decoded[0].operands[2], Operand::Quantity(QtyDesc::Imm27(0)));
    assert_eq!(
        decoded[1].operands,
        [Operand::Target(TargetDesc::Addr(PcRelative27(100)))]
    );
}

#[test]
fn determined_labels_and_equ_chains_can_define_layout() {
    let program = assemble(
        r#"
.entry start
.equ a_later_value, reserved_end
.equ code_len, end_code - start
.equ len, code_len
.segment code, 100, rx
start: NOP
   HALT
end_code:
.equ twice, len + (end_code - start)
.segment data, end_code + len, rw
data_start: .zero end_code - start
data_end: .reserve twice - (data_end - data_start)
reserved_end:
.segment checks, reserved_end, x
JMP len
FILL.1 [PC - len + 2], 0, len
"#,
    )
    .unwrap();
    assert_eq!(program.segments[1].address, 124);
    assert_eq!(program.segments[1].data, [0; 12]);
    assert_eq!(program.segments[1].memory_size, 24);
    assert_eq!(program.segments[2].address, 148);
    let decoded = instructions(&program.segments[2].data);
    assert_eq!(
        decoded[0].operands,
        [Operand::Target(TargetDesc::Addr(AddrDesc::Absolute27(12)))]
    );
    assert_eq!(
        decoded[1].operands[0],
        Operand::Addr(AddrDesc::PcRelative27(-10))
    );
    assert_eq!(
        decoded[1].operands[2],
        Operand::Quantity(QtyDesc::Imm27(12))
    );
}

#[test]
fn reserve_allows_labels_and_accumulates_with_no_initialized_data() {
    let program = code(
        "HALT\n.equ size, 3\n\
         .segment tail, 0, wr\n\
         .word middle + end\n.zero size\n.reserve size\n\
         middle: .reserve (size + 1)\n\
         end: .reserve 0",
    )
    .unwrap();
    let segment = &program.segments[1];
    assert_eq!(segment.address, 0);
    assert_eq!(segment.memory_size, 37);
    assert_eq!(segment.data.len(), 30);
    assert_eq!(decode_balanced_i64(&segment.data[..27]), Ok(70));
    assert_eq!(&segment.data[27..], [0; 3]);
}

#[test]
fn rejects_invalid_operands_directives_and_field_overflow_with_line_numbers() {
    let invalid = [
        ("FILL.27 [a], PC, 1", "ordinary expression"),
        ("FILL.27 [10+PC], 0, 1", "ordinary expression"),
        ("FILL.27 [PC + PC], 0, 1", "ordinary expression"),
        (".equ x, PC", "ordinary expression"),
        ("JMP abs27(PC)", "ordinary expression"),
        ("JMP (PC)", "ordinary expression"),
        ("JMP PC+(1+PC)", "ordinary expression"),
        ("JMP PC 1", "expected PC"),
        ("JMP [[0]]", "expected an integer"),
        ("JMP next", "conditional branch"),
        ("JAL [0], next", "conditional branch"),
        ("SPAWN [0], next, [0]", "conditional branch"),
        ("JMP [next]", "ordinary expression"),
        ("FILL [next], 0, 1", "ordinary expression"),
        ("FILL [0], 0, next", "ordinary expression"),
        ("FILL r[0], 0, 1", "bracketed"),
        ("FILL [0], 0", "3 comma-separated"),
        ("HALT.27", "does not take a width"),
        ("TRAP.1 0", "does not take a width"),
        ("COPY.3 [0], [1], 1", "does not take a width"),
        ("YIELD.27", "does not take a width"),
        ("ADD.03 [0], [1], [2], 1", "invalid width"),
        ("halt", "unknown instruction"),
        ("HALT NOP", "0 comma-separated"),
        (".word 0t+-+1", "unexpected text"),
        (".word 0t", "one or more trits"),
        (".word 0t1", "one or more trits"),
        (".word 0t+xyz", "unexpected text"),
        (".word (1+2", "unclosed"),
        (".word 1+2)", "unmatched"),
        (".word 1 +", "expected a value"),
        (".trits \"0+ \"", "accepts only"),
        (".trits 0", "quoted"),
        (".word 170141183460469231731687303715884105727+1", "i128"),
        (".trit 2", "1T integer range"),
        (".triplet -14", "3T integer range"),
        (".tryte 9842", "9T integer range"),
        (".word 3812798742494", "27T integer range"),
        ("FILL.1 [0], -2, 1", "1T integer range"),
        ("TRAP -3812798742494", "27T integer range"),
        ("JMP abs9(9842)", "9T integer range"),
        ("JMP rel9(-9842)", "9T integer range"),
        ("JMP rel27(3812798742494)", "27T integer range"),
        ("JMP rel(-3812798742493)", "27T integer range"),
        ("FILL [0], 0, q9(9842)", "9T integer range"),
        ("FILL [0], 0, q27(3812798742494)", "27T integer range"),
        (".zero -1", "length -1"),
        (".reserve -1", "length -1"),
        (".unknown", "unknown directive"),
        ("start: JMP missing", "undefined symbol"),
    ];
    for (source, text) in invalid {
        // A valid instruction keeps the segment nonempty for second-pass errors.
        let error = code(&format!("NOP\n{source}")).unwrap_err();
        assert_eq!(error.line, 4, "{source}: {error}");
        assert!(error.message.contains(text), "{source}: {error}");
        assert!(error.to_string().starts_with("line 4: "));
    }
}

#[test]
fn enforces_symbol_declaration_and_layout_rules() {
    for keyword in [
        "FP", "fp9", "fp27", "PC", "next", "abs9", "abs27", "rel", "rel9", "rel27", "q9", "q27",
    ] {
        for source in [
            format!("{keyword}: HALT"),
            format!(".equ {keyword}, 1"),
            format!(".segment {keyword}, 0, r"),
        ] {
            let error = code(&source).unwrap_err();
            assert!(
                error.message.contains("reserved keyword"),
                "{source}: {error}"
            );
        }
    }
    for (source, text) in [
        ("JMP later\n.equ later, 100", "defined before use"),
        (
            ".equ alias, later\n.equ later, 100\nHALT",
            "defined before use",
        ),
        (".equ own, own\nHALT", "defined before use"),
        (".equ bad, missing\nHALT", "undefined symbol"),
        ("a: HALT\na: NOP", "duplicate symbol"),
        (".equ a, 0\na: HALT", "duplicate symbol"),
        ("a: HALT\n.equ a, 0", "duplicate symbol"),
        (".equ a, 0\n.equ a, 1", "duplicate symbol"),
        (
            ".equ c, forward\n.equ e, c-c\n.reserve e\nforward:",
            "layout expression",
        ),
        (
            ".equ c, forward\n.zero c\nforward: HALT",
            "layout expression",
        ),
        (
            ".equ c, forward\n.segment extra, c, r\nforward: HALT",
            "layout expression",
        ),
        (".zero forward\nforward: HALT", "layout expression"),
        (
            ".segment extra, forward, r\nforward: HALT",
            "layout expression",
        ),
        (".reserve forward\nforward: HALT", "layout expression"),
        ("HALT\n.segment code, 0, r", "duplicate segment name"),
        ("HALT\n.segment extra, 0, rr", "duplicate permission"),
        ("HALT\n.segment extra, 0, rz", "invalid permission"),
        ("HALT\n.segment extra, 0, R", "invalid permission"),
        ("HALT\n.segment extra, 0, ", "3 comma-separated"),
        (
            "HALT\n.segment extra, 0, r\n.trits \"\"",
            "invalid memory size",
        ),
        ("HALT\n.segment extra, 105, none\n.reserve 1", "overlaps"),
        (
            "HALT\n.segment extra, 3812798742493, r\n.reserve 2",
            "end of the address space",
        ),
        (".entry 100\nHALT", "declared once"),
    ] {
        let error = code(source).unwrap_err();
        assert!(error.message.contains(text), "{source}: {error}");
    }
    for initialized in ["HALT", ".trit 0", ".trits \"\"", ".zero 0"] {
        let source = format!(".reserve 0\nlabel: {initialized}");
        assert!(
            code(&source)
                .unwrap_err()
                .message
                .contains("after .reserve")
        );
    }
    assert!(
        assemble(".segment code, 0, x\nHALT")
            .unwrap_err()
            .message
            .contains(".entry")
    );
    assert!(
        assemble(".entry 0\nHALT")
            .unwrap_err()
            .message
            .contains("active segment")
    );
    assert!(
        assemble(".entry 0\n.segment code, 1, x\nHALT")
            .unwrap_err()
            .message
            .contains("unmapped")
    );
    assert!(
        assemble(".entry 0\n.segment code, 0, r\nHALT")
            .unwrap_err()
            .message
            .contains("not executable")
    );
    assert!(code(".equ pc, 100\nnextLabel: JMP abs9(pc)").is_ok());
    let program = code("HALT\n.segment far, -3812798742493, x\nJMP rel(3812798742493)");
    assert!(program.unwrap_err().message.contains("27T integer range"));
    assert!(code("HALT\n.segment far, 3812798742477, x\nJMP PC+100").is_ok());
}

#[test]
fn assemble_with_map_captures_exec_labels_and_source_lines() {
    let src = "\
.entry 0
.segment code, 0, rx
; C:\\work\\app.tril:10
__fn_main:
__fn_main_bb0:
; line 12
FILL.27 [buf], 1, 1
; line 15
HALT
.segment data, 2000, rw
; ignored data comment.tril:99
buf: .reserve 27
";
    let (bytes, map) = assemble_to_bytes_with_map(src).unwrap();
    assert_eq!(bytes, assemble_to_bytes(src).unwrap());
    assert!(map.starts_with("# BTVM symbol map v1\n"), "{map}");
    assert!(map.contains("L 0 __fn_main\n"), "{map}");
    assert!(map.contains("L 0 __fn_main_bb0\n"), "{map}");
    assert!(!map.contains("buf"), "{map}");
    assert!(map.contains("S 0 C:\\work\\app.tril:12\n"), "{map}");
    assert!(map.contains("C:\\work\\app.tril:15\n"), "{map}");
    assert!(!map.contains("ignored data comment"), "{map}");
}
