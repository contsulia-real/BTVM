//! Optional SIMD and GPU vector backend adapters bridging `btvm-simd` and `btvm-gpu`.

#[cfg(feature = "gpu")]
use std::sync::{Arc, OnceLock};

#[cfg(feature = "gpu")]
use super::{GpuBudget, GpuLoadMode, VectorBackend};
#[cfg(feature = "gpu")]
use crate::btf::{DecodedFloat, FloatFormat};
#[cfg(feature = "gpu")]
use crate::core::{Trit, Width};
#[cfg(feature = "gpu")]
use crate::isa::Opcode;
#[cfg(feature = "gpu")]
use crate::memory::{BankResidency, Memory};

#[cfg(feature = "simd")]
mod simd;
#[cfg(feature = "simd")]
pub use simd::SimdBackend;

#[cfg(feature = "gpu")]
type SharedGpuPair = (Arc<btvm_gpu::GpuEngine>, Arc<btvm_gpu::ResidentSession>);

#[cfg(feature = "gpu")]
#[derive(Clone)]
enum EngineSource {
    External {
        engine: Arc<btvm_gpu::GpuEngine>,
        resident: Arc<btvm_gpu::ResidentSession>,
    },
    LazyStandalone {
        cell: Arc<OnceLock<Option<SharedGpuPair>>>,
        extra_usages: btvm_gpu::wgpu::BufferUsages,
    },
}

#[cfg(feature = "gpu")]
#[derive(Clone)]
pub struct GpuBackend {
    fallback: Arc<dyn VectorBackend>,
    min_elements: usize,
    force_all_ops: bool,
    budget: Arc<GpuBudget>,
    source: EngineSource,
}

#[cfg(feature = "gpu")]
impl GpuBackend {
    pub fn new_lazy_standalone(
        fallback: Arc<dyn VectorBackend>,
        min_elements: usize,
        force_all_ops: bool,
        budget: Arc<GpuBudget>,
    ) -> Self {
        Self {
            fallback,
            min_elements: min_elements.max(1),
            force_all_ops,
            budget,
            source: EngineSource::LazyStandalone {
                cell: Arc::new(OnceLock::new()),
                extra_usages: btvm_gpu::wgpu::BufferUsages::empty(),
            },
        }
    }

    pub fn with_shared_engine(
        fallback: Arc<dyn VectorBackend>,
        min_elements: usize,
        force_all_ops: bool,
        engine: Arc<btvm_gpu::GpuEngine>,
        extra_usages: btvm_gpu::wgpu::BufferUsages,
        budget: Arc<GpuBudget>,
    ) -> Self {
        let resident = Arc::new(btvm_gpu::ResidentSession::with_config(
            Arc::clone(&engine),
            btvm_gpu::ResidentConfig {
                max_spans: budget.max_resident_spans(),
                max_bytes: budget.max_resident_bytes(),
                extra_usages,
            },
        ));
        Self {
            fallback,
            min_elements: min_elements.max(1),
            force_all_ops,
            budget,
            source: EngineSource::External { engine, resident },
        }
    }

    pub fn budget(&self) -> &Arc<GpuBudget> {
        &self.budget
    }

    pub fn engine(&self) -> Option<&Arc<btvm_gpu::GpuEngine>> {
        match &self.source {
            EngineSource::External { engine, .. } => Some(engine),
            EngineSource::LazyStandalone { cell, .. } => {
                cell.get().and_then(|opt| opt.as_ref().map(|(e, _)| e))
            }
        }
    }

    fn sync_resident_limits(&self, resident: &btvm_gpu::ResidentSession) {
        resident.set_limits(btvm_gpu::ResidentLimits {
            max_spans: self.budget.max_resident_spans(),
            max_bytes: self.budget.max_resident_bytes(),
        });
    }

    fn get_initialized_resident(&self) -> Option<&Arc<btvm_gpu::ResidentSession>> {
        match &self.source {
            EngineSource::External { resident, .. } => Some(resident),
            EngineSource::LazyStandalone { cell, .. } => {
                cell.get().and_then(|opt| opt.as_ref().map(|(_, r)| r))
            }
        }
    }

