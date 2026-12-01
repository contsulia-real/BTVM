use std::ffi::OsStr;
use std::fmt::Write;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

use btvm::core::{decode_balanced_i64, Trit};
use btvm::isa::OPCODE_SPECS;
use btvm::tef::TefProgram;
use btvm::vm::{ExecState, Fault, FaultDetail, FaultKind, Vm};
use tasm::{assemble_to_bytes, disassemble_bytes};

const RADIX: i64 = 3_i64.pow(27);
const HALF_WORD: i64 = (RADIX - 1) / 2;
const BANK: i64 = 3_i64.pow(9);

fn load_bytes(bytes: &[u8]) -> (TefProgram, Vm) {
    let program = TefProgram::from_bytes(bytes).unwrap();
    let source = disassemble_bytes(bytes).unwrap();
    assert_eq!(assemble_to_bytes(&source).unwrap(), bytes);
    let vm = Vm::load(&program).unwrap();
    assert_eq!(vm.pc(), program.entry);
    assert_eq!(vm.exec_state().to_trit(), 1);
    assert_eq!(vm.fault(), None);
    (program, vm)
}

fn load_source(source: &str) -> (TefProgram, Vm) {
    let bytes = assemble_to_bytes(source).unwrap_or_else(|error| panic!("{error}\n{source}"));
    load_bytes(&bytes)
}

fn halt(vm: &mut Vm, pc: i64) {
    let state = vm.run();
    assert_eq!(state, ExecState::Halted, "fault: {:?}", vm.fault());
    assert_eq!(vm.exec_state().to_trit(), 0);
    assert_eq!(vm.pc(), pc);
    assert_eq!(vm.fault(), None);
}

fn run_program(source: &str) -> Vm {
    let (program, mut vm) = load_source(source);
    // These fixtures end their first segment with a 6-trit HALT.
    let code = &program.segments[0];
    halt(&mut vm, code.address + code.data.len() as i64 - 6);
    vm
}

fn trits(vm: &Vm, address: i64, count: usize) -> Vec<Trit> {
    vm.inspect_memory(address.into(), count).unwrap()
}

fn values(vm: &Vm, address: i64, width: usize, count: usize) -> Vec<i64> {
    trits(vm, address, width * count)
        .chunks_exact(width)
        .map(|field| decode_balanced_i64(field).unwrap())
        .collect()
}

fn expect_values(vm: &Vm, address: i64, width: usize, expected: &[i64]) {
    assert_eq!(
        values(vm, address, width, expected.len()),
        expected,
        "address {address}"
    );
}

fn word(vm: &Vm, address: i64) -> i64 {
    values(vm, address, 27, 1)[0]
}

fn append_words(source: &mut String, words: &[i64]) {
    for value in words {
        writeln!(source, ".word {value}").unwrap();
    }
}

fn trit_string(trits: impl IntoIterator<Item = Trit>) -> String {
    trits
        .into_iter()
        .map(|trit| match trit {
            -1 => '-',
            0 => '0',
            1 => '+',
            _ => panic!("bad test trit {trit}"),
        })
        .collect()
}

fn balanced_word(value: i128) -> i64 {
    let half = i128::from(HALF_WORD);
    ((value + half).rem_euclid(i128::from(RADIX)) - half) as i64
}

#[test]
fn scalar_integer_arithmetic_and_comparisons() {
    let vm = run_program(
        r#"
.entry start
.segment code, -5000, rx
start:
  ADD.3 [out], [max], [one], 1
  SUB.3 [out+3], [min], [one], 1
  MUL.3 [out+6], [dividend], [divisor], 1
  DIV.3 [out+9], [dividend], [divisor], 1
  REM.3 [out+12], [dividend], [divisor], 1
  NEG.3 [out+15], [dividend], 1
  ABS.3 [out+18], [dividend], 1
  SIGN.3 [out+21], [dividend], 1
  CMP.3 [out+22], [dividend], [divisor], 1
  EQ.3 [out+23], [dividend], [dividend], 1
  EQ.3 [out+24], [dividend], [divisor], 1
  HALT
.segment constants, 1000, r
max: .triplet 0t+++
one: .triplet +1
min: .triplet -0t+++
dividend: .triplet -7
divisor: .triplet 3
.segment results, 1100, rw
out: .reserve 25
"#,
    );
    expect_values(&vm, 1000, 3, &[13, 1, -13, -7, 3]);
    expect_values(&vm, 1100, 3, &[-13, 13, 6, -2, -1, 7, 7]);
    assert_eq!(trits(&vm, 1121, 4), [-1, -1, 1, -1]);
}

