use std::sync::OnceLock;

use crate::btf::{self, FloatFormat};
use crate::core::{self, BANK_SIZE, Trit, Width};
use crate::isa::Opcode;
use crate::memory::Memory;

use super::{FLOAT_ELEMENT_CHUNK, INT_ELEMENT_CHUNK, MemoryAccess, Span, TRIT_CHUNK};

pub(super) fn compare(a: i64, b: i64) -> Trit {
    a.cmp(&b) as Trit
}

type LogicTable = [[u8; 243]; 243];

pub(super) fn logic_table(opcode: Opcode) -> &'static LogicTable {
    static AND: OnceLock<Box<LogicTable>> = OnceLock::new();
    static OR: OnceLock<Box<LogicTable>> = OnceLock::new();
    static XOR: OnceLock<Box<LogicTable>> = OnceLock::new();
    let (slot, op): (_, fn(Trit, Trit) -> Trit) = match opcode {
        Opcode::AND => (&AND, core::trit_and),
        Opcode::OR => (&OR, core::trit_or),
        Opcode::XOR => (&XOR, core::trit_xor),
        _ => unreachable!(),
    };
    slot.get_or_init(|| {
        let mut table: Box<LogicTable> = vec![[0; 243]; 243].into_boxed_slice().try_into().unwrap();
        table[0][0] = (op(-1, -1) + 1) as u8 * 121;
        for a in 0..243 {
            for b in 0..243 {
                let digit = op((a % 3) as Trit - 1, (b % 3) as Trit - 1) + 1;
                // The upper four digits are the previously computed smaller pair.
                table[a][b] = digit as u8 + 3 * (table[a / 3][b / 3] % 81);
            }
        }
        table
    })
}

pub(super) fn scalar_logic(op: Opcode, a: Trit, b: Trit) -> Trit {
    match op {
        Opcode::NOT => core::trit_not(a),
        Opcode::AND => core::trit_and(a, b),
        Opcode::OR => core::trit_or(a, b),
        Opcode::XOR => core::trit_xor(a, b),
        _ => unreachable!(),
    }
}

// Split at every operand's Bank boundary, then at the common 5T alignment.
// A bounded raw-byte snapshot avoids holding any two Bank locks together.
pub(super) fn packed_vector(
    memory: &mut MemoryAccess<'_>,
    op: Opcode,
    dst: Span,
    inputs: &[Span],
    value: i64,
) {
    if op == Opcode::COPY && dst.len <= 81 {
        let len = dst.len as usize;
        let mut buf = [0 as Trit; 81];
        memory.read_into(inputs[0].start, &mut buf[..len]);
        memory.write_trits(dst.start, &buf[..len]);
        return;
    }
    let backwards = op == Opcode::COPY && dst.start > inputs[0].start && dst.overlaps(inputs[0]);
    let mut remaining = dst.len;
    while remaining > 0 {
        let cursor = if backwards {
            remaining - 1
        } else {
            dst.len - remaining
        };
        let offset = |span: Span| Memory::bank_location(span.start + cursor).1 as i64;
        let phase = offset(dst) % 5;
        let mut aligned = true;
        let mut len = remaining;
        for span in std::iter::once(&dst).chain(inputs) {
            let local = offset(*span);
            aligned &= local % 5 == phase;
            len = len.min(if backwards {
                local + 1
            } else {
                BANK_SIZE - local
            });
        }
        let edge = if backwards {
            (phase + 1) % 5
        } else {
            (5 - phase) % 5
        };
        let packed = aligned && edge == 0 && len >= 5;
        len = if packed {
            (len / 5).min(TRIT_CHUNK as i64) * 5
        } else if aligned && edge != 0 {
            len.min(edge)
        } else {
            len.min(TRIT_CHUNK as i64)
        };
        let pos = if backwards { remaining - len } else { cursor };
        let address = dst.start + pos;
        if packed {
            packed_chunk(
                memory,
                op,
                address,
                inputs,
                pos,
                len as usize / 5,
                value as Trit,
            );
        } else {
            scalar_chunk(
                memory,
                op,
                address,
                inputs,
                pos,
                len as usize,
                value as Trit,
            );
        }
        remaining -= len;
    }
}