    fn ensure_engine_and_resident(
        &self,
    ) -> Option<(&Arc<btvm_gpu::GpuEngine>, &Arc<btvm_gpu::ResidentSession>)> {
        match &self.source {
            EngineSource::External { engine, resident } => Some((engine, resident)),
            EngineSource::LazyStandalone { cell, extra_usages } => cell
                .get_or_init(|| {
                    let engine = btvm_gpu::try_global_arc()?;
                    let resident = Arc::new(btvm_gpu::ResidentSession::with_config(
                        Arc::clone(&engine),
                        btvm_gpu::ResidentConfig {
                            max_spans: self.budget.max_resident_spans(),
                            max_bytes: self.budget.max_resident_bytes(),
                            extra_usages: *extra_usages,
                        },
                    ));
                    Some((engine, resident))
                })
                .as_ref()
                .map(|(e, r)| (e, r)),
        }
    }

    #[inline]
    fn threshold_for(&self, op: Opcode) -> usize {
        if self.force_all_ops || matches!(op, Opcode::MUL | Opcode::DOT) {
            self.min_elements
        } else if matches!(
            op,
            Opcode::FADD | Opcode::FSUB | Opcode::FMUL | Opcode::FDIV | Opcode::FSQRT
        ) {
            self.min_elements.saturating_mul(4)
        } else {
            self.min_elements.saturating_mul(16)
        }
    }

    #[inline]
    fn scaled_threshold_for(&self, op: Opcode) -> usize {
        self.threshold_for(op)
            .saturating_mul(self.budget.threshold_scale())
    }

    fn engine_for_non_resident(
        &self,
        op: Opcode,
        elems: usize,
    ) -> Option<&Arc<btvm_gpu::GpuEngine>> {
        if elems < self.threshold_for(op) {
            return None;
        }
        if self.budget.load_mode() != GpuLoadMode::Normal || elems < self.scaled_threshold_for(op) {
            self.budget.record_cpu_fallback_budget(1);
            return None;
        }
        self.ensure_engine_and_resident().map(|(e, _)| e)
    }

    pub fn flush_pending_commands(&self) -> Option<btvm_gpu::wgpu::SubmissionIndex> {
        self.get_initialized_resident()
            .and_then(|resident| resident.flush_pending())
    }

    /// Borrows an already GPU-resident `W27` span without copying to CPU memory.
    pub fn borrow_resident_buffer(
        &self,
        memory: &Memory,
        start: i64,
        count: usize,
    ) -> Result<Option<btvm_gpu::ResidentBufferView>, String> {
        let Some(resident) = self.get_initialized_resident() else {
            return Ok(None);
        };
        let Some((view, uploaded)) = resident.borrow_buffer(
            start,
            count,
            |s, len| memory.range_any_host_dirty(s, len),
            |s, out| memory.read_w27_batch(s, out),
        )?
        else {
            return Ok(None);
        };
        if !uploaded.is_empty() {
            Self::sync_residency_changes(memory, &uploaded, &[], None);
            self.budget.record_upload(uploaded.len() as u64);
        }
        self.budget.set_resident_bytes(resident.resident_bytes());
        Ok(Some(view))
    }

    /// Ensures a `W27` span is resident in GPU VRAM and returns a zero-copy buffer view.
    pub fn ensure_resident_buffer(
        &self,
        memory: &Memory,
        start: i64,
        count: usize,
    ) -> Result<btvm_gpu::ResidentBufferView, String> {
        let Some((_, resident)) = self.ensure_engine_and_resident() else {
            return Err("no GPU device available".into());
        };
        self.sync_resident_limits(resident);
        let (view, uploaded, flushed) = resident.ensure_buffer(
            start,
            count,
            |s, len| memory.range_any_host_dirty(s, len),
            |s, out| memory.read_w27_batch(s, out),
            |s, vals| memory.write_w27_batch_shared(s, vals),
        )?;
        Self::sync_residency_changes(memory, &uploaded, &flushed, None);
        self.budget.record_upload(uploaded.len() as u64);
        self.budget.record_readback_stall(flushed.len() as u64);
        self.budget.set_resident_bytes(resident.resident_bytes());
        Ok(view)
    }