#[test]
fn in_place_vector_updates_and_overlapping_copies() {
    let vm = run_program(
        r#"
.entry -5000
.segment code, -5000, rx
  ADD.3 [a], [a], [b], 3
  COPY [history], [a], 9
  SUB.3 [a], [a], [b], 3
  COPY [history+9], [a], 9
  MUL.3 [a], [a], [b], 3
  COPY [history+18], [a], 9
  NEG.3 [a], [a], 3
  COPY [history+27], [a], 9
  ABS.3 [a], [a], 3
  COPY [history+36], [a], 9
  SHL.3 [a], [a], 1, 3
  COPY [history+45], [a], 9
  SHR.3 [a], [a], 1, 3
  COPY [history+54], [a], 9
  ROL.3 [a], [a], 1, 3
  COPY [history+63], [a], 9
  ROR.3 [a], [a], 2, 3
  COPY [history+72], [a], 9
  REV.3 [a], [a], 3
  COPY [higher+1], [higher], 5
  COPY [lower], [lower+1], 5
  HALT
.segment data, 1000, rw
a: .triplet -4
.triplet 5
.triplet -8
b: .triplet 2
.triplet -3
.triplet 4
higher: .trits "+0--+0"
lower: .trits "+0--+0"
.segment snapshots, 1200, rw
history: .reserve 81
"#,
    );
    for (i, expected) in [
        [-2, 2, -4],
        [-4, 5, -8],
        [-8, 12, -5],
        [8, -12, 5],
        [8, 12, 5],
        [-3, 9, -12],
        [-1, 3, -4],
        [-3, 9, -12],
        [-9, 1, -10],
    ]
    .iter()
    .enumerate()
    {
        expect_values(&vm, 1200 + 9 * i as i64, 3, expected);
    }
    expect_values(&vm, 1000, 3, &[-1, 9, -10]);
    expect_values(&vm, 1009, 3, &[2, -3, 4]);
    assert_eq!(trits(&vm, 1018, 6), [1, 1, 0, -1, -1, 1]);
    assert_eq!(trits(&vm, 1024, 6), [0, -1, -1, 1, 0, 0]);
}

#[test]
fn arithmetic_logic_and_reductions_cross_zero_and_bank_boundaries() {
    let positive_bank = -HALF_WORD + BANK * ((HALF_WORD / BANK) + 1);
    let negative_bank = -HALF_WORD + BANK;
    assert_eq!(positive_bank, 9842);
    let code_start = positive_bank - 2;
    let bank_vector = negative_bank - 1;
    let vm = run_program(&format!(
        r#"
.entry {code_start}
.segment code, {code_start}, rx
  FILL.27 [near_zero], 3, 2
  FILL.27 [near_bank], -2, 2
  ADD.27 [near_zero], [near_zero], [input], 2
  MUL.27 [near_bank], [near_bank], [near_zero], 2
  SUM.27 [out], [near_zero], 2
  DOT.27 [out+27], [near_bank], [near_zero], 2
  NOT [near_zero], [near_zero], 54
  NOT [near_bank], [near_bank], 54
  HALT
.segment before_zero, -13, rw
near_zero: .reserve 13
.segment after_zero, 0, rw
.reserve 41
.segment across_negative_bank, {bank_vector}, rw
near_bank: .reserve 54
.segment constants, 2000, r
input: .word 5
.word -7
.segment results, 3000, rw
out: .reserve 54
"#
    ));
    // The first opcode starts two trits before the positive Bank boundary.
    expect_values(&vm, -13, 27, &[-8, 4]);
    expect_values(&vm, bank_vector, 27, &[16, -8]);
    expect_values(&vm, 3000, 27, &[4, -160]);
}

