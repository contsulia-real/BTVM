use std::ffi::OsStr;
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

use btvm::btf::FloatFormat::{self, Float27, Float54};
use btvm::core::{BANK_SIZE, H, Trit, decode_balanced_i64, encode_balanced_int, h_bound, pow3};
use btvm::isa::{OPCODE_SPECS, Opcode, OpcodeGroup};
use btvm::tef::TefProgram;
use btvm::vm::{ExecState, Fault, FaultDetail, FaultKind, Vm};
use tasm::{assemble_to_bytes, disassemble_bytes};

fn load(source: &str) -> (TefProgram, String, Vm) {
    let bytes = assemble_to_bytes(source).unwrap_or_else(|error| panic!("{error}\n{source}"));
    load_bytes(&bytes)
}

fn load_bytes(bytes: &[u8]) -> (TefProgram, String, Vm) {
    let program = TefProgram::from_bytes(bytes).unwrap();
    let disassembly = disassemble_bytes(bytes).unwrap();
    assert_eq!(assemble_to_bytes(&disassembly).unwrap(), bytes);
    let vm = Vm::load(&program).unwrap();
    assert_eq!(vm.pc(), program.entry);
    assert_eq!(vm.exec_state(), ExecState::Running);
    (program, disassembly, vm)
}

fn halt(program: &TefProgram, vm: &mut Vm) {
    assert_eq!(vm.run(), ExecState::Halted, "{:?}", vm.fault());
    let code = &program.segments[0];
    assert_eq!(vm.pc(), code.address + code.data.len() as i64 - 6);
    assert_eq!(vm.fault(), None);
}

fn expect_fault(source: &str, kind: FaultKind, detail: Option<FaultDetail>) {
    let (program, _, mut vm) = load(source);
    assert_eq!(vm.run(), ExecState::Faulted);
    assert_eq!(vm.pc(), program.entry);
    assert_eq!(
        vm.fault(),
        Some(&Fault {
            kind,
            pc: program.entry,
            detail
        })
    );
    for segment in program.segments {
        let mut expected = segment.data;
        expected.resize(segment.memory_size as usize, 0);
        assert_eq!(
            vm.inspect_memory(segment.address.into(), expected.len())
                .unwrap(),
            expected,
            "modified segment at {}",
            segment.address
        );
    }
}

fn trit_string(trits: &[Trit]) -> String {
    trits
        .iter()
        .map(|&trit| ['-', '0', '+'][(trit + 1) as usize])
        .collect()
}

fn raw(trits: &[Trit]) -> String {
    format!(".trits \"{}\"", trit_string(trits))
}

fn bits(format: FloatFormat, mantissa: i128, exponent: i32) -> Vec<Trit> {
    let mut trits = encode_balanced_int(mantissa, format.precision() as usize).unwrap();
    trits.extend(encode_balanced_int(exponent.into(), format.exponent_width() as usize).unwrap());
    trits
}

// The integer fixtures are exactly representable in the chosen format.
fn integer(format: FloatFormat, n: i64) -> Vec<Trit> {
    let p = format.precision();
    let mut exponent = 0;
    let mut mantissa = i128::from(n) * pow3(p - 1);
    while mantissa.abs() > h_bound(p) {
        assert_eq!(mantissa % 3, 0);
        mantissa /= 3;
        exponent += 1;
    }
    bits(format, mantissa, exponent)
}

fn append_floats(source: &mut String, fields: &[Vec<Trit>]) {
    for field in fields {
        writeln!(source, "{}", raw(field)).unwrap();
    }
}

fn expect_floats(vm: &Vm, address: i64, expected: &[Vec<Trit>]) {
    let expected: Vec<_> = expected.iter().flatten().copied().collect();
    assert_eq!(
        vm.inspect_memory(address.into(), expected.len()).unwrap(),
        expected,
        "at {address}"
    );
}

