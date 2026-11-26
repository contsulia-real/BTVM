//! Deterministic integration properties. Each group has its own replay seed.
#![forbid(unsafe_code)]

use btvm::assembler::{assemble, assemble_to_bytes};
use btvm::btf::*;
use btvm::core::{
    decode_balanced_int, encode_balanced_i64, encode_balanced_into, h_bound, pack_5trits,
    unpack_5trits, Width, BANK_SIZE, H, M,
};
use btvm::disassembler::{disassemble, disassemble_bytes};
use btvm::isa::*;
use btvm::tef::{TefProgram, TEF_HEADER_TRITS, TEF_SEGMENT_HEADER_TRITS};
use btvm::vm::{ExecState, ScheduleMode, Vm};
use std::fmt::Write;

struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, limit: usize) -> usize {
        (self.next() % limit as u64) as usize
    }

    fn balanced(&mut self, width: u32) -> i64 {
        let bound = h_bound(width) as i64;
        (self.next() % (2 * bound + 1) as u64) as i64 - bound
    }

    fn shuffle<T>(&mut self, values: &mut [T]) {
        for i in (1..values.len()).rev() {
            values.swap(i, self.below(i + 1));
        }
    }
}

fn check_image(bytes: &[u8], case: usize) -> bool {
    match (TefProgram::from_bytes(bytes), disassemble_bytes(bytes)) {
        (Ok(program), Ok(source)) => {
            assert_eq!(program.to_bytes().unwrap(), bytes, "image {case}");
            assert_eq!(source, disassemble(&program), "image {case}");
            assert_eq!(assemble_to_bytes(&source).unwrap(), bytes, "image {case}");
            true
        }
        (Err(a), Err(b)) => {
            assert_eq!(a, b, "image {case}");
            false
        }
        results => panic!("image {case}: inconsistent readers: {results:?}"),
    }
}

#[test]
fn malformed_tef_images() {
    let mut rng = SplitMix64(0x7465_6601);
    for case in 0..2056 {
        let bytes: Vec<_> = (0..case % 257).map(|_| rng.next() as u8).collect();
        check_image(&bytes, case);
    }

    let program =
        assemble(".entry 100\n.segment code, 100, rx\nHALT\n.segment data, -2, rw\n.word 17")
            .unwrap();
    let base = program.to_bytes().unwrap();
    let raw: Vec<_> = base
        .iter()
        .flat_map(|&b| unpack_5trits(b).unwrap())
        .collect();
    let seg = TEF_HEADER_TRITS;
    let data = seg + TEF_SEGMENT_HEADER_TRITS;
    let second = data + program.segments[0].data.len();
    let logical_end = second + TEF_SEGMENT_HEADER_TRITS + 27;
    assert!(logical_end < raw.len());
    for case in 0..640 {
        let mut bytes = base.clone();
        let kind = case % 16;
        match kind {
            0 | 1 => {
                let start = rng.below(bytes.len());
                for n in 0..=kind {
                    let i = (start + n) % bytes.len();
                    bytes[i] ^= 1 << rng.below(8);
                }
            }
            2 => bytes.truncate(rng.below(bytes.len())),
            3 => bytes.push(rng.next() as u8),
            4 => {
                let i = rng.below(bytes.len());
                bytes[i] = 243 + (case / 16 % 13) as u8;
            }
            _ => {
                let mut trits = raw.clone();
                let large = if case / 16 % 2 == 0 {
                    M
                } else {
                    rng.balanced(30)
                };
                let (offset, width, value) = match kind {
                    5 => (0, 9, 0),
                    6 => (9, 3, -13),
                    7 => (39, 30, large),
                    8 => (seg + 27, 30, large),
                    9 => (seg + 57, 30, large),
                    10 => (seg + 87 + rng.below(3), 1, -1),
                    11 => (second, 27, 100 + rng.below(6) as i64),
                    12 => (12, 27, -2),
                    13 => (12, 27, H),
                    14 => (logical_end, 1, 1),
                    // Always valid, to exercise the successful mutation path.
                    _ => (second + TEF_SEGMENT_HEADER_TRITS, 27, rng.balanced(27)),
                };
                encode_balanced_into(value.into(), &mut trits[offset..offset + width]).unwrap();
                bytes = trits
                    .as_chunks::<5>()
                    .0
                    .iter()
                    .copied()
                    .map(pack_5trits)
                    .collect();
            }
        }
        let accepted = check_image(&bytes, 2056 + case);
        if kind == 15 {
            assert!(accepted);
        }
        if matches!(kind, 2..=6 | 10..=14) {
            assert!(!accepted, "mutation {case}");
        }
    }
}