pub(super) fn packed_chunk(
    memory: &mut MemoryAccess<'_>,
    op: Opcode,
    address: i64,
    inputs: &[Span],
    pos: i64,
    n: usize,
    value: Trit,
) {
    let mut bytes = [0; TRIT_CHUNK];
    let bytes = &mut bytes[..n];
    let constant = match op {
        Opcode::FILL => Some((value + 1) as u8 * 121),
        Opcode::COPY if !memory.has_bank(inputs[0].start + pos) => Some(core::ZERO_PACKED_BYTE),
        _ => None,
    };
    if constant.is_none() {
        memory.read_blocks(inputs[0].start + pos, bytes);
        match op {
            Opcode::NOT => bytes.iter_mut().for_each(|x| *x = 242 - *x),
            Opcode::COPY => (),
            _ => {
                let mut rhs = [0; TRIT_CHUNK];
                memory.read_blocks(inputs[1].start + pos, &mut rhs[..n]);
                let table = logic_table(op);
                for (x, &y) in bytes.iter_mut().zip(&rhs) {
                    *x = table[*x as usize][y as usize];
                }
            }
        }
    }
    let zero = constant.map_or_else(
        || bytes.iter().all(|&x| x == core::ZERO_PACKED_BYTE),
        |x| x == core::ZERO_PACKED_BYTE,
    );
    let write = |out: &mut [u8]| match constant {
        Some(byte) => out.fill(byte),
        None => out.copy_from_slice(bytes),
    };
    match memory {
        MemoryAccess::Exclusive(m) => m.write_blocks(address, n, zero, write),
        MemoryAccess::Shared(m) => m.write_blocks_shared(address, n, zero, write),
    }
}

pub(super) fn scalar_chunk(
    memory: &mut MemoryAccess<'_>,
    op: Opcode,
    address: i64,
    inputs: &[Span],
    pos: i64,
    n: usize,
    value: Trit,
) {
    let mut a = [0; TRIT_CHUNK];
    let out = &mut a[..n];
    if op == Opcode::FILL {
        out.fill(value);
    } else {
        memory.read_into(inputs[0].start + pos, out);
        if op != Opcode::COPY {
            let mut b = [0; TRIT_CHUNK];
            if let Some(src) = inputs.get(1) {
                memory.read_into(src.start + pos, &mut b[..n]);
            }
            for (x, &y) in out.iter_mut().zip(&b) {
                *x = scalar_logic(op, *x, y);
            }
        }
    }
    memory.write_trits(address, out);
}

pub(super) fn fill(memory: &mut MemoryAccess<'_>, destination: Span, value: i64) {
    if destination.len == destination.element_trits {
        destination.write(memory, 0, value);
        return;
    }
    let mut buffer = [0; 540];
    let width = destination.element_trits as usize;
    let (element, remaining) = buffer.split_at_mut(width);
    core::encode_int_unchecked(value, element);
    for slot in remaining.chunks_exact_mut(width) {
        slot.copy_from_slice(element);
    }
    for offset in (0..destination.len).step_by(buffer.len()) {
        let len = (destination.len - offset).min(buffer.len() as i64) as usize;
        memory.write_trits(destination.start + offset, &buffer[..len]);
    }
}