fn expect_ints(vm: &Vm, address: i64, width: usize, expected: &[i64]) {
    let data = vm
        .inspect_memory(address.into(), width * expected.len())
        .unwrap();
    let values: Vec<_> = data
        .chunks_exact(width)
        .map(|t| decode_balanced_i64(t).unwrap())
        .collect();
    assert_eq!(values, expected, "at {address}");
}

#[test]
fn all_twelve_instructions_execute_in_both_modes_and_round_trip() {
    for (format, other, cvt) in [(Float27, Float54, "27to54"), (Float54, Float27, "54to27")] {
        let fw = format.total();
        let ow = other.total();
        let a = raw(&integer(format, 9));
        let b = raw(&integer(format, 3));
        let fraction = raw(&bits(format, -5 * pow3(format.precision() - 3), 1));
        let add = if format == Float27 {
            "FADD".into()
        } else {
            format!("FADD.{fw}")
        };
        let source = format!(
            ".entry start\n.segment code, -5000, rx\n\
             start: {add} [sum], [abs9(1000)], [b], q27(1)\n\
             FSUB.{fw} [diff], [a], [b], q9(1)\n\
             FMUL.{fw} [product], [a], [b], 1\n\
             FDIV.{fw} [quotient], [a], [b], 1\n\
             FNEG.{fw} [negated], [a], 1\n\
             FABS.{fw} [magnitude], [negated], 1\n\
             FSQRT.{fw} [root], [a], 1\n\
             FCMP.{fw} [relation], [ordered], [a], [b], 1\n\
             FCLASS.{fw} [class], [negated], 1\n\
             ITOF.{fw} [float], [int_input], 1\n\
             FTOI.{fw} [int_output], [fraction], 1\n\
             FCVT.{cvt} [converted], [a], 1\n\
             HALT\n\
             .segment inputs, 1000, r\na: {a}\nb: {b}\nfraction: {fraction}\n\
             int_input: .word -27\n\
             .segment results, 2000, rw\n\
             sum: .reserve {fw}\ndiff: .reserve {fw}\nproduct: .reserve {fw}\n\
             quotient: .reserve {fw}\nnegated: .reserve {fw}\nmagnitude: .reserve {fw}\n\
             root: .reserve {fw}\nfloat: .reserve {fw}\nconverted: .reserve {ow}\n\
             int_output: .reserve 27\nrelation: .reserve 1\nordered: .reserve 1\nclass: .reserve 3\n"
        );
        let (program, disassembly, mut vm) = load(&source);
        for mnemonic in [
            "FADD", "FSUB", "FMUL", "FDIV", "FNEG", "FABS", "FSQRT", "FCMP", "FCLASS", "ITOF",
            "FTOI",
        ] {
            assert!(disassembly.contains(&format!("\n{mnemonic}.{fw} ")));
        }
        assert!(disassembly.contains(&format!("\nFCVT.{cvt} ")));
        assert!(disassembly.contains("[abs9(1000)]"));
        assert!(disassembly.contains("[abs27(1000)]"));
        assert!(disassembly.contains("q27(1)"));
        assert!(disassembly.contains("q9(1)"));
        halt(&program, &mut vm);
        let values = [12, 6, 27, 3, -9, 9, 3, -27].map(|n| integer(format, n));
        expect_floats(&vm, 2000, &values);
        let converted = 2000 + 8 * fw as i64;
        expect_floats(&vm, converted, &[integer(other, 9)]);
        let int = converted + ow as i64;
        expect_ints(&vm, int, 27, &[-1]);
        expect_ints(&vm, int + 27, 1, &[1, 1]);
        expect_ints(&vm, int + 29, 3, &[-2]);
    }
}