fn address(rng: &mut SplitMix64) -> AddrDesc {
    use AddrDesc::*;
    let short = rng.balanced(9) as i16;
    let long = if rng.below(2) == 0 {
        short.into()
    } else {
        rng.balanced(27)
    };
    match rng.below(12) {
        0 => Absolute9(short),
        1 => Absolute27(long),
        2 => PcRelative9(short),
        3 => PcRelative27(long),
        4 => IndirectAbsolute9(short),
        5 => IndirectAbsolute27(long),
        6 => IndirectPcRelative9(short),
        7 => IndirectPcRelative27(long),
        8 => FpRelative9(short),
        9 => FpRelative27(long),
        10 => IndirectFpRelative9(short),
        _ => IndirectFpRelative27(long),
    }
}

fn instruction(spec: &OpcodeSpec, rng: &mut SplitMix64) -> Instruction {
    let width = if spec.has_width {
        [Width::W1, Width::W3, Width::W9, Width::W27][rng.below(4)]
    } else {
        Width::W27
    };
    let mode = if spec.group == OpcodeGroup::Float {
        InstructionMode::Float([FloatFormat::Float27, FloatFormat::Float54][rng.below(2)])
    } else {
        InstructionMode::Int(width)
    };
    let operands = spec
        .operands
        .iter()
        .map(|kind| match kind {
            OperandKind::Addr => Operand::Addr(address(rng)),
            OperandKind::Target { allow_next: true } if rng.below(3) == 0 => {
                Operand::Target(TargetDesc::Next)
            }
            OperandKind::Target { .. } => Operand::Target(TargetDesc::Addr(address(rng))),
            OperandKind::Quantity => Operand::Quantity(match rng.below(3) {
                0 => QtyDesc::Imm9(rng.balanced(9) as i16),
                1 => QtyDesc::Imm27(rng.balanced(9)),
                _ => QtyDesc::Indirect(address(rng)),
            }),
            OperandKind::ModeImmediate => Operand::Immediate(rng.balanced(width.trits())),
            OperandKind::WordImmediate => Operand::Immediate(rng.balanced(27)),
        })
        .collect();
    Instruction {
        opcode: spec.opcode,
        mode,
        operands,
    }
}

#[test]
fn mixed_instruction_streams() {
    let mut rng = SplitMix64(0x6973_6102);
    let template = assemble(".entry -1000\n.segment code, -1000, rx\nNOP\n.segment neg, -8000, w\n.trit -1\n.segment data, 20000, rw\n.word 0\n.segment ro, 21000, r\n.trit 1\n.segment hole, 22000, none\n.reserve 9").unwrap();
    for case in 0..16 {
        let mut program = template.clone();
        let mut chunks: Vec<_> = OPCODE_SPECS
            .iter()
            .map(|spec| encode_instruction(&instruction(spec, &mut rng)))
            .collect();
        for (id, mode, subop) in [
            (80, 0, None),
            (78, -1, None),
            (79, 2, Some(0)),
            (78, 0, Some(12)),
            (79, 0, Some(8)),
        ] {
            let mut raw = encode_balanced_i64(id - 40, 4).unwrap();
            raw.extend(encode_balanced_i64(mode, 2).unwrap());
            if let Some(subop) = subop {
                raw.extend(encode_balanced_i64(subop, 3).unwrap());
            }
            chunks.push(raw);
        }
        rng.shuffle(&mut chunks);
        let mut tail = encode_instruction(&instruction(&OPCODE_SPECS[0], &mut rng));
        tail.truncate(1 + rng.below(tail.len() - 1));
        chunks.push(tail);
        program.segments[0].data = chunks.concat();
        for segment in &mut program.segments {
            segment.memory_size = segment.data.len() as i64 + 1 + rng.below(90) as i64;
        }
        rng.shuffle(&mut program.segments);
        let bytes = program.to_bytes().unwrap();
        assert_eq!(
            assemble_to_bytes(&disassemble_bytes(&bytes).unwrap()).unwrap(),
            bytes,
            "stream {case}"
        );
    }
}