pub(super) fn reduce(
    memory: &mut MemoryAccess<'_>,
    destination: Span,
    inputs: &[Span],
    count: i64,
) -> i64 {
    let mut a = [0; INT_ELEMENT_CHUNK * 27];
    let mut b = [0; INT_ELEMENT_CHUNK * 27];
    let width = destination.element_trits as usize;
    let mut acc = 0;
    if let Some(rhs) = inputs.get(1)
        && rhs.element_trits == 1
    {
        for i in (0..count).step_by(INT_ELEMENT_CHUNK) {
            let elements = (count - i).min(INT_ELEMENT_CHUNK as i64) as usize;
            let lhs = &mut a[..elements * width];
            let weights = &mut b[..elements];
            memory.read_into(inputs[0].element(i), lhs);
            memory.read_into(rhs.element(i), weights);
            let mut partial: i64 = 0;
            for (slot, &w) in lhs.chunks_exact(width).zip(weights.iter()) {
                if w == 1 {
                    partial += core::decode_int_unchecked(slot);
                } else if w == -1 {
                    partial -= core::decode_int_unchecked(slot);
                }
            }
            acc = core::reduce_balanced(i128::from(acc) + i128::from(partial), width as u32);
        }
        return acc;
    }
    for i in (0..count).step_by(INT_ELEMENT_CHUNK) {
        let elements = (count - i).min(INT_ELEMENT_CHUNK as i64) as usize;
        let lhs = &mut a[..elements * width];
        memory.read_into(inputs[0].element(i), lhs);
        let values = lhs.chunks_exact(width).map(core::decode_int_unchecked);
        let partial: i128 = if let Some(rhs) = inputs.get(1) {
            let rhs_width = rhs.element_trits as usize;
            let weights = &mut b[..elements * rhs_width];
            memory.read_into(rhs.element(i), weights);
            values
                .zip(
                    weights
                        .chunks_exact(rhs_width)
                        .map(core::decode_int_unchecked),
                )
                .map(|(a, b)| i128::from(a) * i128::from(b))
                .sum()
        } else {
            values.map(i128::from).sum()
        };
        // Even 256 maximal Word products fit in i128. Reduction can wait until the chunk ends.
        acc = core::reduce_balanced(i128::from(acc) + partial, width as u32);
    }
    acc
}

pub(super) fn apply_lut(
    memory: &mut MemoryAccess<'_>,
    destination: Span,
    inputs: &[Span],
    table: &[Trit; 27],
) {
    let inputs = &inputs[1..];
    let mut a = [0; TRIT_CHUNK];
    let mut b = [0; TRIT_CHUNK];
    let mut c = [0; TRIT_CHUNK];
    for offset in (0..destination.len).step_by(TRIT_CHUNK) {
        let len = (destination.len - offset).min(TRIT_CHUNK as i64) as usize;
        let output = &mut a[..len];
        memory.read_into(inputs[0].start + offset, output);
        memory.read_into(inputs[1].start + offset, &mut b[..len]);
        memory.read_into(inputs[2].start + offset, &mut c[..len]);
        for (i, value) in output.iter_mut().enumerate() {
            *value = core::lut3(table, *value, b[i], c[i]);
        }
        memory.write_trits(destination.start + offset, output);
    }
}

pub(super) fn apply_integer_batch(
    memory: &mut MemoryAccess<'_>,
    opcode: Opcode,
    width: Width,
    destination: Span,
    inputs: &[Span],
    count: i64,
) {
    let wt = width.trits();
    if count == 1 {
        let a = inputs[0].read(memory, 0);
        let b = inputs[1].read(memory, 0);
        let result = match opcode {
            Opcode::ADD => core::add_mod(a, b, wt),
            Opcode::SUB => core::sub_mod(a, b, wt),
            Opcode::MUL => core::mul_mod(a, b, wt),
            _ => unreachable!("opcode has no batched integer arithmetic"),
        };
        destination.write(memory, 0, result);
        return;
    }
    let mut a = [0; INT_ELEMENT_CHUNK * 27];
    let mut b = [0; INT_ELEMENT_CHUNK * 27];
    let w = width.trits() as usize;
    for i in (0..count).step_by(INT_ELEMENT_CHUNK) {
        let len = (count - i).min(INT_ELEMENT_CHUNK as i64) as usize * w;
        let (output, rhs) = (&mut a[..len], &mut b[..len]);
        memory.read_into(inputs[0].element(i), output);
        memory.read_into(inputs[1].element(i), rhs);
        match opcode {
            Opcode::ADD => {
                for (slot, rhs) in output.chunks_exact_mut(w).zip(rhs.chunks_exact(w)) {
                    let a = core::decode_int_unchecked(slot);
                    let b = core::decode_int_unchecked(rhs);
                    core::encode_int_unchecked(core::add_mod(a, b, wt), slot);
                }
            }
            Opcode::SUB => {
                for (slot, rhs) in output.chunks_exact_mut(w).zip(rhs.chunks_exact(w)) {
                    let a = core::decode_int_unchecked(slot);
                    let b = core::decode_int_unchecked(rhs);
                    core::encode_int_unchecked(core::sub_mod(a, b, wt), slot);
                }
            }
            Opcode::MUL => {
                for (slot, rhs) in output.chunks_exact_mut(w).zip(rhs.chunks_exact(w)) {
                    let a = core::decode_int_unchecked(slot);
                    let b = core::decode_int_unchecked(rhs);
                    core::encode_int_unchecked(core::mul_mod(a, b, wt), slot);
                }
            }
            _ => unreachable!("opcode has no batched integer arithmetic"),
        }
        memory.write_trits(destination.element(i), output);
    }
}