#[test]
fn in_place_vectors_cross_zero_and_bank_boundaries() {
    let left = -5;
    let right = BANK_SIZE / 2 - 4;
    let ints = -BANK_SIZE / 2 - 8;
    for format in [Float27, Float54] {
        let fw = format.total();
        let mut source = format!(
            ".entry -2000\n.segment code, -2000, rx\n\
             FADD.{fw} [[abs9(500)]], [abs9({left})], [abs27({right})], [abs9(527)]\n\
             FNEG.{fw} [abs27({right})], [abs27({right})], 4\n\
             ITOF.27 [ints], [ints], 3\nCOPY [float_snapshot], [ints], 81\n\
             FTOI.27 [ints], [ints], 3\nHALT\n\
             .segment pointers, 500, r\n.word {left}\n.word 4\n\
             .segment words, {ints}, rw\nints: .word 2\n.word -9\n.word 1\n\
             .segment snapshot, 1000, w\nfloat_snapshot: .reserve 81\n\
             .segment left_vector, {left}, rw\n"
        );
        append_floats(&mut source, &[-2, 3, 4, 1].map(|n| integer(format, n)));
        writeln!(source, ".segment right_vector, {right}, rw").unwrap();
        append_floats(&mut source, &[7, -3, 2, -10].map(|n| integer(format, n)));
        let (program, disassembly, mut vm) = load(&source);
        assert!(disassembly.contains(&format!(
            "[[abs9(500)]], [abs9({left})], [abs27({right})], [abs9(527)]"
        )));
        halt(&program, &mut vm);
        expect_floats(&vm, left, &[5, 0, 6, -9].map(|n| integer(format, n)));
        expect_floats(&vm, right, &[-7, 3, -2, 10].map(|n| integer(format, n)));
        expect_floats(&vm, 1000, &[2, -9, 1].map(|n| integer(Float27, n)));
        expect_ints(&vm, ints, 27, &[2, -9, 1]);
    }
}

#[test]
fn classification_comparison_and_special_values_use_canonical_results() {
    for (format, other, cvt) in [(Float27, Float54, "27to54"), (Float54, Float27, "54to27")] {
        let fw = format.total();
        let emin = format.e_min();
        let espec = format.e_spec();
        let p = format.precision();
        let m = h_bound(p - 1) + 1;
        let nan = bits(format, 0, espec);
        let zero = bits(format, 0, 0);
        let inf = bits(format, 1, espec);
        let neg_inf = bits(format, -1, espec);
        let sub = bits(format, 1, emin);
        let neg_sub = bits(format, -1, emin);
        let normal = bits(format, m, 0);
        let neg_normal = bits(format, -m, 0);
        let a = [
            neg_inf.clone(),
            neg_normal.clone(),
            neg_sub.clone(),
            zero.clone(),
            sub.clone(),
            normal.clone(),
            inf.clone(),
            bits(format, 2, espec),
            bits(format, 0, 1),
            bits(format, 1, 0),
        ];
        let b = [
            inf.clone(),
            neg_normal.clone(),
            zero.clone(),
            zero.clone(),
            sub.clone(),
            zero.clone(),
            inf.clone(),
            zero.clone(),
            zero.clone(),
            zero.clone(),
        ];
        let size = a.len() * fw;
        let converted_size = a.len() * other.total();
        let mut source = format!(
            ".entry 0\n.segment code, 0, rx\n\
             FCLASS.{fw} [class], [a], 10\nFCMP.{fw} [relation], [ordered], [a], [b], 10\n\
             FADD.{fw} [sum], [a], [b], 10\nFMUL.{fw} [product], [a], [b], 10\n\
             FDIV.{fw} [quotient], [a], [b], 10\nFSQRT.{fw} [root], [a], 10\n\
             FNEG.{fw} [negated], [a], 10\nFABS.{fw} [absolute], [a], 10\n\
             FCVT.{cvt} [converted], [a], 10\nHALT\n\
             .segment tags, 1000, w\nclass: .reserve 30\nrelation: .reserve 10\nordered: .reserve 10\n\
             .segment computed, 2000, w\nsum: .reserve {size}\nproduct: .reserve {size}\n\
             quotient: .reserve {size}\nroot: .reserve {size}\nnegated: .reserve {size}\n\
             absolute: .reserve {size}\nconverted: .reserve {converted_size}\n\
             .segment inputs, 6000, r\na:\n"
        );
        append_floats(&mut source, &a);
        writeln!(source, "b:").unwrap();
        append_floats(&mut source, &b);
        let (program, _, mut vm) = load(&source);
        halt(&program, &mut vm);
        expect_ints(&vm, 1000, 3, &[-3, -2, -1, 0, 1, 2, 3, 4, 4, 4]);
        expect_ints(&vm, 1030, 1, &[-1, 0, -1, 0, 0, 1, 0, 0, 0, 0]);
        expect_ints(&vm, 1040, 1, &[1, 1, 1, 1, 1, 1, 1, -1, -1, -1]);
        let address =
            |operation: i64, element: i64| 2000 + operation * size as i64 + element * fw as i64;
        expect_floats(&vm, address(0, 0), std::slice::from_ref(&nan)); // -inf + inf
        expect_floats(
            &vm,
            address(0, 4),
            &[bits(format, 2, emin), normal, inf.clone()],
        );
        expect_floats(&vm, address(1, 0), std::slice::from_ref(&neg_inf));
        expect_floats(&vm, address(1, 4), std::slice::from_ref(&zero)); // subnormal underflow
        expect_floats(
            &vm,
            address(2, 2),
            &[
                neg_inf.clone(),
                nan.clone(),
                integer(format, 1),
                inf.clone(),
                nan.clone(),
            ],
        );
        expect_floats(
            &vm,
            address(3, 0),
            &[nan.clone(), nan.clone(), nan.clone(), zero],
        );
        expect_floats(&vm, address(3, 6), std::slice::from_ref(&inf));
        expect_floats(&vm, address(4, 4), std::slice::from_ref(&neg_sub));
        expect_floats(&vm, address(5, 0), &[inf, bits(format, m, 0), sub]);
        for operation in 0..6 {
            expect_floats(
                &vm,
                address(operation, 7),
                &[nan.clone(), nan.clone(), nan.clone()],
            );
        }
        expect_floats(
            &vm,
            2000 + 6 * size as i64,
            &[bits(other, -1, other.e_spec())],
        );
        expect_floats(
            &vm,
            2000 + 6 * size as i64 + 6 * other.total() as i64,
            &[
                bits(other, 1, other.e_spec()),
                bits(other, 0, other.e_spec()),
                bits(other, 0, other.e_spec()),
                bits(other, 0, other.e_spec()),
            ],
        );
    }
}