fn sample_float(fmt: FloatFormat, rng: &mut SplitMix64, kind: usize) -> DecodedFloat {
    use DecodedFloat::*;
    let max = h_bound(fmt.precision());
    let min = h_bound(fmt.precision() - 1) + 1;
    let bits = (u128::from(rng.next()) << 64) | u128::from(rng.next());
    let normal = min + (bits % (max - min + 1) as u128) as i128;
    let exp = fmt.e_min() + rng.below((fmt.e_max() - fmt.e_min() + 1) as usize) as i32;
    let (mag, exp) = match kind % 16 {
        0 => (0, 0),
        1 => (1, fmt.e_spec()),
        2 => (0, fmt.e_spec()),
        3 => (normal, fmt.e_spec()), // payload NaN
        4 => (1, 1),                 // unnormalized
        5 => (0, fmt.e_max()),
        6 => (1 + (bits % (min - 1) as u128) as i128, fmt.e_min()),
        7 => (normal, fmt.e_min()),
        8 => (normal, fmt.e_max()),
        9 => (max, fmt.e_max()),
        10 => (1, fmt.e_min()),
        11 => (min, exp),
        _ => (normal, exp),
    };
    let sign = if rng.below(2) == 0 { 1 } else { -1 };
    let mut raw = [0; 54];
    let (m, e) = raw[..fmt.total()].split_at_mut(fmt.precision() as usize);
    encode_balanced_into(mag * i128::from(sign), m).unwrap();
    encode_balanced_into(exp.into(), e).unwrap();
    let value = fmt.decode(&raw[..fmt.total()]);
    let expected = match kind % 16 {
        0 => Zero,
        1 => Inf(sign),
        2..=5 => NaN,
        _ => Finite {
            sign,
            mag: mag as u128,
            exp,
        },
    };
    assert_eq!(value, expected);
    if value != NaN {
        let mut encoded = [0; 54];
        assert!(fmt.encode_into(value, &mut encoded[..fmt.total()]));
        assert_eq!(encoded, raw);
    }
    value
}

fn canonical(value: DecodedFloat, fmt: FloatFormat) {
    let mut raw = [0; 54];
    let raw = &mut raw[..fmt.total()];
    assert!(fmt.encode_into(value, raw));
    assert_eq!(fmt.decode(raw), value);
    if value == DecodedFloat::NaN {
        let (m, e) = raw.split_at(fmt.precision() as usize);
        assert!(m.iter().all(|&t| t == 0));
        assert_eq!(decode_balanced_int(e).unwrap(), i128::from(fmt.e_spec()));
    }
}

fn check_root(x: DecodedFloat, root: DecodedFloat, fmt: FloatFormat) {
    use DecodedFloat::*;
    if x == Zero {
        assert_eq!(root, Zero);
        return;
    }
    let Finite {
        sign: 1,
        mag: input,
        exp: input_exp,
    } = x
    else {
        return;
    };
    let Finite { sign: 1, mag, exp } = root else {
        panic!("sqrt({x:?}) = {root:?}")
    };
    let min = h_bound(fmt.precision() - 1) as u128 + 1;
    let max = h_bound(fmt.precision()) as u128;
    assert!((min..=max).contains(&mag));
    // Twice the midpoint with each neighbor, in the finer of the two units.
    // At a change of exponent the step spans two fine units instead of one.
    let lower = if mag == min {
        (max + 3 * mag, exp - 1)
    } else {
        (2 * mag - 1, exp)
    };
    let upper = if mag == max {
        (mag + 3 * min, exp)
    } else {
        (2 * mag + 1, exp)
    };
    let compare = |(mid, e): (u128, i32)| {
        // Compare 4*x to the squared doubled midpoint in integer units.
        // Two base-3^24 limbs hold the midpoint even for Float54.
        const BASE: u128 = 3_u128.pow(24);
        let (a, b) = (mid / BASE, mid % BASE);
        let low = b * b;
        let middle = 2 * a * b + low / BASE;
        let high = a * a + middle / BASE;
        let square = [high / BASE, high % BASE, middle % BASE, low % BASE];
        let shift = input_exp - 2 * e + fmt.precision() as i32 - 1;
        assert!((0..96).contains(&shift));
        let mut scaled = 4 * input * 3_u128.pow(shift as u32 % 24);
        let mut exact = [0; 4];
        for digit in exact[..4 - shift as usize / 24].iter_mut().rev() {
            *digit = scaled % BASE;
            scaled /= BASE;
        }
        assert_eq!(scaled, 0);
        exact.cmp(&square)
    };
    // Ties choose the smaller magnitude.
    assert!(
        compare(lower).is_gt() && !compare(upper).is_gt(),
        "{fmt:?} sqrt({x:?}) = {root:?}"
    );
}