pub(super) fn apply_element(
    memory: &mut MemoryAccess<'_>,
    opcode: Opcode,
    outputs: &[Span],
    inputs: &[Span],
    i: i64,
    shift: u64,
) {
    use Opcode::*;

    let mut read = |index: usize| inputs[index].read(memory, i);
    let w = outputs[0].mode.int_width().trits();
    let value = match opcode {
        DIV => read(0) / read(1),
        REM => read(0) % read(1),
        NEG => core::neg_val(read(0)),
        ABS => core::abs_val(read(0)),
        SIGN => core::sign_trit(read(0)).into(),
        ADDO | SUBO | ADDC | SUBC => {
            let a = read(0);
            let b = read(1);
            let (low, carry) = match opcode {
                ADDO => core::add_overflow(a, b, w),
                SUBO => core::sub_overflow(a, b, w),
                ADDC => core::add_with_carry(a, b, read(2) as Trit, w),
                SUBC => core::sub_with_carry(a, b, read(2) as Trit, w),
                _ => unreachable!(),
            };
            outputs[1].write(memory, i, carry.into());
            low
        }
        MULW | DIVR => {
            let a = read(0);
            let b = read(1);
            let (first, second) = if opcode == MULW {
                core::mul_wide(a, b, w)
            } else {
                (a / b, a % b)
            };
            outputs[1].write(memory, i, second);
            first
        }
        SHL => core::shl(read(0), w, shift),
        SHR => core::shr(read(0), w, shift),
        ROL => core::rol(read(0), w, shift),
        ROR => core::ror(read(0), w, shift),
        REV => core::rev_trits(read(0), w),
        CMP => compare(read(0), read(1)).into(),
        EQ => {
            if read(0) == read(1) {
                1
            } else {
                -1
            }
        }
        SEL3 => {
            let selected = (2 + read(0)) as usize;
            read(selected)
        }
        _ => unreachable!("opcode has no element-wise execution"),
    };
    outputs[0].write(memory, i, value);
}

pub(super) fn apply_float_batch(
    memory: &mut MemoryAccess<'_>,
    opcode: Opcode,
    format: FloatFormat,
    destination: Span,
    inputs: &[Span],
    count: i64,
) {
    use Opcode::*;

    if count == 1 {
        let a = inputs[0].read_float(memory, 0);
        let value = match opcode {
            FADD => btf::fadd(a, inputs[1].read_float(memory, 0), format),
            FSUB => btf::fsub(a, inputs[1].read_float(memory, 0), format),
            FMUL => btf::fmul(a, inputs[1].read_float(memory, 0), format),
            FDIV => btf::fdiv(a, inputs[1].read_float(memory, 0), format),
            FNEG => btf::fneg(a),
            FABS => btf::fabs(a),
            FSQRT => btf::fsqrt(a, format),
            _ => unreachable!("opcode has no batched floating-point arithmetic"),
        };
        destination.write_float(memory, 0, value);
        return;
    }

    let mut a = [0; FLOAT_ELEMENT_CHUNK * 54];
    let mut b = [0; FLOAT_ELEMENT_CHUNK * 54];
    let w = format.total();
    for i in (0..count).step_by(FLOAT_ELEMENT_CHUNK) {
        let len = (count - i).min(FLOAT_ELEMENT_CHUNK as i64) as usize * w;
        let (output, rhs) = (&mut a[..len], &mut b[..len]);
        memory.read_into(inputs[0].element(i), output);
        if let Some(input) = inputs.get(1) {
            memory.read_into(input.element(i), rhs);
        }
        for (slot, rhs) in output.chunks_exact_mut(w).zip(rhs.chunks_exact(w)) {
            let a = format.decode_unchecked(slot);
            let value = match opcode {
                FADD => btf::fadd(a, format.decode_unchecked(rhs), format),
                FSUB => btf::fsub(a, format.decode_unchecked(rhs), format),
                FMUL => btf::fmul(a, format.decode_unchecked(rhs), format),
                FDIV => btf::fdiv(a, format.decode_unchecked(rhs), format),
                FNEG => btf::fneg(a),
                FABS => btf::fabs(a),
                FSQRT => btf::fsqrt(a, format),
                _ => unreachable!("opcode has no batched floating-point arithmetic"),
            };
            format.encode_into(value, slot);
        }
        memory.write_trits(destination.element(i), output);
    }
}

