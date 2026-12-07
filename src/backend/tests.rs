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
    assert_eq!(build_vector_backend(interp).name(), "scalar");
    if cfg!(feature = "simd") && caps.simd_active {
        assert_eq!(build_vector_backend(simd).name(), caps.simd_isa);
    } else {
        assert_eq!(caps.simd_isa, "scalar");
        assert_eq!(build_vector_backend(simd).name(), "scalar");
    }
    if cfg!(feature = "gpu") && caps.gpu_active {
        assert_eq!(build_vector_backend(auto).name(), caps.gpu_backend);
    } else if cfg!(feature = "simd") && caps.simd_active {
        assert_eq!(build_vector_backend(auto).name(), caps.simd_isa);
    } else {
        assert_eq!(build_vector_backend(auto).name(), "scalar");
    }
}

#[cfg(feature = "simd")]
#[test]
fn simd_backend_matches_reference_interpreter_bit_for_bit() {
    use crate::tef::TefProgram;
    use crate::vm::{ExecState, Vm};

    let src = r#"
.entry 0
.segment code, 0, rx
    ADD.27  [50000], [10000], [30000], 257
    SUB.27  [60000], [10000], [30000], 257
    MUL.27  [70000], [10000], [30000], 257
    TDOT.27 [80000], [10000], [90000], 257
    DOT.27  [80027], [10000], [30000], 257
    SUM.27  [80054], [50000], 257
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
    let mut cfg = BackendConfig::from_policy(BackendPolicy::Simd);
    cfg.enable_gpu = false;
    simd_vm.set_backend_config(cfg);
    setup(&mut simd_vm);
    assert_eq!(simd_vm.run(), ExecState::Halted);

    for (addr, len) in [
        (50_000i128, 257 * 27),
        (60_000, 257 * 27),
        (70_000, 257 * 27),
        (80_000, 81),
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

#[cfg(feature = "gpu")]
#[test]
fn gpu_backend_matches_reference_interpreter_bit_for_bit() {
    use crate::tef::TefProgram;
    use crate::vm::{ExecState, Vm};

    if btvm_gpu::probe().is_none() {
        return;
    }

    let src = r#"
.entry 0
.segment code, 0, rx
    ADD.27  [50000], [10000], [30000], 257
    SUB.27  [60000], [10000], [30000], 257
    MUL.27  [70000], [10000], [30000], 257
    TDOT.27 [80000], [10000], [90000], 257
    DOT.27  [80027], [10000], [30000], 257
    SUM.27  [80054], [50000], 257
    NOT     [95000], [90000], 400
    AND     [95500], [90000], [95000], 400
    OR      [96000], [90000], [95000], 400
    XOR     [96500], [90000], [95000], 400
    LUT3    [97000], [99000], [90000], [95000], [96500], 400
    HALT
.segment data, 10000, rw
    .reserve 90000
"#;
    let prog = TefProgram::from_bytes(&tasm::assemble_to_bytes(src).unwrap()).unwrap();

    let setup = |vm: &mut Vm| {
        let mem = vm.memory_mut();
        for i in 0..400i64 {
            let va = if i % 7 == 0 {
                H - i
            } else {
                i * 1_000_003 - 500_000
            };
            let vb = if i % 5 == 0 { -H + i } else { -(i * 77_777) };
            let w = ((i * 11 + 1) % 3 - 1) as Trit;
            if i < 257 {
                mem.write_int((10_000 + i * 27).into(), Width::W27, va)
                    .unwrap();
                mem.write_int((30_000 + i * 27).into(), Width::W27, vb)
                    .unwrap();
            }
            mem.write_trit((90_000 + i).into(), w).unwrap();
        }
        let lut: [Trit; 27] = std::array::from_fn(|i| ((i * 5 + 1) % 3) as Trit - 1);
        mem.write_trits(99_000, &lut).unwrap();
    };

    let mut ref_vm = Vm::load(&prog).unwrap();
    ref_vm.set_backend_config(BackendConfig::interp());
    setup(&mut ref_vm);
    assert_eq!(ref_vm.run(), ExecState::Halted);

    let mut gpu_vm = Vm::load(&prog).unwrap();
    let mut cfg = BackendConfig::from_policy(BackendPolicy::Gpu);
    cfg.gpu_min_elements = 64;
    gpu_vm.set_backend_config(cfg);
    setup(&mut gpu_vm);
    assert_eq!(gpu_vm.run(), ExecState::Halted);

    for (addr, len) in [
        (50_000i128, 257 * 27),
        (60_000, 257 * 27),
        (70_000, 257 * 27),
        (80_000, 81),
        (95_000, 400),
        (95_500, 400),
        (96_000, 400),
        (96_500, 400),
        (97_000, 400),
    ] {
        assert_eq!(
            gpu_vm.inspect_memory(addr, len).unwrap(),
            ref_vm.inspect_memory(addr, len).unwrap(),
            "GPU mismatch at addr={addr}"
        );
    }
}

#[cfg(feature = "jit")]
#[test]
fn jit_matches_reference_interpreter_loops_faults_and_tril() {
    use crate::tef::TefProgram;
    use crate::vm::{ExecState, FaultKind, Vm};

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
    let tril_prog = TefProgram::from_bytes(&tril::compile_to_tef_bytes(tril_src).unwrap()).unwrap();

    let mut ref_tril = Vm::load(&tril_prog).unwrap();
    ref_tril.set_backend_config(BackendConfig::interp());
    assert_eq!(ref_tril.run(), ExecState::Halted);

    let mut jit_tril = Vm::load(&tril_prog).unwrap();
    jit_tril.set_backend_config(cfg);
    assert_eq!(jit_tril.run(), ExecState::Halted);

    assert_eq!(jit_tril.exit_code(), ref_tril.exit_code());
    assert_eq!(jit_tril.executed_steps(), ref_tril.executed_steps());
}

#[cfg(feature = "jit")]
#[test]
fn jit_leaf_call_chaining_and_stdlib_match_interpreter_bit_and_step_exact() {
    use crate::tef::TefProgram;
    use crate::vm::{ExecState, Vm};

    // 1. TASM loop calling a leaf function via SETFP / JAL / JMP [[FP+0]] / SETFP.
    let src = r#"
.entry 0
.segment code, 0, rx
    FILL.27 [10000], 0, 1
    FILL.27 [10027], 120, 1
    FILL.27 [10054], 1, 1
    FILL.27 [10081], 0, 1
    FILL.27 [10108], 3, 1
    FILL.27 [10135], 7, 1
    SETFP   [10200]
loop:
    SETFP   [FP+108]
    JAL     [FP+0], leaf
    SETFP   [FP-108]
    ADD.27  [10000], [10000], [10027], 1
    SUB.27  [10027], [10027], [10054], 1
    BRCMP.27 [10027], [10081], done, done, loop
done:
    HALT
leaf:
    MUL.27  [10162], [10027], [10108], 1
    ADD.27  [10000], [10000], [10162], 1
    JMP     [FP]
.segment data, 10000, rw
    .reserve 540
"#;
    let prog = TefProgram::from_bytes(&tasm::assemble_to_bytes(src).unwrap()).unwrap();
    let mut ref_vm = Vm::load(&prog).unwrap();
    ref_vm.set_backend_config(BackendConfig::interp());
    assert_eq!(ref_vm.run(), ExecState::Halted);

    let mut jit_vm = Vm::load(&prog).unwrap();
    let mut cfg = BackendConfig::from_policy(BackendPolicy::Jit);
    cfg.jit_threshold = 16;
    jit_vm.set_backend_config(cfg);
    assert_eq!(jit_vm.run(), ExecState::Halted);

    assert_eq!(jit_vm.executed_steps(), ref_vm.executed_steps());
    assert_eq!(
        jit_vm.inspect_memory(10_000, 27 * 8).unwrap(),
        ref_vm.inspect_memory(10_000, 27 * 8).unwrap(),
    );

    // 2. Tril std.math + std.json differential parity (Auto/JIT vs Interp).
    let math_src = r#"
use std.math
func main() -> i27 {
    var acc: f54 = 0.0
    var i: i27 = 1
    while i <= 16 {
        val x = (i as f54) * 0.25
        acc += math.sin_f54(x) + math.exp_f54(x * 0.5)
        i += 1
    }
    return (acc * 1000.0) to i27
}
"#;
    let math_prog = TefProgram::from_bytes(&tril::compile_to_tef_bytes(math_src).unwrap()).unwrap();
    let mut ref_math = Vm::load(&math_prog).unwrap();
    ref_math.set_backend_config(BackendConfig::interp());
    assert_eq!(ref_math.run(), ExecState::Halted);

    let mut jit_math = Vm::load(&math_prog).unwrap();
    jit_math.set_backend_config(BackendConfig::auto());
    assert_eq!(jit_math.run(), ExecState::Halted);
    assert_eq!(jit_math.exit_code(), ref_math.exit_code());
    assert_eq!(jit_math.executed_steps(), ref_math.executed_steps());

    let json_src = r#"
use std.json
func main() -> Result<i27, Error> {
    var total: i27 = 0
    var i: i27 = 0
    while i < 12 {
        val doc = json.parse("{\"a\":[1,2,3],\"b\":true,\"c\":\"hi\"}")?
        total += doc.stringify()?.len()
        i += 1
    }
    return Ok(total)
}
"#;
    let json_prog = TefProgram::from_bytes(&tril::compile_to_tef_bytes(json_src).unwrap()).unwrap();
    let mut ref_json = Vm::load(&json_prog).unwrap();
    ref_json.set_backend_config(BackendConfig::interp());
    assert_eq!(ref_json.run(), ExecState::Halted);

    let mut jit_json = Vm::load(&json_prog).unwrap();
    jit_json.set_backend_config(BackendConfig::auto());
    assert_eq!(jit_json.run(), ExecState::Halted);
    assert_eq!(jit_json.exit_code(), ref_json.exit_code());
    assert_eq!(jit_json.executed_steps(), ref_json.executed_steps());
}

#[test]
fn scalar_backend_kernels_match_reference_semantics() {
    let backend = ScalarBackend;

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

#[cfg(feature = "gpu")]
#[test]
fn gpu_resident_chain_and_coherence_matches_interpreter() {
    use crate::tef::TefProgram;
    use crate::vm::{ExecState, Vm};

    if btvm_gpu::probe().is_none() {
        return;
    }

    // Chained W27 pipeline:
    // 1. ADD.27 -> MUL.27 (aliased dst == a) -> SUB.27 -> MUL.27 -> TDOT.27 -> DOT.27 -> SUM.27
    // 2. Interleaved CPU scalar writes (FILL.27) into both a synced input [10000..] and
    //    a device-dirty output [50000..]
    // 3. Subsequent GPU ADD.27 + SUM.27 observing both scalar mutations cleanly.
    let src = r#"
.entry 0
.segment code, 0, rx
    ADD.27  [50000], [10000], [30000], 257
    MUL.27  [50000], [50000], [30000], 257
    SUB.27  [60000], [50000], [10000], 257
    MUL.27  [70000], [60000], [50000], 257
    TDOT.27 [80000], [70000], [90000], 257
    DOT.27  [80027], [60000], [70000], 257
    SUM.27  [80054], [70000], 257
    FILL.27 [10027], 12345, 1
    FILL.27 [50054], -777, 1
    ADD.27  [70000], [10000], [50000], 257
    SUM.27  [80081], [70000], 257
    HALT
.segment data, 10000, rw
    .reserve 90000
"#;
    let prog = TefProgram::from_bytes(&tasm::assemble_to_bytes(src).unwrap()).unwrap();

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
    };

    let mut ref_vm = Vm::load(&prog).unwrap();
    ref_vm.set_backend_config(BackendConfig::interp());
    setup(&mut ref_vm);
    assert_eq!(ref_vm.run(), ExecState::Halted);

    let mut gpu_vm = Vm::load(&prog).unwrap();
    let mut cfg = BackendConfig::from_policy(BackendPolicy::Gpu);
    cfg.gpu_min_elements = 64;
    gpu_vm.set_backend_config(cfg);
    setup(&mut gpu_vm);
    assert_eq!(gpu_vm.run(), ExecState::Halted);

    for (addr, len) in [
        (10_000i128, 257 * 27),
        (50_000, 257 * 27),
        (60_000, 257 * 27),
        (70_000, 257 * 27),
        (80_000, 108),
    ] {
        assert_eq!(
            gpu_vm.inspect_memory(addr, len).unwrap(),
            ref_vm.inspect_memory(addr, len).unwrap(),
            "GPU resident coherence mismatch at addr={addr}"
        );
    }
}

#[cfg(feature = "gpu")]
#[test]
fn gpu_float_backend_matches_reference_interpreter_bit_for_bit() {
    use crate::btf::{self, DecodedFloat, FloatFormat};
    use crate::tef::TefProgram;
    use crate::vm::{ExecState, Vm};

    if btvm_gpu::probe().is_none() {
        return;
    }

    // Differential test directly against `btf::*` on `GpuEngine::btf_*` for edge cases + midpoints.
    let engine = btvm_gpu::try_global().unwrap();
    for fmt in [FloatFormat::Float27, FloatFormat::Float54] {
        let mut samples = vec![
            DecodedFloat::Zero,
            DecodedFloat::Inf(1),
            DecodedFloat::Inf(-1),
            DecodedFloat::NaN,
            btf::itof(0, fmt),
            btf::itof(1, fmt),
            btf::itof(-1, fmt),
            btf::itof(2, fmt),
            btf::itof(-2, fmt),
            btf::itof(3, fmt),
            btf::itof(H, fmt),
            btf::itof(-H, fmt),
            DecodedFloat::Finite {
                sign: 1,
                mag: 1,
                exp: fmt.e_min(),
            },
            DecodedFloat::Finite {
                sign: -1,
                mag: 1,
                exp: fmt.e_min(),
            },
            DecodedFloat::Finite {
                sign: 1,
                mag: (1 << 20),
                exp: fmt.e_max() - 1,
            },
        ];
        for k in 0..120i64 {
            samples.push(btf::itof((k * 1_000_003) - 60_000_000, fmt));
        }
        let gfmt = match fmt {
            FloatFormat::Float27 => btvm_gpu::GpuFloatFormat::Float27,
            FloatFormat::Float54 => btvm_gpu::GpuFloatFormat::Float54,
        };
        let to_g = |d: DecodedFloat| match d {
            DecodedFloat::Zero => btvm_gpu::GpuFloat::zero(),
            DecodedFloat::Finite { sign, mag, exp } => btvm_gpu::GpuFloat::finite(sign, mag, exp),
            DecodedFloat::Inf(s) => btvm_gpu::GpuFloat::inf(s),
            DecodedFloat::NaN => btvm_gpu::GpuFloat::nan(),
        };
        let mut pairs_a = Vec::new();
        let mut pairs_b = Vec::new();
        for &x in &samples {
            for &y in &samples[..20] {
                pairs_a.push(x);
                pairs_b.push(y);
            }
        }
        let gpu_rhs: Vec<_> = pairs_b.iter().copied().map(to_g).collect();
        for (op, gop) in [
            (Opcode::FADD, btvm_gpu::GpuFloatOp::Fadd),
            (Opcode::FSUB, btvm_gpu::GpuFloatOp::Fsub),
            (Opcode::FMUL, btvm_gpu::GpuFloatOp::Fmul),
            (Opcode::FDIV, btvm_gpu::GpuFloatOp::Fdiv),
        ] {
            let mut gpu_out: Vec<_> = pairs_a.iter().copied().map(to_g).collect();
            engine.btf_binop(gop, gfmt, &mut gpu_out, &gpu_rhs).unwrap();
            for ((&x, &y), got) in pairs_a.iter().zip(&pairs_b).zip(gpu_out) {
                let expected = match op {
                    Opcode::FADD => btf::fadd(x, y, fmt),
                    Opcode::FSUB => btf::fsub(x, y, fmt),
                    Opcode::FMUL => btf::fmul(x, y, fmt),
                    Opcode::FDIV => btf::fdiv(x, y, fmt),
                    _ => unreachable!(),
                };
                assert_eq!(
                    got,
                    to_g(expected),
                    "GPU {op:?} {fmt:?} mismatch for ({x:?}, {y:?})"
                );
            }
        }
        let mut gpu_sqrt: Vec<_> = samples.iter().copied().map(to_g).collect();
        engine
            .btf_unary(btvm_gpu::GpuFloatOp::Fsqrt, gfmt, &mut gpu_sqrt)
            .unwrap();
        for (&x, got) in samples.iter().zip(gpu_sqrt) {
            assert_eq!(
                got,
                to_g(btf::fsqrt(x, fmt)),
                "GPU FSQRT {fmt:?} mismatch for {x:?}"
            );
        }
    }

    // Full VM end-to-end differential test for .27 and .54 float vector instructions.
    let src = r#"
.entry 0
.segment code, 0, rx
    FADD.27  [100000], [10000], [30000], 130
    FSUB.27  [110000], [10000], [30000], 130
    FMUL.27  [120000], [10000], [30000], 130
    FDIV.27  [130000], [10000], [30000], 130
    FSQRT.27 [140000], [10000], 130
    FADD.54  [200000], [50000], [70000], 130
    FSUB.54  [210000], [50000], [70000], 130
    FMUL.54  [220000], [50000], [70000], 130
    FDIV.54  [230000], [50000], [70000], 130
    FSQRT.54 [240000], [50000], 130
    HALT
.segment data, 10000, rw
    .reserve 250000
"#;
    let prog = TefProgram::from_bytes(&tasm::assemble_to_bytes(src).unwrap()).unwrap();
    let setup = |vm: &mut Vm| {
        let mem = vm.memory_mut();
        for i in 0..130i64 {
            let f27a = btf::fdiv(
                btf::itof(i * 101 - 2500, FloatFormat::Float27),
                btf::itof(7, FloatFormat::Float27),
                FloatFormat::Float27,
            );
            let f27b = btf::itof((i % 19) - 9, FloatFormat::Float27);
            let f54a = btf::fdiv(
                btf::itof(i * 1_000_003 - 50_000_000, FloatFormat::Float54),
                btf::itof(13, FloatFormat::Float54),
                FloatFormat::Float54,
            );
            let f54b = btf::itof((i % 23) - 11, FloatFormat::Float54);
            let mut b27 = [0 as Trit; 27];
            let mut b54 = [0 as Trit; 54];
            FloatFormat::Float27.encode_into(f27a, &mut b27);
            mem.write_trits((10_000 + i * 27).into(), &b27).unwrap();
            FloatFormat::Float27.encode_into(f27b, &mut b27);
            mem.write_trits((30_000 + i * 27).into(), &b27).unwrap();
            FloatFormat::Float54.encode_into(f54a, &mut b54);
            mem.write_trits((50_000 + i * 54).into(), &b54).unwrap();
            FloatFormat::Float54.encode_into(f54b, &mut b54);
            mem.write_trits((70_000 + i * 54).into(), &b54).unwrap();
        }
    };

    let mut ref_vm = Vm::load(&prog).unwrap();
    ref_vm.set_backend_config(BackendConfig::interp());
    setup(&mut ref_vm);
    assert_eq!(ref_vm.run(), ExecState::Halted);

    let mut gpu_vm = Vm::load(&prog).unwrap();
    let mut cfg = BackendConfig::from_policy(BackendPolicy::Gpu);
    cfg.gpu_min_elements = 64;
    gpu_vm.set_backend_config(cfg);
    setup(&mut gpu_vm);
    assert_eq!(gpu_vm.run(), ExecState::Halted);

    for (addr, len) in [
        (100_000i128, 130 * 27),
        (110_000, 130 * 27),
        (120_000, 130 * 27),
        (130_000, 130 * 27),
        (140_000, 130 * 27),
        (200_000, 130 * 54),
        (210_000, 130 * 54),
        (220_000, 130 * 54),
        (230_000, 130 * 54),
        (240_000, 130 * 54),
    ] {
        assert_eq!(
            gpu_vm.inspect_memory(addr, len).unwrap(),
            ref_vm.inspect_memory(addr, len).unwrap(),
            "GPU float mismatch at addr={addr}"
        );
    }
}

#[cfg(feature = "gpu")]
#[test]
fn shared_gpu_game_engine_interop_and_budget_load_shedding() {
    use crate::backend::{GpuBudget, GpuLoadMode};
    use crate::tef::TefProgram;
    use crate::vm::{ExecState, Vm};

    let Some(shared_engine) = btvm_gpu::GpuEngine::try_standalone() else {
        return;
    };
    let budget = Arc::new(GpuBudget::new(8 << 20, 8));

    // Step 1: Two resident W27 vector ops (ADD -> MUL) chained without CPU readback stall, then
    // zero-copy borrowed as a renderer VERTEX buffer.
    let src = r#"
.entry 0
.segment code, 0, rx
    ADD.27 [150000], [10000], [80000], 128
    MUL.27 [220000], [150000], [80000], 128
    HALT
.segment data, 10000, rw
    .reserve 290000
"#;
    let prog = TefProgram::from_bytes(&tasm::assemble_to_bytes(src).unwrap()).unwrap();
    let init_data = |vm: &mut Vm| {
        let mem = vm.memory_mut();
        for i in 0..128i64 {
            let mut tr = [0 as Trit; 27];
            core::encode_int_unchecked(i * 19 - 500, &mut tr);
            mem.write_trits((10_000 + i * 27).into(), &tr).unwrap();
            core::encode_int_unchecked((i % 17) - 8, &mut tr);
            mem.write_trits((80_000 + i * 27).into(), &tr).unwrap();
        }
    };

    let mut ref_vm = Vm::load(&prog).unwrap();
    ref_vm.set_backend_config(BackendConfig::interp());
    init_data(&mut ref_vm);
    assert_eq!(ref_vm.run(), ExecState::Halted);

    let mut vm = Vm::load(&prog).unwrap();
    let mut cfg = BackendConfig::from_policy(BackendPolicy::Gpu);
    cfg.gpu_min_elements = 64;
    vm.set_backend_config(cfg);
    let _gpu = vm.attach_shared_gpu(
        Arc::clone(&shared_engine),
        btvm_gpu::wgpu::BufferUsages::VERTEX,
        Arc::clone(&budget),
    );
    init_data(&mut vm);
    assert_eq!(vm.run(), ExecState::Halted);

    let frame1 = budget.take_frame_stats();
    assert_eq!(frame1.dispatches, 2);
    assert_eq!(frame1.resident_hits, 1);
    assert_eq!(
        frame1.readback_stalls, 0,
        "chained binops must stay in VRAM"
    );
    assert!(frame1.resident_bytes > 0);

    // Zero-copy borrow directly on the shared device before any CPU memory inspection.
    {
        let view = vm
            .borrow_gpu_buffer(220_000, 128)
            .unwrap()
            .expect("MUL output should be resident on GPU");
        assert!(
            view.buffer
                .usage()
                .contains(btvm_gpu::wgpu::BufferUsages::VERTEX)
        );
        assert!(view.dirty);
    }

    assert_eq!(
        vm.inspect_memory(220_000, 128 * 27).unwrap(),
        ref_vm.inspect_memory(220_000, 128 * 27).unwrap()
    );

    // Step 2: Under CpuOnly, GPU dispatches are shed to CPU while producing bit-exact output.
    budget.set_load_mode(GpuLoadMode::CpuOnly);
    let mut vm_shed = Vm::load(&prog).unwrap();
    vm_shed.set_backend_config(cfg);
    let _ = vm_shed.attach_shared_gpu(
        Arc::clone(&shared_engine),
        btvm_gpu::wgpu::BufferUsages::empty(),
        Arc::clone(&budget),
    );
    init_data(&mut vm_shed);
    assert_eq!(vm_shed.run(), ExecState::Halted);
    let frame2 = budget.take_frame_stats();
    assert_eq!(frame2.dispatches, 0);
    assert!(frame2.cpu_fallbacks_budget >= 2);
    assert_eq!(
        vm_shed.inspect_memory(220_000, 128 * 27).unwrap(),
        ref_vm.inspect_memory(220_000, 128 * 27).unwrap()
    );

    // Step 3: Under YieldToRender, non-resident ops also shed cleanly.
    budget.set_load_mode(GpuLoadMode::YieldToRender);
    let mut vm_yield = Vm::load(&prog).unwrap();
    vm_yield.set_backend_config(cfg);
    let _ = vm_yield.attach_shared_gpu(
        Arc::clone(&shared_engine),
        btvm_gpu::wgpu::BufferUsages::empty(),
        Arc::clone(&budget),
    );
    init_data(&mut vm_yield);
    assert_eq!(vm_yield.run(), ExecState::Halted);
    let frame3 = budget.take_frame_stats();
    assert_eq!(frame3.dispatches, 0);
    assert!(frame3.cpu_fallbacks_budget >= 2);
    assert_eq!(
        vm_yield.inspect_memory(220_000, 128 * 27).unwrap(),
        ref_vm.inspect_memory(220_000, 128 * 27).unwrap()
    );

    vm.trim_gpu_vram(0);
    assert_eq!(budget.stats().resident_bytes, 0);
}