#[test]
fn lut3_uses_a_snapshot_of_the_overlapping_truth_table() {
    let mut rows = Vec::new();
    let mut table = Vec::new();
    for a in -1..=1 {
        for b in -1..=1 {
            for c in -1..=1 {
                rows.push([a, b, c]);
                let mut sorted = [a, b, c];
                sorted.sort_unstable();
                table.push(sorted[1]);
            }
        }
    }
    let mut queries = rows;
    queries.reverse();
    queries.extend_from_within(..);
    let expected: Vec<_> = table.iter().rev().copied().cycle().take(54).collect();
    let truth_word = trit_string(table.iter().rev().copied());
    let a = trit_string(queries.iter().map(|row| row[0]));
    let b = trit_string(queries.iter().map(|row| row[1]));
    let c = trit_string(queries.iter().map(|row| row[2]));
    let vm = run_program(&format!(
        r#"
.entry 0
.segment code, 0, rx
  LUT3 [table+2], [table], [a], [b], [c], 54
  HALT
.segment truth, 1000, rw
table: .word 0t{truth_word}
.zero 29
.segment inputs, 2000, r
a: .trits "{a}"
b: .trits "{b}"
c: .trits "{c}"
"#
    ));
    assert_eq!(trits(&vm, 1000, 2), table[..2]);
    assert_eq!(trits(&vm, 1002, 54), expected);
}

#[test]
fn reductions_match_integer_references_with_overlapping_outputs() {
    let activations = [HALF_WORD, 250, -HALF_WORD, -17, 2, 9];
    let coefficients = [2, -3, HALF_WORD, 7, -1, 8];
    let weights = [1, -1, -1, 0, 1, 0];
    let sum = activations.iter().copied().map(i128::from).sum();
    let dot = activations
        .iter()
        .zip(coefficients)
        .map(|(&a, b)| i128::from(a) * i128::from(b))
        .sum();
    let tdot = activations
        .iter()
        .zip(weights)
        .map(|(&a, b)| i128::from(a) * i128::from(b))
        .sum();
    let mut source = String::from(
        r#"
.entry 0
.segment code, 0, rx
  COPY [sum], [a], 162
  COPY [dot], [a], 162
  COPY [tdot], [a], 162
  SUM.27 [sum+27], [sum], 6
  DOT.27 [dot+54], [dot], [b], 6
  TDOT.27 [tdot+81], [tdot], [weights], 6
  TDOT.27 [weights], [a], [weights], 6
  HALT
.segment inputs, 2000, r
a:
"#,
    );
    append_words(&mut source, &activations);
    source.push_str("b:\n");
    append_words(&mut source, &coefficients);
    write!(
        source,
        "\n.segment results, 3000, rw\nsum: .reserve 162\ndot: .reserve 162\ntdot: .reserve 162\n\
         .segment signed_weights, 4000, rw\nweights: .trits \"{}\"\n.zero 21\n",
        trit_string(weights),
    )
    .unwrap();
    let vm = run_program(&source);
    for (base, offset, reference) in [(3000, 1, sum), (3162, 2, dot), (3324, 3, tdot)] {
        let mut expected = activations;
        expected[offset] = balanced_word(reference);
        expect_values(&vm, base, 27, &expected);
    }
    assert_eq!(word(&vm, 4000), balanced_word(tdot));
}

