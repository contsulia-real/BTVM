//! Execution/vector backend abstraction and pure-Safe auto-vectorized reference kernels.

use std::sync::{Arc, OnceLock};

use crate::btf::{self, FloatFormat};
use crate::core::{self, H, M, Trit, Width};
use crate::isa::Opcode;
use crate::memory::Memory;

#[cfg(any(feature = "simd", feature = "gpu"))]
mod accel;
mod budget;
#[cfg(feature = "gpu")]
pub use accel::GpuBackend;
#[cfg(feature = "simd")]
pub use accel::SimdBackend;
pub use budget::{
    DEFAULT_GPU_MAX_RESIDENT_SPANS, DEFAULT_GPU_VRAM_BUDGET_BYTES, GpuBudget, GpuLoadMode,
    GpuStatsSnapshot,
};

pub type LogicTable = [[u8; 243]; 243];

/// Selection policy for optional hardware accelerators (`btvm-simd`, `btvm-jit`, `btvm-gpu`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BackendPolicy {
    /// Use all compiled and device-supported accelerators automatically.
    #[default]
    Auto,
    /// Force the pure-Safe reference interpreter and scalar vector backend.
    Interp,
    /// Enable CPU SIMD vector acceleration, disabling JIT and GPU backends.
    Simd,
    /// Enable Tier-1 JIT + CPU SIMD acceleration, disabling GPU offloading.
    Jit,
    /// Enable GPU + CPU SIMD acceleration, disabling Tier-1 JIT.
    Gpu,
}

/// Runtime accelerator configuration. All compiled accelerators default to enabled in `Auto`
/// mode and degrade cleanly when unsupported by the host device or explicitly disabled.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BackendConfig {
    pub policy: BackendPolicy,
    pub enable_simd: bool,
    pub enable_jit: bool,
    pub enable_gpu: bool,
    pub jit_threshold: u32,
    pub jit_max_regions: usize,
    pub gpu_min_elements: usize,
    pub gpu_vram_budget_bytes: u64,
    pub gpu_max_resident_spans: usize,
}

impl Default for BackendConfig {
    fn default() -> Self {
        Self::auto()
    }
}

impl BackendConfig {
    pub const DEFAULT_JIT_THRESHOLD: u32 = 4096;
    pub const DEFAULT_JIT_MAX_REGIONS: usize = 256;
    pub const DEFAULT_GPU_MIN_ELEMENTS: usize = 65_536;

    pub const fn auto() -> Self {
        Self {
            policy: BackendPolicy::Auto,
            enable_simd: true,
            enable_jit: true,
            enable_gpu: true,
            jit_threshold: Self::DEFAULT_JIT_THRESHOLD,
            jit_max_regions: Self::DEFAULT_JIT_MAX_REGIONS,
            gpu_min_elements: Self::DEFAULT_GPU_MIN_ELEMENTS,
            gpu_vram_budget_bytes: DEFAULT_GPU_VRAM_BUDGET_BYTES,
            gpu_max_resident_spans: DEFAULT_GPU_MAX_RESIDENT_SPANS,
        }
    }

    pub const fn interp() -> Self {
        Self {
            policy: BackendPolicy::Interp,
            enable_simd: false,
            enable_jit: false,
            enable_gpu: false,
            jit_threshold: Self::DEFAULT_JIT_THRESHOLD,
            jit_max_regions: Self::DEFAULT_JIT_MAX_REGIONS,
            gpu_min_elements: Self::DEFAULT_GPU_MIN_ELEMENTS,
            gpu_vram_budget_bytes: DEFAULT_GPU_VRAM_BUDGET_BYTES,
            gpu_max_resident_spans: DEFAULT_GPU_MAX_RESIDENT_SPANS,
        }
    }

