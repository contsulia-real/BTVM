//! Optional SIMD and GPU vector backend adapters bridging `btvm-simd` and `btvm-gpu`.

#[cfg(feature = "gpu")]
use std::sync::Arc;

use super::{ScalarBackend, VectorBackend};
use crate::btf::FloatFormat;
use crate::core::{Trit, Width};
use crate::isa::Opcode;
#[cfg(feature = "gpu")]
use crate::memory::{BankResidency, Memory};

#[cfg(feature = "simd")]
#[derive(Clone, Copy, Debug, Default)]
pub struct SimdBackend;

#[cfg(feature = "simd")]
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
            Opcode::MUL => ScalarBackend.int_w27_binop(op, out, a, b),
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
        ScalarBackend.dot_w27(lhs, rhs)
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

#[cfg(feature = "gpu")]
#[derive(Clone)]
pub struct GpuBackend {
    fallback: Arc<dyn VectorBackend>,
    min_elements: usize,
    force_all_ops: bool,
    backend_name: &'static str,
    resident: Arc<btvm_gpu::ResidentSession>,
}

#[cfg(feature = "gpu")]
impl GpuBackend {
    pub fn new(
        fallback: Arc<dyn VectorBackend>,
        min_elements: usize,
        force_all_ops: bool,
        backend_name: &'static str,
        engine: &'static btvm_gpu::GpuEngine,
    ) -> Self {
        Self {
            fallback,
            min_elements: min_elements.max(1),
            force_all_ops,
            backend_name,
            resident: Arc::new(btvm_gpu::ResidentSession::new(engine)),
        }
    }

    #[inline]
    fn threshold_for(&self, op: Opcode) -> usize {
        if self.force_all_ops || matches!(op, Opcode::MUL | Opcode::DOT) {
            self.min_elements
        } else {
            self.min_elements.saturating_mul(16)
        }
    }

    fn sync_residency_changes(
        memory: &Memory,
        uploaded: &[(i64, i64)],
        flushed: &[(i64, i64)],
        dst_dirty: Option<(i64, i64)>,
    ) {
        for &(start, len) in uploaded {
            memory.set_range_residency(start, len, BankResidency::Synced);
        }
        for &(start, len) in flushed {
            memory.set_range_residency(start, len, BankResidency::Synced);
        }
        if let Some((start, len)) = dst_dirty {
            memory.set_range_residency(start, len, BankResidency::DeviceDirty);
        }
    }
}

