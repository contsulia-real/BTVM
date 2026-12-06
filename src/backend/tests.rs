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
    let mut cfg = BackendConfig::from_policy(BackendPolicy::Simd);
    cfg.enable_gpu = false;
    simd_vm.set_backend_config(cfg);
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