#[test]
fn exponent_midpoints_round_toward_zero_and_above_midpoints_round_up() {
    for format in [Float27, Float54] {
        let fw = format.total();
        let p = format.precision();
        let max = h_bound(p);
        let unit = pow3(p - 1);
        let mut source = format!(
            ".entry 0\n.segment code, 0, rx\nFADD.{fw} [d], [a], [b], 6\nHALT\n\
             .segment input, 1000, r\na:\n"
        );
        let mut expected = Vec::new();
        for sign in [1, -1] {
            append_floats(&mut source, &vec![bits(format, sign * max, 0); 3]);
        }
        writeln!(source, "b:").unwrap();
        for sign in [1, -1] {
            for delta in [-1, 0, 1] {
                writeln!(
                    source,
                    "{}",
                    raw(&bits(format, sign * (unit + delta), 1 - p as i32))
                )
                .unwrap();
                let (mantissa, exponent) = if delta <= 0 {
                    (max, 0)
                } else {
                    (h_bound(p - 1) + 1, 1)
                };
                expected.push(bits(format, sign * mantissa, exponent));
            }
        }
        writeln!(source, ".segment output, 2000, w\nd: .reserve {}", 6 * fw).unwrap();
        let (program, _, mut vm) = load(&source);
        halt(&program, &mut vm);
        expect_floats(&vm, 2000, &expected);
    }

    let p = Float27.precision();
    let max = h_bound(p);
    let scale = pow3(Float54.precision() - p - 1);
    let source = format!(
        ".entry 0\n.segment code, 0, rx\nFCVT.54to27 [output], [input], 2\nHALT\n\
         .segment data, 1000, r\ninput: {}\n{}\n\
         .segment result, 2000, w\noutput: .reserve 54\n",
        raw(&bits(Float54, (max + 1) * scale, 1)),
        raw(&bits(Float54, (max + 1) * scale + 1, 1)),
    );
    let (program, _, mut vm) = load(&source);
    halt(&program, &mut vm);
    expect_floats(
        &vm,
        2000,
        &[bits(Float27, max, 0), bits(Float27, h_bound(p - 1) + 1, 1)],
    );
}