#[test]
fn explicit_carries_span_three_words_and_extend_an_exact_product() {
    let x = -HALF_WORD;
    let y = HALF_WORD - 2;
    for top in [HALF_WORD - 1, HALF_WORD] {
        let source = format!(
            r#"
.entry 0
.segment code, 0, rx
  ADDO.27 [sum], [carry], [positive], [one], 1
  ADDC.27 [sum+27], [carry+1], [positive+27], [zero], [carry], 1
  ADDC.27 [sum+54], [carry+2], [positive+54], [zero], [carry+1], 1
  SUBO.27 [diff], [carry+3], [negative], [one], 1
  SUBC.27 [diff+27], [carry+4], [negative+27], [zero], [carry+3], 1
  SUBC.27 [diff+54], [carry+5], [negative+54], [zero], [carry+4], 1
  MULW.27 [raw], [raw+27], [x], [y], 1
  ADDO.27 [product], [carry+6], [raw], [x], 1
  ADDC.27 [product+27], [carry+7], [raw+27], [zero], [carry+6], 1
  HALT
.segment inputs, 2000, r
positive: .word {HALF_WORD}
.word {HALF_WORD}
.word {top}
negative: .word -{HALF_WORD}
.word -{HALF_WORD}
.word -{top}
one: .word 1
zero: .word 0
x: .word {x}
y: .word {y}
.segment results, 3000, rw
sum: .reserve 81
diff: .reserve 81
raw: .reserve 54
product: .reserve 54
carry: .reserve 8
"#
        );
        let vm = run_program(&source);
        // The first two words wrap, carrying into the third word of each 81T integer.
        let overflow = i8::from(top == HALF_WORD);
        let high = if overflow == 0 { HALF_WORD } else { -HALF_WORD };
        expect_values(&vm, 3000, 27, &[-HALF_WORD, -HALF_WORD, high]);
        expect_values(&vm, 3081, 27, &[HALF_WORD, HALF_WORD, -high]);
        assert_eq!(
            trits(&vm, 3270, 8),
            [1, 1, overflow, -1, -1, -overflow, -1, 0]
        );

        // Add x to the low word of x*y and propagate its carry to form x*(y+1).
        for (address, expected) in [
            (3162, i128::from(x) * i128::from(y)),
            (3216, i128::from(x) * i128::from(y + 1)),
        ] {
            let low = word(&vm, address);
            let high = word(&vm, address + 27);
            assert_eq!(low, balanced_word(expected));
            assert_eq!(
                i128::from(low) + i128::from(high) * i128::from(RADIX),
                expected
            );
        }
    }
}

#[test]
fn nested_memory_frame_calls_return_inside_a_conditional_loop() {
    let (_, mut vm) = load_source(
        r#"
.entry start
.segment code, -5000, rx
start: FILL.27 [counter], 5, 1
loop:
  COPY [f_arg], [counter], 27
  JAL [main_ret], f
after_f:
  ADD.27 [total], [total], [f_result], 1
  SUB.27 [counter], [counter], [one], 1
  BRS.27 [counter], bad, verify, loop
verify:
  BRCMP.27 [total], [expected], bad, next, bad
done: HALT
bad: TRAP -99
f:
  BR3 [route], bad, bad, next
  ADD.27 [g_arg], [f_arg], [one], 1
  JAL [f_ret], g
after_g:
  ADD.27 [f_result], [g_result], [f_arg], 1
  JMP [main_ret]
g:
  MUL.27 [g_result], [g_arg], [factor], 1
  ADD.27 [calls], [calls], [one], 1
  NOP
  JMP [f_ret]
.segment constants, 1000, r
one: .word 1
factor: .word 2
expected: .word 55
route: .trit 1
.word after_f
.word after_g
.word done
.segment frames, 2000, rw
counter: .reserve 27
total: .reserve 27
f_arg: .reserve 27
f_result: .reserve 27
g_arg: .reserve 27
g_result: .reserve 27
calls: .reserve 27
main_ret: .reserve 27
f_ret: .reserve 27
"#,
    );
    let labels = values(&vm, 1082, 27, 3);
    halt(&mut vm, labels[2]);
    expect_values(&vm, 2000, 27, &[0, 55, 1, 5, 2, 4, 5, labels[0], labels[1]]);
}