#[cfg(feature = "gpu")]
impl VectorBackend for GpuBackend {
    fn name(&self) -> &'static str {
        self.backend_name
    }

    fn gpu_min_elements(&self, op: Opcode) -> Option<usize> {
        Some(self.threshold_for(op))
    }

    fn has_dirty_device_state(&self) -> bool {
        self.resident.has_dirty()
    }

    fn has_any_device_state(&self) -> bool {
        self.resident.has_any()
    }

    fn flush_device_to_host(&self, memory: &Memory) {
        if let Ok(flushed) = self
            .resident
            .flush_dirty(|start, vals| memory.write_w27_batch_shared(start, vals))
        {
            Self::sync_residency_changes(memory, &[], &flushed, None);
        }
    }

    fn flush_device_overlapping(&self, memory: &Memory, start: i64, len_trits: i64) {
        if let Ok(flushed) = self
            .resident
            .flush_overlapping_trits(start, len_trits, |s, vals| {
                memory.write_w27_batch_shared(s, vals)
            })
        {
            Self::sync_residency_changes(memory, &[], &flushed, None);
        }
    }

    fn invalidate_device_cache(&self, memory: &Memory) {
        if let Ok(flushed) = self
            .resident
            .invalidate_all(|start, vals| memory.write_w27_batch_shared(start, vals))
        {
            Self::sync_residency_changes(memory, &[], &flushed, None);
        }
    }

    fn try_resident_w27_binop(
        &self,
        op: Opcode,
        memory: &Memory,
        dst: i64,
        a: i64,
        b: i64,
        count: usize,
    ) -> bool {
        let eligible = count >= self.threshold_for(op)
            || (count >= self.min_elements
                && (self.resident.is_span_resident(a, count)
                    || self.resident.is_span_resident(b, count)
                    || self.resident.is_span_resident(dst, count)));
        if !eligible {
            return false;
        }
        let gop = match op {
            Opcode::ADD => btvm_gpu::W27BinOp::Add,
            Opcode::SUB => btvm_gpu::W27BinOp::Sub,
            Opcode::MUL => btvm_gpu::W27BinOp::Mul,
            _ => return false,
        };
        if let Ok(outcome) = self.resident.exec_w27_binop(
            gop,
            dst,
            a,
            b,
            count,
            |s, len| memory.range_any_host_dirty(s, len),
            |s, out| memory.read_w27_batch(s, out),
            |s, vals| memory.write_w27_batch_shared(s, vals),
        ) {
            Self::sync_residency_changes(
                memory,
                &outcome.uploaded,
                &outcome.flushed,
                Some(outcome.dst_dirty),
            );
            return true;
        }
        false
    }

    fn try_resident_w27_reduce(
        &self,
        op: Opcode,
        memory: &Memory,
        lhs: i64,
        rhs: Option<(i64, i64)>,
        count: usize,
    ) -> Option<i128> {
        let resident_hit = count >= self.min_elements
            && (self.resident.is_span_resident(lhs, count)
                || rhs.is_some_and(|(r, w)| w == 27 && self.resident.is_span_resident(r, count)));
        if !resident_hit && count < self.threshold_for(op) {
            return None;
        }
        let (rop, rhs_start, weights_vec) = match (op, rhs) {
            (Opcode::SUM, None) => (btvm_gpu::W27ReduceOp::Sum, None, None),
            (Opcode::DOT, Some((r, 27))) => (btvm_gpu::W27ReduceOp::Dot, Some(r), None),
            (Opcode::TDOT, Some((w_start, 1))) => {
                if self.resident.has_dirty() {
                    self.flush_device_overlapping(memory, w_start, count as i64);
                }
                let mut w = vec![0 as Trit; count];
                memory.read_trits_into_unchecked(w_start, &mut w);
                (btvm_gpu::W27ReduceOp::Tdot, None, Some(w))
            }
            _ => return None,
        };
        if let Ok(out) = self.resident.exec_w27_reduce(
            rop,
            lhs,
            rhs_start,
            weights_vec.as_deref(),
            count,
            |s, len| memory.range_any_host_dirty(s, len),
            |s, out| memory.read_w27_batch(s, out),
            |s, vals| memory.write_w27_batch_shared(s, vals),
        ) {
            Self::sync_residency_changes(memory, &out.uploaded, &out.flushed, None);
            return Some(out.total);
        }
        None
    }

    fn packed_not(&self, bytes: &mut [u8]) {
        if bytes.len() >= self.threshold_for(Opcode::NOT)
            && let Some(gpu) = btvm_gpu::try_global()
            && gpu.packed_not(bytes).is_ok()
        {
            return;
        }
        self.fallback.packed_not(bytes);
    }

    fn packed_logic(&self, op: Opcode, dst: &mut [u8], rhs: &[u8]) {
        if dst.len() >= self.threshold_for(op)
            && let Some(gpu) = btvm_gpu::try_global()
        {
            let logic_op = match op {
                Opcode::AND => btvm_gpu::LogicOp::And,
                Opcode::OR => btvm_gpu::LogicOp::Or,
                Opcode::XOR => btvm_gpu::LogicOp::Xor,
                _ => unreachable!("unsupported packed logic opcode"),
            };
            if gpu.packed_logic(logic_op, dst, rhs).is_ok() {
                return;
            }
        }
        self.fallback.packed_logic(op, dst, rhs);
    }

    fn lut3(&self, out: &mut [Trit], b: &[Trit], c: &[Trit], table: &[Trit; 27]) {
        if out.len() >= self.threshold_for(Opcode::LUT3)
            && let Some(gpu) = btvm_gpu::try_global()
            && gpu.lut3(out, b, c, table).is_ok()
        {
            return;
        }
        self.fallback.lut3(out, b, c, table);
    }

    fn int_w27_binop(&self, op: Opcode, out: &mut [i64], a: &[i64], b: &[i64]) {
        if out.len() >= self.threshold_for(op)
            && let Some(gpu) = btvm_gpu::try_global()
        {
            let res = match op {
                Opcode::ADD => gpu.add_w27(out, a, b),
                Opcode::SUB => gpu.sub_w27(out, a, b),
                Opcode::MUL => gpu.mul_w27(out, a, b),
                _ => unreachable!("unsupported W27 integer batch opcode"),
            };
            if res.is_ok() {
                return;
            }
        }
        self.fallback.int_w27_binop(op, out, a, b);
    }

    fn int_binop_trits(&self, op: Opcode, width: Width, out: &mut [Trit], rhs: &[Trit]) {
        self.fallback.int_binop_trits(op, width, out, rhs);
    }

    fn tdot_w27(&self, lhs: &[i64], weights: &[Trit]) -> i128 {
        if lhs.len() >= self.threshold_for(Opcode::TDOT)
            && let Some(gpu) = btvm_gpu::try_global()
            && let Ok(total) = gpu.tdot_w27(lhs, weights)
        {
            return total;
        }
        self.fallback.tdot_w27(lhs, weights)
    }

    fn tdot_trits(&self, width: Width, lhs: &[Trit], weights: &[Trit]) -> i128 {
        self.fallback.tdot_trits(width, lhs, weights)
    }

    fn dot_w27(&self, lhs: &[i64], rhs: &[i64]) -> i128 {
        if lhs.len() >= self.threshold_for(Opcode::DOT)
            && let Some(gpu) = btvm_gpu::try_global()
            && let Ok(total) = gpu.dot_w27(lhs, rhs)
        {
            return total;
        }
        self.fallback.dot_w27(lhs, rhs)
    }

    fn sum_w27(&self, lhs: &[i64]) -> i128 {
        if lhs.len() >= self.threshold_for(Opcode::SUM)
            && let Some(gpu) = btvm_gpu::try_global()
            && let Ok(total) = gpu.sum_w27(lhs)
        {
            return total;
        }
        self.fallback.sum_w27(lhs)
    }

    fn float_binop_trits(&self, op: Opcode, format: FloatFormat, out: &mut [Trit], rhs: &[Trit]) {
        self.fallback.float_binop_trits(op, format, out, rhs);
    }

    fn float_unary_trits(&self, op: Opcode, format: FloatFormat, out: &mut [Trit]) {
        self.fallback.float_unary_trits(op, format, out);
    }
}