#[test]
fn ftoi_faults_at_the_first_invalid_element_and_commits_nothing() {
    for format in [Float27, Float54] {
        let fw = format.total();
        let overflow = if format == Float54 { H + 1 } else { 2 * H + 1 };
        let espec = format.e_spec();
        let bad_values = [
            bits(format, 0, espec),
            bits(format, 0, 1),
            bits(format, 1, espec),
            bits(format, -1, espec),
            integer(format, overflow),
            integer(format, -overflow),
        ];
        for (index, invalid) in bad_values.into_iter().enumerate() {
            let k = 1 + index % 2;
            let mut values = [
                integer(format, -2),
                integer(format, 5),
                integer(format, -3),
                bits(format, 0, espec),
            ];
            values[k] = invalid;
            // The aliased Float27 case checks that even the input remains unchanged.
            let dst = if format == Float27 && index % 2 == 0 {
                "a"
            } else {
                "d"
            };
            let mut source = format!(
                ".entry -100\n.segment code, -100, rx\nFTOI.{fw} [{dst}], [a], 4\nHALT\n\
                 .segment input, 1000, rw\na:\n"
            );
            append_floats(&mut source, &values);
            source.push_str(".segment result, 2000, w\nd: .word 5\n.word -7\n.word 10\n.word 20\n");
            expect_fault(
                &source,
                FaultKind::InvalidFloatConversion,
                Some(FaultDetail::ElementIndex(k as i64)),
            );
        }
    }

    let source = format!(
        ".entry 0\n.segment code, 0, rx\nFTOI.54 [d], [a], 2\nHALT\n\
         .segment input, 1000, r\na: {}\n{}\n.segment result, 2000, w\nd: .reserve 54\n",
        raw(&integer(Float54, H)),
        raw(&integer(Float54, -H)),
    );
    let (program, _, mut vm) = load(&source);
    halt(&program, &mut vm);
    expect_ints(&vm, 2000, 27, &[H, -H]);
}

#[test]
fn float_mixed_widths_and_double_outputs_reject_overlapping_ranges() {
    for instruction in [
        "FCLASS.27 [x], [x], 1",
        "FCMP.27 [x], [x], [y], [y], 2",
        "FCMP.54 [x], [abs9(1001)], [y], [y], 2",
        "FCMP.54 [x], [y], [abs9(999)], [5000], 2",
        "FCVT.27to54 [x], [x], 1",
        "FCVT.54to27 [x], [x], 1",
        "ITOF.54 [x], [abs9(1030)], 1",
        "FTOI.54 [abs9(1030)], [x], 1",
        "FADD.54 [x], [abs9(1053)], [y], 1",
    ] {
        let source = format!(
            ".entry 0\n.segment code, 0, rx\n{instruction}\nHALT\n\
             .segment storage, 999, rw\n.trit 1\nx: .reserve 200\n\
             .segment inputs, 5000, rw\ny: .reserve 200\n"
        );
        expect_fault(&source, FaultKind::IllegalOperand, None);
    }
}

