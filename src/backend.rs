//! Execution/vector backend abstraction and pure-Safe auto-vectorized reference kernels.

use std::sync::{Arc, OnceLock};

use crate::btf::{self, FloatFormat};
use crate::core::{self, H, M, Trit, Width};
use crate::isa::Opcode;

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
    pub gpu_min_elements: usize,
}

impl Default for BackendConfig {
    fn default() -> Self {
        Self::auto()
    }
}

impl BackendConfig {
    pub const DEFAULT_JIT_THRESHOLD: u32 = 4096;
    pub const DEFAULT_GPU_MIN_ELEMENTS: usize = 16_384;

    pub const fn auto() -> Self {
        Self {
            policy: BackendPolicy::Auto,
            enable_simd: true,
            enable_jit: true,
            enable_gpu: true,
            jit_threshold: Self::DEFAULT_JIT_THRESHOLD,
            gpu_min_elements: Self::DEFAULT_GPU_MIN_ELEMENTS,
        }
    }

    pub const fn interp() -> Self {
        Self {
            policy: BackendPolicy::Interp,
            enable_simd: false,
            enable_jit: false,
            enable_gpu: false,
            jit_threshold: Self::DEFAULT_JIT_THRESHOLD,
            gpu_min_elements: Self::DEFAULT_GPU_MIN_ELEMENTS,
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
                gpu_min_elements: Self::DEFAULT_GPU_MIN_ELEMENTS,
            },
            BackendPolicy::Jit => Self {
                policy,
                enable_simd: true,
                enable_jit: true,
                enable_gpu: false,
                jit_threshold: Self::DEFAULT_JIT_THRESHOLD,
                gpu_min_elements: Self::DEFAULT_GPU_MIN_ELEMENTS,
            },
            BackendPolicy::Gpu => Self {
                policy,
                enable_simd: true,
                enable_jit: false,
                enable_gpu: true,
                jit_threshold: Self::DEFAULT_JIT_THRESHOLD,
                gpu_min_elements: Self::DEFAULT_GPU_MIN_ELEMENTS,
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
    BackendCaps {
        simd_compiled,
        simd_active,
        simd_isa,
        jit_compiled,
        jit_active,
        jit_arch,
        gpu_compiled: false,
        gpu_active: false,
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

/// Builds the active `VectorBackend` for the given configuration.
pub fn build_vector_backend(config: BackendConfig) -> Arc<dyn VectorBackend> {
    #[cfg(feature = "simd")]
    if config.enable_simd && btvm_simd::is_accelerated() {
        return Arc::new(SimdBackend);
    }
    let _ = config;
    Arc::new(ScalarBackend)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_config_and_caps_reflect_policies() {
        let auto = BackendConfig::auto();
        assert_eq!(auto.policy, BackendPolicy::Auto);
        assert!(auto.enable_simd && auto.enable_jit && auto.enable_gpu);

        let interp = BackendConfig::interp();
        assert_eq!(interp.policy, BackendPolicy::Interp);
        assert!(!interp.enable_simd && !interp.enable_jit && !interp.enable_gpu);

        let simd = BackendConfig::from_policy(BackendPolicy::Simd);
        assert!(simd.enable_simd && !simd.enable_jit && !simd.enable_gpu);

        let jit = BackendConfig::from_policy(BackendPolicy::Jit);
        assert!(jit.enable_simd && jit.enable_jit && !jit.enable_gpu);

        let gpu = BackendConfig::from_policy(BackendPolicy::Gpu);
        assert!(gpu.enable_simd && !gpu.enable_jit && gpu.enable_gpu);

        let caps = resolve_caps(auto);
        if cfg!(feature = "simd") && caps.simd_active {
            assert_eq!(build_vector_backend(auto).name(), caps.simd_isa);
            assert_eq!(build_vector_backend(interp).name(), "scalar");
        } else {
            assert_eq!(caps.simd_isa, "scalar");
            assert_eq!(build_vector_backend(auto).name(), "scalar");
        }
    }

    #[cfg(all(test, feature = "simd"))]
    #[test]
    fn simd_backend_matches_reference_interpreter_bit_for_bit() {
        use crate::tef::TefProgram;
        use crate::vm::{ExecState, Vm};

        let src = r#"
.entry 0
.segment code, 0, rx
    ADD.27  [50000], [10000], [30000], 257
    SUB.27  [60000], [10000], [30000], 257
    MUL.27  [70000], [10000], [30000], 65
    TDOT.27 [80000], [10000], [90000], 257
    SUM.27  [80027], [50000], 257
    NOT     [95000], [90000], 257
    AND     [95500], [90000], [95000], 257
    OR      [96000], [90000], [95000], 257
    XOR     [96500], [90000], [95000], 257
    LUT3    [97000], [99000], [90000], [95000], [96500], 257
    COPY    [97500], [50000], 257
    HALT
.segment data, 10000, rw
    .reserve 90000
"#;
        let bytes = tasm::assemble_to_bytes(src).unwrap();
        let prog = TefProgram::from_bytes(&bytes).unwrap();

        let setup = |vm: &mut Vm| {
            let mem = vm.memory_mut();
            for i in 0..257i64 {
                let va = if i % 7 == 0 {
                    H - i
                } else {
                    i * 1_000_003 - 500_000
                };
                let vb = if i % 5 == 0 { -H + i } else { -(i * 77_777) };
                let w = ((i * 11 + 1) % 3 - 1) as Trit;
                mem.write_int((10_000 + i * 27).into(), Width::W27, va)
                    .unwrap();
                mem.write_int((30_000 + i * 27).into(), Width::W27, vb)
                    .unwrap();
                mem.write_trit((90_000 + i).into(), w).unwrap();
            }
            let lut: [Trit; 27] = std::array::from_fn(|i| ((i * 5 + 1) % 3) as Trit - 1);
            mem.write_trits(99_000, &lut).unwrap();
        };

        let mut ref_vm = Vm::load(&prog).unwrap();
        ref_vm.set_backend_config(BackendConfig::interp());
        setup(&mut ref_vm);
        assert_eq!(ref_vm.run(), ExecState::Halted);

        let mut simd_vm = Vm::load(&prog).unwrap();
        simd_vm.set_backend_config(BackendConfig::auto());
        setup(&mut simd_vm);
        assert_eq!(simd_vm.run(), ExecState::Halted);

        for (addr, len) in [
            (50_000i128, 257 * 27),
            (60_000, 257 * 27),
            (70_000, 65 * 27),
            (80_000, 54),
            (95_000, 257),
            (95_500, 257),
            (96_000, 257),
            (96_500, 257),
            (97_000, 257),
            (97_500, 257),
        ] {
            assert_eq!(
                simd_vm.inspect_memory(addr, len).unwrap(),
                ref_vm.inspect_memory(addr, len).unwrap(),
                "mismatch at addr={addr}"
            );
        }
    }

    #[cfg(all(test, feature = "jit"))]
    #[test]
    fn jit_matches_reference_interpreter_loops_faults_and_tril() {
        use crate::tef::TefProgram;
        use crate::vm::{ExecState, FaultKind, Vm};

        // 1. Nested loop + wraparound + division-by-zero fault at exact PC.
        let src = r#"
.entry 0
.segment code, 0, rx
    FILL.27 [10000], 0, 1
    FILL.27 [10027], 1, 1
    FILL.27 [10054], 1, 1
    FILL.27 [10081], 500, 1
    FILL.27 [10108], 7, 1
loop:
    ADD.27  [10000], [10000], [10027], 1
    ADD.27  [10027], [10027], [10054], 1
    BRCMP.27 [10027], [10081], loop, loop, done
done:
    MUL.27  [10135], [10000], [10108], 1
    FILL.27 [10162], 0, 1
    DIV.27  [10189], [10135], [10162], 1
    HALT
.segment data, 10000, rw
    .reserve 540
"#;
        let prog = TefProgram::from_bytes(&tasm::assemble_to_bytes(src).unwrap()).unwrap();

        let mut ref_vm = Vm::load(&prog).unwrap();
        ref_vm.set_backend_config(BackendConfig::interp());
        assert_eq!(ref_vm.run(), ExecState::Faulted);

        let mut jit_vm = Vm::load(&prog).unwrap();
        let mut cfg = BackendConfig::auto();
        cfg.jit_threshold = 4;
        jit_vm.set_backend_config(cfg);
        assert_eq!(jit_vm.run(), ExecState::Faulted);

        assert_eq!(
            jit_vm.controllers()[0].fault(),
            ref_vm.controllers()[0].fault()
        );
        assert_eq!(
            jit_vm.controllers()[0].fault().unwrap().kind,
            FaultKind::DivisionByZero
        );
        assert_eq!(jit_vm.executed_steps(), ref_vm.executed_steps());
        assert_eq!(
            jit_vm.inspect_memory(10_000, 27 * 8).unwrap(),
            ref_vm.inspect_memory(10_000, 27 * 8).unwrap(),
        );

        // 2. Clean halting Tril loop with std.algo + branches + function calls.
        let tril_src = r#"
use std.algo
func main() -> i27 {
    var xs = list<i27>.new()
    var i: i27 = 200
    while i > 0 {
        xs.push((i * 37) % 97)
        i -= 1
    }
    algo.sort(xs)
    var sum: i27 = 0
    for j in 0..xs.len() {
        sum += xs[j]
    }
    return sum % 1000
}
"#;
        let tril_prog =
            TefProgram::from_bytes(&tril::compile_to_tef_bytes(tril_src).unwrap()).unwrap();

        let mut ref_tril = Vm::load(&tril_prog).unwrap();
        ref_tril.set_backend_config(BackendConfig::interp());
        assert_eq!(ref_tril.run(), ExecState::Halted);

        let mut jit_tril = Vm::load(&tril_prog).unwrap();
        jit_tril.set_backend_config(cfg);
        assert_eq!(jit_tril.run(), ExecState::Halted);

        assert_eq!(jit_tril.exit_code(), ref_tril.exit_code());
        assert_eq!(jit_tril.executed_steps(), ref_tril.executed_steps());
    }

    #[test]
    fn scalar_backend_kernels_match_reference_semantics() {
        let backend = ScalarBackend;

        // W27 ADD / SUB / MUL including +-H wraparound.
        let a = [H, -H, 123_456_789, -42, 0];
        let b = [1, -1, 987_654_321, H, -H];
        let mut add_out = [0; 5];
        let mut sub_out = [0; 5];
        let mut mul_out = [0; 5];
        backend.int_w27_binop(Opcode::ADD, &mut add_out, &a, &b);
        backend.int_w27_binop(Opcode::SUB, &mut sub_out, &a, &b);
        backend.int_w27_binop(Opcode::MUL, &mut mul_out, &a, &b);
        for i in 0..5 {
            assert_eq!(add_out[i], core::add_mod(a[i], b[i], 27));
            assert_eq!(sub_out[i], core::sub_mod(a[i], b[i], 27));
            assert_eq!(mul_out[i], core::mul_mod(a[i], b[i], 27));
        }

        // TDOT, DOT, SUM on W27.
        let w = [1 as Trit, -1, 0, 1, -1];
        assert_eq!(
            backend.tdot_w27(&a, &w),
            i128::from(H) - i128::from(-H) + i128::from(-42)
        );
        assert_eq!(
            backend.dot_w27(&a, &b),
            a.iter()
                .zip(b.iter())
                .map(|(&x, &y)| i128::from(x) * i128::from(y))
                .sum::<i128>()
        );
        assert_eq!(backend.sum_w27(&a), a.iter().map(|&x| i128::from(x)).sum());

        // LUT3 & packed_logic & packed_not.
        let table: [Trit; 27] = std::array::from_fn(|i| ((i % 3) as Trit) - 1);
        let mut out_lut = [-1 as Trit, 0, 1, 1, -1, 0];
        let lb = [0 as Trit, 1, -1, 1, 0, -1];
        let lc = [1 as Trit, 0, -1, 1, -1, 0];
        let expected_lut: Vec<Trit> = out_lut
            .iter()
            .zip(lb.iter())
            .zip(lc.iter())
            .map(|((&x, &y), &z)| core::lut3(&table, x, y, z))
            .collect();
        backend.lut3(&mut out_lut, &lb, &lc, &table);
        assert_eq!(out_lut.as_slice(), expected_lut.as_slice());

        let mut packed = [0u8, 121, 242];
        let rhs = [242u8, 13, 200];
        backend.packed_logic(Opcode::XOR, &mut packed, &rhs);
        let tbl = logic_table(Opcode::XOR);
        assert_eq!(packed, [tbl[0][242], tbl[121][13], tbl[242][200]]);
        backend.packed_not(&mut packed);
        assert_eq!(
            packed,
            [242 - tbl[0][242], 242 - tbl[121][13], 242 - tbl[242][200]]
        );
    }
}