pub(super) fn apply_float_conv_batch(
    memory: &mut MemoryAccess<'_>,
    opcode: Opcode,
    format: FloatFormat,
    output: Span,
    input: Span,
    count: i64,
) {
    let mut src_buf = [0; FLOAT_ELEMENT_CHUNK * 54];
    let mut dst_buf = [0; FLOAT_ELEMENT_CHUNK * 54];
    let src_w = input.element_trits as usize;
    let dst_w = output.element_trits as usize;
    let dst_fmt = if opcode == Opcode::FCVT {
        output.float_format()
    } else {
        format
    };
    for i in (0..count).step_by(FLOAT_ELEMENT_CHUNK) {
        let elems = (count - i).min(FLOAT_ELEMENT_CHUNK as i64) as usize;
        let src = &mut src_buf[..elems * src_w];
        let dst = &mut dst_buf[..elems * dst_w];
        memory.read_into(input.element(i), src);
        match opcode {
            Opcode::ITOF => {
                for (s, d) in src
                    .as_chunks::<27>()
                    .0
                    .iter()
                    .zip(dst.chunks_exact_mut(dst_w))
                {
                    let v = btf::itof(core::decode_int_unchecked(s), format);
                    format.encode_into(v, d);
                }
            }
            Opcode::FTOI => {
                for (s, d) in src
                    .chunks_exact(src_w)
                    .zip(dst.as_chunks_mut::<27>().0.iter_mut())
                {
                    let v = btf::ftoi(format.decode_unchecked(s))
                        .expect("FTOI prevalidated before any writes");
                    core::encode_int_unchecked(v, d);
                }
            }
            Opcode::FCVT => {
                for (s, d) in src.chunks_exact(src_w).zip(dst.chunks_exact_mut(dst_w)) {
                    let v = btf::fcvt(format.decode_unchecked(s), format, dst_fmt);
                    dst_fmt.encode_into(v, d);
                }
            }
            _ => unreachable!("opcode has no batched float conversion"),
        }
        memory.write_trits(output.element(i), dst);
    }
}

pub(super) fn apply_float(
    memory: &mut MemoryAccess<'_>,
    opcode: Opcode,
    format: FloatFormat,
    outputs: &[Span],
    inputs: &[Span],
    i: i64,
) {
    use Opcode::*;

    let output = outputs[0];
    if opcode == ITOF {
        let value = btf::itof(inputs[0].read(memory, i), format);
        output.write_float(memory, i, value);
        return;
    }

    let a = inputs[0].read_float(memory, i);
    let result = match opcode {
        FCVT => btf::fcvt(a, format, output.float_format()),
        FCMP => {
            let (rel, ord) = btf::fcmp(a, inputs[1].read_float(memory, i));
            output.write(memory, i, rel.into());
            outputs[1].write(memory, i, ord.into());
            return;
        }
        FCLASS => {
            output.write(memory, i, btf::fclass(a).into());
            return;
        }
        FTOI => {
            let value = btf::ftoi(a).expect("FTOI prevalidated before any writes");
            output.write(memory, i, value);
            return;
        }
        _ => unreachable!("opcode has no floating-point execution"),
    };
    output.write_float(memory, i, result);
}