#[test]
fn float_fault_priority_checks_resolution_ranges_overlap_conversion_then_next_pc() {
    use FaultKind::*;
    for (instruction, kind, address) in [
        (
            "FTOI.54 [[7000]], [[8000]], [9000]",
            UnmappedMemory,
            Some(7000),
        ),
        (
            "FTOI.54 [6000], [[8000]], [9000]",
            UnmappedMemory,
            Some(8000),
        ),
        ("FTOI.54 [6000], [8000], [9000]", UnmappedMemory, Some(9000)),
        ("FTOI.54 [6000], [8000], 0", IllegalOperand, None),
        ("FTOI.54 [1000], [8000], 1", AccessViolation, Some(1000)),
        (
            "FCMP.54 [2000], [2000], [8000], [9000], 1",
            UnmappedMemory,
            Some(8000),
        ),
        ("FTOI.54 [2000], [2000], 1", IllegalOperand, None),
    ] {
        let source = format!(
            ".entry 0\n.segment code, 0, rx\n{instruction}\nHALT\n\
             .segment read_only, 1000, r\n.reserve 54\n\
             .segment data, 2000, rw\n{}\n",
            raw(&bits(Float54, 0, Float54.e_spec()))
        );
        expect_fault(&source, kind, address.map(FaultDetail::Address));
    }

    let instruction = "FTOI.54 [abs27(2000)], [abs27(1000)], q27(1)";
    let code_len = 9 + 2 * 29 + 28;
    let pc = H - code_len + 1;
    for (value, kind, detail) in [
        (
            bits(Float54, 0, Float54.e_spec()),
            InvalidFloatConversion,
            FaultDetail::ElementIndex(0),
        ),
        (
            integer(Float54, 9),
            AddressOverflow,
            FaultDetail::Address(i128::from(H) + 1),
        ),
    ] {
        let source = format!(
            ".entry {pc}\n.segment code, {pc}, x\n{instruction}\n\
             .segment input, 1000, r\n{}\n.segment result, 2000, w\n.word 10\n",
            raw(&value)
        );
        expect_fault(&source, kind, Some(detail));
    }
}

#[test]
fn illegal_float_headers_and_unassigned_opcode_80_round_trip_as_raw_trits() {
    for (id, mode, subop) in [
        (78, Some(-4), None),
        (78, Some(2), None),
        (78, Some(4), None),
        (78, Some(0), Some(-13)),
        (78, Some(1), Some(-1)),
        (78, Some(1), Some(12)),
        (78, Some(0), Some(13)),
        (80, None, None),
    ] {
        let mut header = encode_balanced_int(id - 40, 4).unwrap();
        if let Some(mode) = mode {
            header.extend(encode_balanced_int(mode, 2).unwrap());
        }
        if let Some(subop) = subop {
            header.extend(encode_balanced_int(subop, 3).unwrap());
        }
        let raw_header = raw(&header);
        let source = format!(".entry 0\n.segment code, 0, x\n{raw_header}\nHALT\n");
        let (_, disassembly, _) = load(&source);
        assert!(
            disassembly.contains(&format!("\n{raw_header}\n")),
            "{disassembly}"
        );
        expect_fault(&source, FaultKind::IllegalInstruction, None);
    }
}