    /// Imports an externally computed `wgpu::Buffer` as a resident BTVM `W27` span without
    /// downloading it through CPU memory.
    pub fn import_resident_buffer(
        &self,
        memory: &Memory,
        start: i64,
        count: usize,
        buffer: btvm_gpu::wgpu::Buffer,
        dirty_on_device: bool,
    ) -> Result<(), String> {
        let Some((_, resident)) = self.ensure_engine_and_resident() else {
            return Err("no GPU device available".into());
        };
        self.sync_resident_limits(resident);
        let flushed =
            resident.import_buffer(start, count, buffer, dirty_on_device, |s, vals| {
                memory.write_w27_batch_shared(s, vals)
            })?;
        let dst_dirty = dirty_on_device.then_some((start, (count * 27) as i64));
        Self::sync_residency_changes(memory, &[], &flushed, dst_dirty);
        if !dirty_on_device {
            memory.set_range_residency(start, (count * 27) as i64, BankResidency::Synced);
        }
        self.budget.record_readback_stall(flushed.len() as u64);
        self.budget.set_resident_bytes(resident.resident_bytes());
        Ok(())
    }

    pub fn trim_vram(&self, memory: &Memory, target_bytes: u64) {
        if let Some(resident) = self.get_initialized_resident()
            && let Ok(flushed) = resident.trim_to(target_bytes, |s, vals| {
                memory.write_w27_batch_shared(s, vals)
            })
        {
            Self::sync_residency_changes(memory, &[], &flushed, None);
            self.budget.record_readback_stall(flushed.len() as u64);
            self.budget.set_resident_bytes(resident.resident_bytes());
        }
    }

    #[cfg(feature = "gpu")]
    fn to_gpu_float(v: DecodedFloat) -> btvm_gpu::GpuFloat {
        match v {
            DecodedFloat::Zero => btvm_gpu::GpuFloat::zero(),
            DecodedFloat::Finite { sign, mag, exp } => btvm_gpu::GpuFloat::finite(sign, mag, exp),
            DecodedFloat::Inf(sign) => btvm_gpu::GpuFloat::inf(sign),
            DecodedFloat::NaN => btvm_gpu::GpuFloat::nan(),
        }
    }

    #[cfg(feature = "gpu")]
    fn from_gpu_float(v: btvm_gpu::GpuFloat) -> DecodedFloat {
        match v.tag {
            btvm_gpu::GpuFloat::TAG_ZERO => DecodedFloat::Zero,
            btvm_gpu::GpuFloat::TAG_FINITE => DecodedFloat::Finite {
                sign: v.sign as i8,
                mag: v.mag_u128(),
                exp: v.exp,
            },
            btvm_gpu::GpuFloat::TAG_INF => DecodedFloat::Inf(v.sign as i8),
            _ => DecodedFloat::NaN,
        }
    }