    pub const fn from_policy(policy: BackendPolicy) -> Self {
        match policy {
            BackendPolicy::Auto => Self::auto(),
            BackendPolicy::Interp => Self::interp(),
            BackendPolicy::Simd => Self {
                policy,
                enable_simd: true,
                enable_jit: false,
                enable_gpu: false,
                jit_threshold: Self::DEFAULT_JIT_THRESHOLD,
                jit_max_regions: Self::DEFAULT_JIT_MAX_REGIONS,
                gpu_min_elements: Self::DEFAULT_GPU_MIN_ELEMENTS,
                gpu_vram_budget_bytes: DEFAULT_GPU_VRAM_BUDGET_BYTES,
                gpu_max_resident_spans: DEFAULT_GPU_MAX_RESIDENT_SPANS,
            },
            BackendPolicy::Jit => Self {
                policy,
                enable_simd: true,
                enable_jit: true,
                enable_gpu: false,
                jit_threshold: Self::DEFAULT_JIT_THRESHOLD,
                jit_max_regions: Self::DEFAULT_JIT_MAX_REGIONS,
                gpu_min_elements: Self::DEFAULT_GPU_MIN_ELEMENTS,
                gpu_vram_budget_bytes: DEFAULT_GPU_VRAM_BUDGET_BYTES,
                gpu_max_resident_spans: DEFAULT_GPU_MAX_RESIDENT_SPANS,
            },
            BackendPolicy::Gpu => Self {
                policy,
                enable_simd: true,
                enable_jit: false,
                enable_gpu: true,
                jit_threshold: Self::DEFAULT_JIT_THRESHOLD,
                jit_max_regions: Self::DEFAULT_JIT_MAX_REGIONS,
                gpu_min_elements: Self::DEFAULT_GPU_MIN_ELEMENTS,
                gpu_vram_budget_bytes: DEFAULT_GPU_VRAM_BUDGET_BYTES,
                gpu_max_resident_spans: DEFAULT_GPU_MAX_RESIDENT_SPANS,
            },
        }
    }
}

/// Active accelerator capabilities resolved against compile-time features and host hardware.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BackendCaps {
    pub simd_compiled: bool,
    pub simd_active: bool,
    pub simd_isa: &'static str,
    pub jit_compiled: bool,
    pub jit_active: bool,
    pub jit_arch: &'static str,
    pub gpu_compiled: bool,
    pub gpu_active: bool,
    pub gpu_backend: &'static str,
}

/// Resolves active backend capabilities for the requested configuration.
pub fn resolve_caps(config: BackendConfig) -> BackendCaps {
    #[cfg(feature = "simd")]
    let (simd_compiled, simd_isa, simd_active) = {
        let isa = btvm_simd::detected_isa();
        let active = config.enable_simd && btvm_simd::is_accelerated();
        (true, if active { isa } else { "scalar" }, active)
    };
    #[cfg(not(feature = "simd"))]
    let (simd_compiled, simd_isa, simd_active) = {
        let _ = config;
        (false, "scalar", false)
    };
    #[cfg(feature = "jit")]
    let (jit_compiled, jit_arch, jit_active) = {
        let supported = btvm_jit::is_supported();
        (true, btvm_jit::host_arch(), config.enable_jit && supported)
    };
    #[cfg(not(feature = "jit"))]
    let (jit_compiled, jit_arch, jit_active) = {
        let _ = config;
        (false, "none", false)
    };
    #[cfg(feature = "gpu")]
    let (gpu_compiled, gpu_backend, gpu_active) = if config.enable_gpu {
        match btvm_gpu::probe() {
            Some(info) => (true, info.backend, true),
            None => (true, "none", false),
        }
    } else {
        (true, "disabled", false)
    };
    #[cfg(not(feature = "gpu"))]
    let (gpu_compiled, gpu_backend, gpu_active) = (false, "none", false);
    BackendCaps {
        simd_compiled,
        simd_active,
        simd_isa,
        jit_compiled,
        jit_active,
        jit_arch,
        gpu_compiled,
        gpu_active,
        gpu_backend,
    }
}

/// Returns the cached 5-trit-per-byte packed logic table for `AND`, `OR`, or `XOR`.
pub(crate) fn logic_table(opcode: Opcode) -> &'static LogicTable {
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