fn assert_fault(vm: &mut Vm, pc: i64, kind: FaultKind, detail: Option<FaultDetail>) {
    assert_eq!(vm.pc(), pc);
    assert_eq!(vm.run(), ExecState::Faulted);
    assert_eq!(vm.exec_state().to_trit(), -1);
    assert_eq!(vm.pc(), pc);
    assert_eq!(vm.fault(), Some(&Fault { pc, kind, detail }));
}

#[test]
fn each_of_the_40_tasm_instructions_has_an_observable_execution_result() {
    // Each image starts with the instruction under test, followed by two HALTs.
    // The expected pair checks the destination and the secondary output word.
    let cases = [
        ("FILL.27 [d], -7, 1", -7, 0),
        ("COPY [d], [a], 27", 4, 0),
        ("ADD.27 [d], [a], [b], 1", 2, 0),
        ("SUB.27 [d], [a], [b], 1", 6, 0),
        ("MUL.27 [d], [a], [b], 1", -8, 0),
        ("DIV.27 [d], [a], [b], 1", -2, 0),
        ("REM.27 [d], [b], [a], 1", -2, 0),
        ("NEG.27 [d], [a], 1", -4, 0),
        ("ABS.27 [d], [b], 1", 2, 0),
        ("SIGN.27 [d], [b], 1", -1, 0),
        ("ADDO.3 [d], [e], [a], [b], 1", 2, 0),
        ("SUBO.3 [d], [e], [a], [b], 1", 6, 0),
        ("ADDC.3 [d], [e], [a], [b], [c], 1", 3, 0),
        ("SUBC.3 [d], [e], [a], [b], [c], 1", 7, 0),
        ("MULW.3 [d], [e], [a], [b], 1", -8, 0),
        ("DIVR.27 [d], [e], [b], [a], 1", 0, -2),
        ("NOT [d], [a], 1", -1, 0),
        ("AND [d], [a], [b+1], 1", -1, 0),
        ("OR [d], [a], [b+1], 1", 1, 0),
        ("XOR [d], [a], [c], 1", -1, 0),
        ("LUT3 [d], [table], [a], [b], [c], 1", 1, 0),
        ("SHL.3 [d], [a], 1, 1", 12, 0),
        ("SHR.3 [d], [a], 1, 1", 1, 0),
        ("ROL.3 [d], [a], 1, 1", 12, 0),
        ("ROR.3 [d], [a], 1, 1", 10, 0),
        ("REV.3 [d], [a], 1", 12, 0),
        ("CMP.27 [d], [a], [b], 1", 1, 0),
        ("EQ.27 [d], [a], [a], 1", 1, 0),
        ("SEL3.27 [d], [c], [b], [b], [a], 1", 4, 0),
        ("SUM.27 [d], [a], 1", 4, 0),
        ("DOT.27 [d], [a], [b], 1", -8, 0),
        ("TDOT.27 [d], [a], [b+1], 1", -4, 0),
        ("JMP target", 0, 0),
        ("JAL [d], target", 0, 0),
        ("BR3 [c], next, next, target", 0, 0),
        ("BRS.27 [a], next, next, target", 0, 0),
        ("BRCMP.27 [a], [b], next, next, target", 0, 0),
        ("NOP", 0, 0),
        ("HALT", 0, 0),
        ("TRAP -9", 0, 0),
    ];
    assert_eq!(cases.len(), 40);
    let p0_specs = OPCODE_SPECS
        .iter()
        .filter(|spec| spec.subop.is_none() && spec.opcode != btvm::isa::Opcode::SYSCALL);
    assert_eq!(cases.len(), p0_specs.clone().count());
    for ((instruction, mut d, e), spec) in cases.into_iter().zip(p0_specs) {
        let mnemonic = instruction.split(['.', ' ']).next().unwrap();
        assert_eq!(mnemonic, spec.mnemonic);
        let (program, mut vm) = load_source(&format!(
            r#"
.entry 0
.segment code, 0, rx
{instruction}
HALT
target: HALT
.segment data, 1000, rw
a: .word 4
b: .word -2
c: .word 1
d: .word 0
e: .word 0
table: .word {HALF_WORD}
"#
        ));
        let first_halt = program.segments[0].data.len() as i64 - 12;
        if mnemonic == "JAL" {
            d = first_halt;
        }
        match mnemonic {
            "TRAP" => assert_fault(
                &mut vm,
                0,
                FaultKind::SoftwareTrap,
                Some(FaultDetail::TrapCode(-9)),
            ),
            "HALT" => halt(&mut vm, 0),
            "JMP" | "JAL" | "BR3" | "BRS" | "BRCMP" => halt(&mut vm, first_halt + 6),
            _ => halt(&mut vm, first_halt),
        }
        assert_eq!(
            values(&vm, 1000, 27, 6),
            [4, -2, 1, d, e, HALF_WORD],
            "{instruction}"
        );
    }
}