    #[cfg(feature = "gpu")]
    fn to_gpu_fmt(format: FloatFormat) -> btvm_gpu::GpuFloatFormat {
        match format {
            FloatFormat::Float27 => btvm_gpu::GpuFloatFormat::Float27,
            FloatFormat::Float54 => btvm_gpu::GpuFloatFormat::Float54,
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
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn name(&self) -> &'static str {
        match &self.source {
            EngineSource::External { engine, .. } => engine.info().backend,
            EngineSource::LazyStandalone { cell, .. } => {
                if let Some(Some((engine, _))) = cell.get() {
                    engine.info().backend
                } else {
                    btvm_gpu::probe().map_or_else(|| self.fallback.name(), |i| i.backend)
                }
            }
        }
    }

    fn gpu_min_elements(&self, op: Opcode) -> Option<usize> {
        (self.budget.load_mode() == GpuLoadMode::Normal).then(|| self.scaled_threshold_for(op))
    }

    fn gpu_budget(&self) -> Option<Arc<GpuBudget>> {
        Some(Arc::clone(&self.budget))
    }

    fn flush_gpu_commands(&self) {
        let _ = self.flush_pending_commands();
    }

    fn trim_gpu_vram(&self, memory: &Memory, target_bytes: u64) {
        self.trim_vram(memory, target_bytes);
    }

    fn has_dirty_device_state(&self) -> bool {
        self.get_initialized_resident()
            .is_some_and(|resident| resident.has_dirty())
    }

    fn has_any_device_state(&self) -> bool {
        self.get_initialized_resident()
            .is_some_and(|resident| resident.has_any())
    }

    fn flush_device_to_host(&self, memory: &Memory) {
        if let Some(resident) = self.get_initialized_resident()
            && let Ok(flushed) =
                resident.flush_dirty(|start, vals| memory.write_w27_batch_shared(start, vals))
        {
            Self::sync_residency_changes(memory, &[], &flushed, None);
            self.budget.record_readback_stall(flushed.len() as u64);
            self.budget.set_resident_bytes(resident.resident_bytes());
        }
    }

    fn flush_device_overlapping(&self, memory: &Memory, start: i64, len_trits: i64) {
        if let Some(resident) = self.get_initialized_resident()
            && let Ok(flushed) = resident.flush_overlapping_trits(start, len_trits, |s, vals| {
                memory.write_w27_batch_shared(s, vals)
            })
        {
            Self::sync_residency_changes(memory, &[], &flushed, None);
            self.budget.record_readback_stall(flushed.len() as u64);
            self.budget.set_resident_bytes(resident.resident_bytes());
        }
    }

    fn invalidate_device_cache(&self, memory: &Memory) {
        if let Some(resident) = self.get_initialized_resident()
            && let Ok(flushed) =
                resident.invalidate_all(|start, vals| memory.write_w27_batch_shared(start, vals))
        {
            Self::sync_residency_changes(memory, &[], &flushed, None);
            self.budget.record_readback_stall(flushed.len() as u64);
            self.budget.set_resident_bytes(resident.resident_bytes());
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
        let resident_hit = count >= self.min_elements
            && self.get_initialized_resident().is_some_and(|resident| {
                resident.is_span_resident(a, count)
                    || resident.is_span_resident(b, count)
                    || resident.is_span_resident(dst, count)
            });
        let eligible = match self.budget.load_mode() {
            GpuLoadMode::CpuOnly => {
                if resident_hit || count >= self.threshold_for(op) {
                    self.budget.record_cpu_fallback_budget(1);
                }
                false
            }
            GpuLoadMode::YieldToRender => {
                if resident_hit {
                    true
                } else {
                    if count >= self.threshold_for(op) {
                        self.budget.record_cpu_fallback_budget(1);
                    }
                    false
                }
            }
            GpuLoadMode::Normal => {
                if resident_hit || count >= self.scaled_threshold_for(op) {
                    true
                } else {
                    if count >= self.threshold_for(op) {
                        self.budget.record_cpu_fallback_budget(1);
                    }
                    false
                }
            }
        };
        if !eligible {
            return false;
        }
        let gop = match op {
            Opcode::ADD => btvm_gpu::W27BinOp::Add,
            Opcode::SUB => btvm_gpu::W27BinOp::Sub,
            Opcode::MUL => btvm_gpu::W27BinOp::Mul,
            _ => return false,
        };
        let Some((_, resident)) = self.ensure_engine_and_resident() else {
            return false;
        };
        self.sync_resident_limits(resident);
        if let Ok(outcome) = resident.exec_w27_binop(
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
            self.budget.record_dispatch(1);
            if outcome.resident_hit {
                self.budget.record_resident_hit(1);
            }
            self.budget.record_upload(outcome.uploaded.len() as u64);
            self.budget
                .record_readback_stall(outcome.flushed.len() as u64);
            self.budget.set_resident_bytes(outcome.resident_bytes);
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
            && self.get_initialized_resident().is_some_and(|resident| {
                resident.is_span_resident(lhs, count)
                    || rhs.is_some_and(|(r, w)| w == 27 && resident.is_span_resident(r, count))
            });
        let eligible = match self.budget.load_mode() {
            GpuLoadMode::CpuOnly => {
                if resident_hit || count >= self.threshold_for(op) {
                    self.budget.record_cpu_fallback_budget(1);
                }
                false
            }
            GpuLoadMode::YieldToRender => {
                if resident_hit {
                    true
                } else {
                    if count >= self.threshold_for(op) {
                        self.budget.record_cpu_fallback_budget(1);
                    }
                    false
                }
            }
            GpuLoadMode::Normal => {
                if resident_hit || count >= self.scaled_threshold_for(op) {
                    true
                } else {
                    if count >= self.threshold_for(op) {
                        self.budget.record_cpu_fallback_budget(1);
                    }
                    false
                }
            }
        };
        if !eligible {
            return None;
        }
        let (_, resident) = self.ensure_engine_and_resident()?;
        self.sync_resident_limits(resident);
        let (rop, rhs_start, weights_vec) = match (op, rhs) {
            (Opcode::SUM, None) => (btvm_gpu::W27ReduceOp::Sum, None, None),
            (Opcode::DOT, Some((r, 27))) => (btvm_gpu::W27ReduceOp::Dot, Some(r), None),
            (Opcode::TDOT, Some((w_start, 1))) => {
                if resident.has_dirty() {
                    self.flush_device_overlapping(memory, w_start, count as i64);
                }
                let mut w = vec![0 as Trit; count];
                memory.read_trits_into_unchecked(w_start, &mut w);
                (btvm_gpu::W27ReduceOp::Tdot, None, Some(w))
            }
            _ => return None,
        };
        if let Ok(out) = resident.exec_w27_reduce(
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
            self.budget.record_dispatch(1);
            if out.resident_hit {
                self.budget.record_resident_hit(1);
            }
            self.budget.record_upload(out.uploaded.len() as u64);
            self.budget
                .record_readback_stall(1 + out.flushed.len() as u64);
            self.budget.set_resident_bytes(out.resident_bytes);
            return Some(out.total);
        }
        None
    }

    fn packed_not(&self, bytes: &mut [u8]) {
        if let Some(gpu) = self.engine_for_non_resident(Opcode::NOT, bytes.len())
            && gpu.packed_not(bytes).is_ok()
        {
            self.budget.record_dispatch(1);
            self.budget.record_upload(1);
            self.budget.record_readback_stall(1);
            return;
        }
        self.fallback.packed_not(bytes);
    }

    fn packed_logic(&self, op: Opcode, dst: &mut [u8], rhs: &[u8]) {
        if let Some(gpu) = self.engine_for_non_resident(op, dst.len()) {
            let logic_op = match op {
                Opcode::AND => btvm_gpu::LogicOp::And,
                Opcode::OR => btvm_gpu::LogicOp::Or,
                Opcode::XOR => btvm_gpu::LogicOp::Xor,
                _ => unreachable!("unsupported packed logic opcode"),
            };
            if gpu.packed_logic(logic_op, dst, rhs).is_ok() {
                self.budget.record_dispatch(1);
                self.budget.record_upload(2);
                self.budget.record_readback_stall(1);
                return;
            }
        }
        self.fallback.packed_logic(op, dst, rhs);
    }

    fn lut3(&self, out: &mut [Trit], b: &[Trit], c: &[Trit], table: &[Trit; 27]) {
        if let Some(gpu) = self.engine_for_non_resident(Opcode::LUT3, out.len())
            && gpu.lut3(out, b, c, table).is_ok()
        {
            self.budget.record_dispatch(1);
            self.budget.record_upload(3);
            self.budget.record_readback_stall(1);
            return;
        }
        self.fallback.lut3(out, b, c, table);
    }

    fn int_w27_binop(&self, op: Opcode, out: &mut [i64], a: &[i64], b: &[i64]) {
        if let Some(gpu) = self.engine_for_non_resident(op, out.len()) {
            let res = match op {
                Opcode::ADD => gpu.add_w27(out, a, b),
                Opcode::SUB => gpu.sub_w27(out, a, b),
                Opcode::MUL => gpu.mul_w27(out, a, b),
                _ => unreachable!("unsupported W27 integer batch opcode"),
            };
            if res.is_ok() {
                self.budget.record_dispatch(1);
                self.budget.record_upload(2);
                self.budget.record_readback_stall(1);
                return;
            }
        }
        self.fallback.int_w27_binop(op, out, a, b);
    }

    fn int_binop_trits(&self, op: Opcode, width: Width, out: &mut [Trit], rhs: &[Trit]) {
        self.fallback.int_binop_trits(op, width, out, rhs);
    }

    fn tdot_w27(&self, lhs: &[i64], weights: &[Trit]) -> i128 {
        if let Some(gpu) = self.engine_for_non_resident(Opcode::TDOT, lhs.len())
            && let Ok(total) = gpu.tdot_w27(lhs, weights)
        {
            self.budget.record_dispatch(1);
            self.budget.record_upload(2);
            self.budget.record_readback_stall(1);
            return total;
        }
        self.fallback.tdot_w27(lhs, weights)
    }

    fn tdot_trits(&self, width: Width, lhs: &[Trit], weights: &[Trit]) -> i128 {
        self.fallback.tdot_trits(width, lhs, weights)
    }

    fn dot_w27(&self, lhs: &[i64], rhs: &[i64]) -> i128 {
        if let Some(gpu) = self.engine_for_non_resident(Opcode::DOT, lhs.len())
            && let Ok(total) = gpu.dot_w27(lhs, rhs)
        {
            self.budget.record_dispatch(1);
            self.budget.record_upload(2);
            self.budget.record_readback_stall(1);
            return total;
        }
        self.fallback.dot_w27(lhs, rhs)
    }

    fn sum_w27(&self, lhs: &[i64]) -> i128 {
        if let Some(gpu) = self.engine_for_non_resident(Opcode::SUM, lhs.len())
            && let Ok(total) = gpu.sum_w27(lhs)
        {
            self.budget.record_dispatch(1);
            self.budget.record_upload(1);
            self.budget.record_readback_stall(1);
            return total;
        }
        self.fallback.sum_w27(lhs)
    }

    fn float_binop_trits(&self, op: Opcode, format: FloatFormat, out: &mut [Trit], rhs: &[Trit]) {
        let w = format.total();
        let elems = out.len() / w;
        if let Some(gop) = match op {
            Opcode::FADD => Some(btvm_gpu::GpuFloatOp::Fadd),
            Opcode::FSUB => Some(btvm_gpu::GpuFloatOp::Fsub),
            Opcode::FMUL => Some(btvm_gpu::GpuFloatOp::Fmul),
            Opcode::FDIV => Some(btvm_gpu::GpuFloatOp::Fdiv),
            _ => None,
        } && let Some(gpu) = self.engine_for_non_resident(op, elems)
        {
            let mut gpu_out: Vec<btvm_gpu::GpuFloat> = out
                .chunks_exact(w)
                .map(|c| Self::to_gpu_float(format.decode_unchecked(c)))
                .collect();
            let gpu_rhs: Vec<btvm_gpu::GpuFloat> = rhs
                .chunks_exact(w)
                .map(|c| Self::to_gpu_float(format.decode_unchecked(c)))
                .collect();
            if gpu
                .btf_binop(gop, Self::to_gpu_fmt(format), &mut gpu_out, &gpu_rhs)
                .is_ok()
            {
                for (dst, gv) in out.chunks_exact_mut(w).zip(gpu_out) {
                    format.encode_into(Self::from_gpu_float(gv), dst);
                }
                self.budget.record_dispatch(1);
                self.budget.record_upload(2);
                self.budget.record_readback_stall(1);
                return;
            }
        }
        self.fallback.float_binop_trits(op, format, out, rhs);
    }

    fn float_unary_trits(&self, op: Opcode, format: FloatFormat, out: &mut [Trit]) {
        let w = format.total();
        let elems = out.len() / w;
        if op == Opcode::FSQRT
            && let Some(gpu) = self.engine_for_non_resident(op, elems)
        {
            let mut gpu_out: Vec<btvm_gpu::GpuFloat> = out
                .chunks_exact(w)
                .map(|c| Self::to_gpu_float(format.decode_unchecked(c)))
                .collect();
            if gpu
                .btf_unary(
                    btvm_gpu::GpuFloatOp::Fsqrt,
                    Self::to_gpu_fmt(format),
                    &mut gpu_out,
                )
                .is_ok()
            {
                for (dst, gv) in out.chunks_exact_mut(w).zip(gpu_out) {
                    format.encode_into(Self::from_gpu_float(gv), dst);
                }
                self.budget.record_dispatch(1);
                self.budget.record_upload(1);
                self.budget.record_readback_stall(1);
                return;
            }
        }
        self.fallback.float_unary_trits(op, format, out);
    }
}