/// Pluggable data-parallel kernel seam shared between the pure-Safe core and optional accelerators.
pub trait VectorBackend: Send + Sync {
    fn name(&self) -> &'static str;

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        None
    }

    fn gpu_min_elements(&self, _op: Opcode) -> Option<usize> {
        None
    }

    fn gpu_budget(&self) -> Option<Arc<GpuBudget>> {
        None
    }

    fn flush_gpu_commands(&self) {}

    fn trim_gpu_vram(&self, _memory: &Memory, _target_bytes: u64) {}

    fn has_dirty_device_state(&self) -> bool {
        false
    }

    fn has_any_device_state(&self) -> bool {
        false
    }

    fn flush_device_to_host(&self, _memory: &Memory) {}

    fn flush_device_overlapping(&self, _memory: &Memory, _start: i64, _len_trits: i64) {}

    fn invalidate_device_cache(&self, _memory: &Memory) {}

    fn try_resident_w27_binop(
        &self,
        _op: Opcode,
        _memory: &Memory,
        _dst: i64,
        _a: i64,
        _b: i64,
        _count: usize,
    ) -> bool {
        false
    }

    fn try_resident_w27_reduce(
        &self,
        _op: Opcode,
        _memory: &Memory,
        _lhs: i64,
        _rhs: Option<(i64, i64)>,
        _count: usize,
    ) -> Option<i128> {
        None
    }

    fn packed_not(&self, bytes: &mut [u8]);
    fn packed_logic(&self, op: Opcode, dst: &mut [u8], rhs: &[u8]);
    fn lut3(&self, out: &mut [Trit], b: &[Trit], c: &[Trit], table: &[Trit; 27]);

    fn int_w27_binop(&self, op: Opcode, out: &mut [i64], a: &[i64], b: &[i64]);
    fn int_binop_trits(&self, op: Opcode, width: Width, out: &mut [Trit], rhs: &[Trit]);

    fn tdot_w27(&self, lhs: &[i64], weights: &[Trit]) -> i128;
    fn tdot_trits(&self, width: Width, lhs: &[Trit], weights: &[Trit]) -> i128;
    fn dot_w27(&self, lhs: &[i64], rhs: &[i64]) -> i128;
    fn sum_w27(&self, lhs: &[i64]) -> i128;

    fn float_binop_trits(&self, op: Opcode, format: FloatFormat, out: &mut [Trit], rhs: &[Trit]);
    fn float_unary_trits(&self, op: Opcode, format: FloatFormat, out: &mut [Trit]);
}

/// Pure-Safe reference vector backend structured for LLVM auto-vectorization.
#[derive(Clone, Copy, Debug, Default)]
pub struct ScalarBackend;