#[test]
fn tasm_accepts_only_the_suffixes_for_each_float_opcode() {
    for spec in OPCODE_SPECS
        .iter()
        .filter(|spec| spec.group == OpcodeGroup::Float)
    {
        let name = spec.mnemonic;
        let args = format!("{}1", "[0], ".repeat(spec.operands.len() - 1));
        let assemble = |suffix| {
            assemble_to_bytes(&format!(
                ".entry 0\n.segment code, 0, x\n{name}{suffix} {args}\n"
            ))
        };
        if spec.opcode == Opcode::FCVT {
            for suffix in ["", ".1", ".3", ".9", ".27", ".54"] {
                assert!(assemble(suffix).is_err(), "{name}{suffix}");
            }
            assert!(assemble(".27to54").is_ok());
            assert!(assemble(".54to27").is_ok());
        } else {
            for suffix in [".1", ".3", ".9", ".27to54", ".54to27"] {
                assert!(assemble(suffix).is_err(), "{name}{suffix}");
            }
            assert_eq!(assemble("").unwrap(), assemble(".27").unwrap());
            assert!(assemble(".54").is_ok());
        }
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("btvm-p1a-{}-{time}", std::process::id()));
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

fn tasm_file(disassemble: bool, input: &Path, output: &Path) {
    let mut args: Vec<&OsStr> = Vec::new();
    if disassemble {
        args.push("--disassemble".as_ref());
    }
    args.extend([input.as_os_str(), "-o".as_ref(), output.as_os_str()]);
    let mut out = Vec::new();
    let mut err = Vec::new();
    let status = tasm::cli::run_args(args, &mut out, &mut err);
    assert_eq!(status, 0, "{}", String::from_utf8_lossy(&err));
    assert!(out.is_empty());
    assert!(err.is_empty());
}

#[test]
fn real_cli_round_trips_and_prints_memory_and_conversion_faults() {
    let dir = TempDir::new();
    let source_path = dir.0.join("float input.tasm");
    let image = dir.0.join("float.tef");
    let disassembly = dir.0.join("disassembly.tasm");
    let round = dir.0.join("round trip.tef");
    let code = ".entry -500\n.segment code, -500, x\n";
    let source = format!(
        "{code}ITOF.54 [tmp], [src], 1\nFADD.54 [tmp], [tmp], [tmp], 1\n\
         FTOI.54 [dst], [tmp], 1\nHALT\n.segment data, 1000, rw\n\
         src: .word 7\ndst: .reserve 27\ntmp: .reserve 54\n"
    );
    fs::write(&source_path, &source).unwrap();
    tasm_file(false, &source_path, &image);
    tasm_file(true, &image, &disassembly);
    tasm_file(false, &disassembly, &round);
    let bytes = fs::read(&round).unwrap();
    assert_eq!(bytes, fs::read(&image).unwrap());
    assert_eq!(bytes, assemble_to_bytes(&source).unwrap());
    let (program, text, mut vm) = load_bytes(&bytes);
    assert_eq!(text, fs::read_to_string(&disassembly).unwrap());
    halt(&program, &mut vm);
    expect_ints(&vm, 1027, 27, &[14]);
    expect_floats(&vm, 1054, &[integer(Float54, 14)]);
    let result = cli(&[
        "run".as_ref(),
        round.as_os_str(),
        "--memory".as_ref(),
        "1027:27".as_ref(),
        "--memory".as_ref(),
        "1054:54".as_ref(),
    ]);
    assert_eq!(result.status.code(), Some(0));
    assert!(result.stderr.is_empty());
    let stdout = String::from_utf8(result.stdout).unwrap();
    assert!(stdout.contains(&format!("PC={}\nEXEC=0 (Halted)", vm.pc())));
    assert!(stdout.contains("Memory [1027..=1053]:"));
    assert!(stdout.contains("(value=14)"));
    assert!(stdout.contains(&format!(
        "Memory [1054..=1107]: {}",
        trit_string(&integer(Float54, 14))
    )));

    let source = format!(
        "{code}FTOI.54 [out], [input], 2\nHALT\n\
         .segment data, 1000, r\ninput: {}\n{}\n\
         .segment result, 2000, w\nout: .word 42\n.word -5\n",
        raw(&integer(Float54, 7)),
        raw(&bits(Float54, 0, Float54.e_spec())),
    );
    expect_fault(
        &source,
        FaultKind::InvalidFloatConversion,
        Some(FaultDetail::ElementIndex(1)),
    );
    fs::write(&source_path, &source).unwrap();
    tasm_file(false, &source_path, &image);
    let result = cli(&[
        "run".as_ref(),
        image.as_os_str(),
        "--memory".as_ref(),
        "2000:27".as_ref(),
    ]);
    assert_eq!(result.status.code(), Some(1));
    assert!(result.stderr.is_empty());
    let stdout = String::from_utf8(result.stdout).unwrap();
    assert!(stdout.contains(
        "PC=-500\nEXEC=-1 (Faulted)\nFault=InvalidFloatConversion at PC=-500 element index=1"
    ));
    assert!(stdout.contains("Memory [2000..=2026]:"));
    assert!(stdout.contains("(value=42)"));
}