#[test]
fn soft_float_properties() {
    use DecodedFloat::*;
    use FloatFormat::*;
    let mut rng = SplitMix64(0x6274_6603);
    for (fmt, other) in [(Float27, Float54), (Float54, Float27)] {
        for case in 0..3072 {
            let a = sample_float(fmt, &mut rng, case);
            let b_kind = rng.below(16);
            let c_kind = rng.below(16);
            let b = sample_float(fmt, &mut rng, b_kind);
            let c = sample_float(fmt, &mut rng, c_kind);
            let v = match case % 8 {
                0 => H,
                1 => -H,
                2 => rng.balanced(3),
                3 => rng.balanced(15),
                _ => rng.balanced(27),
            };
            let sum = fadd(a, b, fmt);
            let prod = fmul(a, b, fmt);
            let diff = fsub(a, b, fmt);
            let root = fsqrt(a, fmt);
            let integer = itof(v, fmt);
            for out in [
                sum,
                prod,
                diff,
                fdiv(a, b, fmt),
                fneg(a),
                fabs(a),
                root,
                integer,
            ] {
                canonical(out, fmt);
            }
            let converted = fcvt(a, fmt, other);
            canonical(converted, other);
            if fmt == Float27 {
                assert_eq!(fcvt(converted, other, fmt), a);
            }
            if fmt == Float54 {
                assert_eq!(ftoi(integer), Ok(v));
            }
            if let Ok(n) = ftoi(a) {
                assert!((-H..=H).contains(&n));
            }
            assert_eq!(sum, fadd(b, a, fmt));
            assert_eq!(prod, fmul(b, a, fmt));
            assert_eq!(diff, fadd(a, fneg(b), fmt));
            if a != NaN {
                assert_eq!(fneg(fneg(a)), a);
                assert_eq!(fabs(fneg(a)), fabs(a));
            }
            let class = match a {
                Zero => 0,
                NaN => 4,
                Inf(s) => 3 * s,
                Finite { sign, mag, .. } => {
                    sign * if mag > h_bound(fmt.precision() - 1) as u128 {
                        2
                    } else {
                        1
                    }
                }
            };
            assert_eq!(fclass(a), class);
            let (rel, ord) = fcmp(a, b);
            assert_eq!(ord, if a == NaN || b == NaN { -1 } else { 1 });
            assert_eq!(fcmp(b, a), (-rel, ord));
            let (bc, ordered) = fcmp(b, c);
            if ord == 1 && ordered == 1 && rel <= 0 && bc <= 0 {
                let ac = fcmp(a, c);
                assert_eq!(ac.1, 1);
                assert!(ac.0 <= rel.min(bc));
            }
            check_root(a, root, fmt);
        }
    }
}

fn workers(count: usize) -> String {
    let mut source = String::from(".entry 0\n.segment main, 0, x\n");
    for i in 0..count {
        writeln!(source, "SPAWN [id{i}], work{i}, [0]").unwrap();
    }
    for i in 0..count {
        writeln!(source, "JOIN [status{i}], [id{i}]").unwrap();
    }
    source.push_str("HALT\n.segment control, 4000, rw\n");
    for i in 0..count {
        writeln!(source, "id{i}: .word 0\nstatus{i}: .trit 1").unwrap();
    }
    source
}

fn run(program: &TefProgram, mode: ScheduleMode, count: usize) -> Vm {
    let mut vm = Vm::load(program).unwrap();
    vm.set_schedule_mode(mode);
    assert_eq!(vm.run(), ExecState::Halted);
    assert_eq!(vm.controllers().len(), count + 1);
    assert!(vm
        .controllers()
        .iter()
        .all(|c| c.exec_state() == ExecState::Halted));
    vm
}