#[test]
fn all_seven_synchronous_faults_preserve_pc_and_every_mapped_trit() {
    use FaultDetail::{Address, ElementIndex, TrapCode};
    use FaultKind::*;

    let upper = HALF_WORD - 1;
    for (instruction, kind, detail) in [
        (r#".trits "+---00""#, IllegalInstruction, None),
        (
            "ADD.3 [vector+1], [vector], [other], 2",
            IllegalOperand,
            None,
        ),
        (
            "DIVR.3 [quot], [rem], [vector], [divisor], 2",
            DivisionByZero,
            Some(ElementIndex(1)),
        ),
        (
            "FILL.3 [upper], 13, 1",
            AddressOverflow,
            Some(Address(i128::from(HALF_WORD) + 1)),
        ),
        (
            "FILL.3 [hole_edge], 13, 1",
            UnmappedMemory,
            Some(Address(2002)),
        ),
        (
            "FILL.3 [write_edge], 13, 1",
            AccessViolation,
            Some(Address(2102)),
        ),
        ("TRAP -1234", SoftwareTrap, Some(TrapCode(-1234))),
    ] {
        let (program, mut vm) = load_source(&format!(
            r#"
.entry 0
.segment code, 0, rx
{instruction}
.segment working, 1000, rw
vector: .triplet -7
.triplet 8
.triplet 2
other: .triplet -3
.triplet 5
divisor: .triplet 3
.triplet 0
quot: .triplet 6
.triplet -4
rem: .triplet -8
.triplet 11
.segment before_hole, 2000, rw
hole_edge: .trits "+-"
.segment before_guard, 2100, rw
write_edge: .trits "-0"
.segment guard, 2102, r
.trit -1
.segment top, {upper}, rw
upper: .trits "-+"
"#
        ));
        let snapshot: Vec<_> = program
            .segments
            .iter()
            .map(|segment| trits(&vm, segment.address, segment.memory_size as usize))
            .collect();
        assert_fault(&mut vm, program.entry, kind, detail);
        for (segment, expected) in program.segments.iter().zip(&snapshot) {
            assert_eq!(
                trits(&vm, segment.address, expected.len()),
                *expected,
                "{kind:?} modified segment at {}",
                segment.address
            );
        }
    }
}

#[test]
fn a_write_to_the_next_instruction_is_visible_to_its_first_fetch() {
    let (program, mut vm) = load_source(
        r#"
.entry start
.segment code, 0, rwx
start: FILL.3 [victim+17], -9, 1
victim: FILL.3 [abs9(1000)], 4, 1
done: HALT
.segment target_value, 1000, rw
.reserve 3
.segment labels, 1010, r
.word victim
.word done
"#,
    );
    let victim = word(&vm, 1010);
    let done = word(&vm, 1037);
    let mut expected_code = program.segments[0].data.clone();
    let immediate = victim as usize + 17; // 6T header and 11T abs9 descriptor
    assert_eq!(&expected_code[immediate..immediate + 3], [1, 1, 0]);
    expected_code[immediate..immediate + 3].copy_from_slice(&[0, 0, -1]);
    halt(&mut vm, done);
    expect_values(&vm, 1000, 3, &[-9]);
    assert_eq!(trits(&vm, 0, expected_code.len()), expected_code);
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("btvm-p0-{}-{time}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn cli(args: &[&OsStr]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_btvm"))
        .args(args)
        .output()
        .unwrap()
}

