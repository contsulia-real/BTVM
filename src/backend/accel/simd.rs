//! CPU SIMD `VectorBackend` implementation backed by `btvm-simd`.

use super::super::{ScalarBackend, VectorBackend};
use crate::btf::FloatFormat;
use crate::core::{Trit, Width};
use crate::isa::Opcode;

#[derive(Clone, Copy, Debug, Default)]
pub struct SimdBackend;

impl VectorBackend for SimdBackend {
    fn name(&self) -> &'static str {
        btvm_simd::detected_isa()
    }

    fn packed_not(&self, bytes: &mut [u8]) {
        btvm_simd::packed_not(bytes);
    }

    fn packed_logic(&self, op: Opcode, dst: &mut [u8], rhs: &[u8]) {
        let logic_op = match op {
            Opcode::AND => btvm_simd::LogicOp::And,
            Opcode::OR => btvm_simd::LogicOp::Or,
            Opcode::XOR => btvm_simd::LogicOp::Xor,
            _ => unreachable!("unsupported packed logic opcode"),
        };
        btvm_simd::packed_logic(logic_op, dst, rhs);
    }

    fn lut3(&self, out: &mut [Trit], b: &[Trit], c: &[Trit], table: &[Trit; 27]) {
        btvm_simd::lut3(out, b, c, table);
    }

    fn int_w27_binop(&self, op: Opcode, out: &mut [i64], a: &[i64], b: &[i64]) {
        match op {
            Opcode::ADD => btvm_simd::add_w27(out, a, b),
            Opcode::SUB => btvm_simd::sub_w27(out, a, b),
            Opcode::MUL => btvm_simd::mul_w27(out, a, b),
            _ => unreachable!("unsupported W27 integer batch opcode"),
        }
    }

    fn int_binop_trits(&self, op: Opcode, width: Width, out: &mut [Trit], rhs: &[Trit]) {
        ScalarBackend.int_binop_trits(op, width, out, rhs);
    }

    fn tdot_w27(&self, lhs: &[i64], weights: &[Trit]) -> i128 {
        btvm_simd::tdot_w27(lhs, weights)
    }

    fn tdot_trits(&self, width: Width, lhs: &[Trit], weights: &[Trit]) -> i128 {
        ScalarBackend.tdot_trits(width, lhs, weights)
    }

    fn dot_w27(&self, lhs: &[i64], rhs: &[i64]) -> i128 {
        btvm_simd::dot_w27(lhs, rhs)
    }

    fn sum_w27(&self, lhs: &[i64]) -> i128 {
        btvm_simd::sum_w27(lhs)
    }

    fn float_binop_trits(&self, op: Opcode, format: FloatFormat, out: &mut [Trit], rhs: &[Trit]) {
        ScalarBackend.float_binop_trits(op, format, out, rhs);
    }

    fn float_unary_trits(&self, op: Opcode, format: FloatFormat, out: &mut [Trit]) {
        ScalarBackend.float_unary_trits(op, format, out);
    }
}