impl VectorBackend for ScalarBackend {
    fn name(&self) -> &'static str {
        "scalar"
    }

    fn packed_not(&self, bytes: &mut [u8]) {
        for x in bytes {
            *x = 242 - *x;
        }
    }

    fn packed_logic(&self, op: Opcode, dst: &mut [u8], rhs: &[u8]) {
        let table = logic_table(op);
        for (x, &y) in dst.iter_mut().zip(rhs) {
            *x = table[*x as usize][y as usize];
        }
    }

    fn lut3(&self, out: &mut [Trit], b: &[Trit], c: &[Trit], table: &[Trit; 27]) {
        let mut padded = [0 as Trit; 32];
        padded[..27].copy_from_slice(table);
        for ((dst, &vb), &vc) in out.iter_mut().zip(b).zip(c) {
            let idx =
                ((9 * i16::from(*dst) + 3 * i16::from(vb) + i16::from(vc) + 13) as usize) & 31;
            *dst = padded[idx];
        }
    }

    fn int_w27_binop(&self, op: Opcode, out: &mut [i64], a: &[i64], b: &[i64]) {
        match op {
            Opcode::ADD => {
                for ((dst, &va), &vb) in out.iter_mut().zip(a).zip(b) {
                    let s = va + vb;
                    let adj = if s > H {
                        -M
                    } else if s < -H {
                        M
                    } else {
                        0
                    };
                    *dst = s + adj;
                }
            }
            Opcode::SUB => {
                for ((dst, &va), &vb) in out.iter_mut().zip(a).zip(b) {
                    let d = va - vb;
                    let adj = if d > H {
                        -M
                    } else if d < -H {
                        M
                    } else {
                        0
                    };
                    *dst = d + adj;
                }
            }
            Opcode::MUL => {
                for ((dst, &va), &vb) in out.iter_mut().zip(a).zip(b) {
                    *dst = core::mul_mod(va, vb, 27);
                }
            }
            _ => unreachable!("unsupported W27 integer batch opcode"),
        }
    }

    fn int_binop_trits(&self, op: Opcode, width: Width, out: &mut [Trit], rhs: &[Trit]) {
        let wt = width.trits();
        let w = wt as usize;
        match op {
            Opcode::ADD => {
                for (slot, rhs_slot) in out.chunks_exact_mut(w).zip(rhs.chunks_exact(w)) {
                    let a = core::decode_int_unchecked(slot);
                    let b = core::decode_int_unchecked(rhs_slot);
                    core::encode_int_unchecked(core::add_mod(a, b, wt), slot);
                }
            }
            Opcode::SUB => {
                for (slot, rhs_slot) in out.chunks_exact_mut(w).zip(rhs.chunks_exact(w)) {
                    let a = core::decode_int_unchecked(slot);
                    let b = core::decode_int_unchecked(rhs_slot);
                    core::encode_int_unchecked(core::sub_mod(a, b, wt), slot);
                }
            }
            Opcode::MUL => {
                for (slot, rhs_slot) in out.chunks_exact_mut(w).zip(rhs.chunks_exact(w)) {
                    let a = core::decode_int_unchecked(slot);
                    let b = core::decode_int_unchecked(rhs_slot);
                    core::encode_int_unchecked(core::mul_mod(a, b, wt), slot);
                }
            }
            _ => unreachable!("unsupported integer batch opcode"),
        }
    }

    fn tdot_w27(&self, lhs: &[i64], weights: &[Trit]) -> i128 {
        const CHUNK: usize = 1024;
        let mut total = 0i128;
        for (vc, wc) in lhs.chunks(CHUNK).zip(weights.chunks(CHUNK)) {
            let mut partial = 0i64;
            for (&v, &w) in vc.iter().zip(wc) {
                partial += v * i64::from(w);
            }
            total += i128::from(partial);
        }
        total
    }

    fn tdot_trits(&self, width: Width, lhs: &[Trit], weights: &[Trit]) -> i128 {
        let w = width.trits() as usize;
        let mut total = 0i128;
        for (slot, &weight) in lhs.chunks_exact(w).zip(weights) {
            total += i128::from(core::decode_int_unchecked(slot)) * i128::from(weight);
        }
        total
    }

    fn dot_w27(&self, lhs: &[i64], rhs: &[i64]) -> i128 {
        let mut total = 0i128;
        for (&a, &b) in lhs.iter().zip(rhs) {
            total += i128::from(a) * i128::from(b);
        }
        total
    }

    fn sum_w27(&self, lhs: &[i64]) -> i128 {
        const CHUNK: usize = 1024;
        let mut total = 0i128;
        for vc in lhs.chunks(CHUNK) {
            let mut partial = 0i64;
            for &v in vc {
                partial += v;
            }
            total += i128::from(partial);
        }
        total
    }

    fn float_binop_trits(&self, op: Opcode, format: FloatFormat, out: &mut [Trit], rhs: &[Trit]) {
        let w = format.total();
        for (slot, rhs_slot) in out.chunks_exact_mut(w).zip(rhs.chunks_exact(w)) {
            let a = format.decode_unchecked(slot);
            let b = format.decode_unchecked(rhs_slot);
            let value = match op {
                Opcode::FADD => btf::fadd(a, b, format),
                Opcode::FSUB => btf::fsub(a, b, format),
                Opcode::FMUL => btf::fmul(a, b, format),
                Opcode::FDIV => btf::fdiv(a, b, format),
                _ => unreachable!("unsupported float binary batch opcode"),
            };
            format.encode_into(value, slot);
        }
    }

    fn float_unary_trits(&self, op: Opcode, format: FloatFormat, out: &mut [Trit]) {
        let w = format.total();
        for slot in out.chunks_exact_mut(w) {
            let a = format.decode_unchecked(slot);
            let value = match op {
                Opcode::FNEG => btf::fneg(a),
                Opcode::FABS => btf::fabs(a),
                Opcode::FSQRT => btf::fsqrt(a, format),
                _ => unreachable!("unsupported float unary batch opcode"),
            };
            format.encode_into(value, slot);
        }
    }
}

/// Builds the active `VectorBackend` for the given configuration.
pub fn build_vector_backend(config: BackendConfig) -> Arc<dyn VectorBackend> {
    #[cfg(feature = "simd")]
    let cpu: Arc<dyn VectorBackend> = if config.enable_simd && btvm_simd::is_accelerated() {
        Arc::new(SimdBackend)
    } else {
        Arc::new(ScalarBackend)
    };
    #[cfg(not(feature = "simd"))]
    let cpu: Arc<dyn VectorBackend> = Arc::new(ScalarBackend);

    #[cfg(feature = "gpu")]
    if config.enable_gpu {
        let budget = Arc::new(GpuBudget::new(
            config.gpu_vram_budget_bytes,
            config.gpu_max_resident_spans,
        ));
        return Arc::new(GpuBackend::new_lazy_standalone(
            cpu,
            config.gpu_min_elements,
            config.policy == BackendPolicy::Gpu,
            budget,
        ));
    }
    let _ = config;
    cpu
}

#[cfg(test)]
mod tests;