fn cli_ok(args: &[&OsStr]) -> String {
    let result = cli(args);
    assert_eq!(
        result.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(result.stderr.is_empty());
    String::from_utf8(result.stdout).unwrap()
}

fn tasm_cli_ok(args: &[&OsStr]) {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let status = tasm::cli::run_args(args.iter().copied(), &mut out, &mut err);
    assert_eq!(status, 0, "{}", String::from_utf8_lossy(&err));
    assert!(out.is_empty());
    assert!(err.is_empty());
}

#[test]
fn real_cli_assembles_round_trips_and_prints_memory_and_exit_codes() {
    let dir = TempDir::new();
    let source = dir.0.join("input file.tasm");
    let image = dir.0.join("original.tef");
    let text = dir.0.join("disassembly.tasm");
    let round = dir.0.join("round trip.tef");
    let tasm = r#"
.entry 0
.segment code, 0, rx
FILL.27 [result], 0t++0, 1
HALT
.segment data, -27, rw
result: .reserve 27
.segment guard, 1000, none
.trits "+-"
"#;
    fs::write(&source, tasm).unwrap();
    tasm_cli_ok(&["-o".as_ref(), image.as_os_str(), source.as_os_str()]);
    tasm_cli_ok(&[
        "-d".as_ref(),
        image.as_os_str(),
        "-o".as_ref(),
        text.as_os_str(),
    ]);
    tasm_cli_ok(&[text.as_os_str(), "-o".as_ref(), round.as_os_str()]);

    for removed in [
        &[
            "assemble".as_ref(),
            source.as_os_str(),
            "-o".as_ref(),
            image.as_os_str(),
        ][..],
        &[
            "disassemble".as_ref(),
            image.as_os_str(),
            "-o".as_ref(),
            text.as_os_str(),
        ][..],
    ] {
        let rejected = cli(removed);
        assert_eq!(rejected.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&rejected.stderr).contains("unknown command"));
    }

    let bytes = fs::read(&image).unwrap();
    let round_bytes = fs::read(&round).unwrap();
    assert_eq!(bytes, assemble_to_bytes(tasm).unwrap());
    assert_eq!(round_bytes, bytes);
    let (program, mut vm) = load_bytes(&round_bytes);
    let stop = program.segments[0].data.len() as i64 - 6;
    halt(&mut vm, stop);
    expect_values(&vm, -27, 27, &[12]);
    assert_eq!(trits(&vm, 1000, 2), [1, -1]);

    let stdout = cli_ok(&[
        "run".as_ref(),
        round.as_os_str(),
        "--memory".as_ref(),
        "-27:27".as_ref(),
        "--memory".as_ref(),
        "1000:2".as_ref(),
    ]);
    assert!(stdout.contains(&format!("PC={stop}")));
    assert!(stdout.contains("EXEC=0 (Halted)"));
    assert!(stdout.contains(&format!(
        "Memory [-27..=-1]: 0++{} (value=12)",
        "0".repeat(24)
    )));
    assert!(stdout.contains("Memory [1000..=1001]: +- (value=-2)"));

    let invalid = cli(&[
        "run".as_ref(),
        round.as_os_str(),
        "--memory".as_ref(),
        "invalid".as_ref(),
    ]);
    assert_eq!(invalid.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("invalid memory range"));
    let unmapped = cli(&[
        "run".as_ref(),
        round.as_os_str(),
        "--memory".as_ref(),
        "2000:1".as_ref(),
    ]);
    assert_eq!(unmapped.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&unmapped.stderr).contains("--memory 2000:1"));
}