fn independent(rng: &mut SplitMix64, count: usize) {
    let mut source = workers(count);
    let mut banks = [1, 2, 3, 4, 5, 6, 7, 8, 9];
    rng.shuffle(&mut banks);
    let mut expected = Vec::new();
    for (i, bank) in banks[..count].iter().enumerate() {
        let n = 4 + rng.below(21);
        let v = rng.balanced(5);
        let code = bank * BANK_SIZE;
        let data = code + 2000;
        expected.push((data, -4 * v, n));
        writeln!(
            source,
            ".segment code{i}, {code}, rx
            work{i}: FILL.27 [v{i}], {v}, {n}
            NOT [v{i}], [v{i}], {}
            ADD.27 [v{i}], [v{i}], [v{i}], {n}
            ITOF.27 [v{i}], [v{i}], {n}
            FADD.27 [v{i}], [v{i}], [v{i}], {n}
            FTOI.27 [v{i}], [v{i}], {n}
            HALT
            .segment data{i}, {data}, rw
            v{i}: .reserve {}",
            27 * n,
            27 * n
        )
        .unwrap();
    }
    let program = assemble(&source).unwrap();
    let rr = run(&program, ScheduleMode::RoundRobin, count);
    let bp = run(&program, ScheduleMode::BankParallel, count);
    assert!(bp.parallel_batches_executed() > 0 && bp.max_parallel_batch_size() >= 2);
    for seg in &program.segments {
        let read = |vm: &Vm| {
            vm.inspect_memory(seg.address.into(), seg.memory_size as usize)
                .unwrap()
        };
        assert_eq!(read(&rr), read(&bp));
    }
    for (data, v, n) in expected {
        let raw = rr.inspect_memory(data.into(), 27 * n).unwrap();
        for word in raw.as_chunks::<27>().0 {
            assert_eq!(decode_balanced_int(word).unwrap(), i128::from(v));
        }
    }
}

fn contended(rng: &mut SplitMix64) {
    let mut source = workers(5);
    // Align within a bank, whose first address is congruent to -H.
    let packed = 12 * BANK_SIZE - H.rem_euclid(BANK_SIZE) + 5 * rng.below(100) as i64;
    writeln!(source,".segment shared, {packed}, rw\n.reserve 5\n.segment counts, 2000, rw\nadds: .word 0\nacc: .word 0\none: .word 1").unwrap();
    let mut total = 0;
    let mut values = [0; 5];
    for (i, value) in values.iter_mut().enumerate() {
        let n = 10 + rng.below(15) as i64;
        total += n;
        *value = if rng.below(2) == 0 { 1 } else { -1 };
        let address = packed + i as i64;
        let code = (i as i64 + 1) * BANK_SIZE;
        writeln!(
            source,
            ".segment code{i}, {code}, x
            work{i}: FILL.1 [{address}], {}, 1
            FILL.1 [{address}], {value}, 1
            ADD.27 [adds], [adds], [one], 1
            retry{i}: COPY [expect{i}], [acc], 27
            ADD.27 [new{i}], [expect{i}], [one], 1
            CAS [old{i}], [ok{i}], [acc], [expect{i}], [new{i}]
            BR3 [ok{i}], rel(miss{i}), rel(miss{i}), next
            SUB.27 [left{i}], [left{i}], [one], 1
            BRS.27 [left{i}], next, next, rel(work{i})
            HALT
            miss{i}: ADD.27 [misses{i}], [misses{i}], [one], 1
            JMP rel(retry{i})
            .segment priv{i}, {}, rw
            misses{i}: .word 0
            left{i}: .word {n}
            old{i}: .word 0
            new{i}: .word 0
            expect{i}: .word 0
            ok{i}: .trit 0",
            -*value,
            code + 2000
        )
        .unwrap();
    }
    let program = assemble(&source).unwrap();
    for mode in [ScheduleMode::RoundRobin, ScheduleMode::BankParallel] {
        let vm = run(&program, mode, 5);
        assert_eq!(vm.inspect_memory(packed.into(), 5).unwrap(), values);
        let retries: i64 = (1..=5)
            .map(|i| {
                vm.memory()
                    .read_int(i128::from(i * BANK_SIZE + 2000), Width::W27)
                    .unwrap()
            })
            .sum();
        assert!(retries > 0, "no failed CAS in {mode:?}");
        for addr in [2000, 2027] {
            assert_eq!(vm.memory().read_int(addr, Width::W27).unwrap(), total);
        }
    }
}

#[test]
fn controller_interleavings() {
    let mut rng = SplitMix64(0x6261_6e04);
    for count in 4..=6 {
        independent(&mut rng, count);
        contended(&mut rng);
    }
}
