use super::*;

const H: i64 = 3_812_798_742_493;
const M: i128 = 7_625_597_484_987;

fn wrap_w27(v: i128) -> i64 {
    let mut r = v % M;
    if r > i128::from(H) {
        r -= M;
    } else if r < -i128::from(H) {
        r += M;
    }
    r as i64
}

fn pack5(trits: [i8; 5]) -> u8 {
    let mut b = 0u8;
    let mut p = 1u8;
    for t in trits {
        b += (t + 1) as u8 * p;
        p *= 3;
    }
    b
}

fn unpack5(mut byte: u8) -> [i8; 5] {
    let mut out = [0i8; 5];
    for slot in &mut out {
        *slot = (byte % 3) as i8 - 1;
        byte /= 3;
    }
    out
}

#[test]
fn gpu_kernels_match_reference_across_edges_and_odd_lengths() {
    let Some(engine) = try_global() else {
        return;
    };

    for n in [257usize, 4099, 65537] {
        let mut a = Vec::with_capacity(n);
        let mut b = Vec::with_capacity(n);
        let mut w = Vec::with_capacity(n);
        let mut lut_a = Vec::with_capacity(n);
        let mut lut_b = Vec::with_capacity(n);
        let mut lut_c = Vec::with_capacity(n);
        let mut pa = Vec::with_capacity(n);
        let mut pb = Vec::with_capacity(n);

        for i in 0..n {
            let va = match i % 7 {
                0 => H - (i as i64),
                1 => -H + (i as i64),
                2 => H,
                3 => -H,
                4 => 0,
                _ => ((i as i64 * 1_000_003_819) % H) - (H / 2),
            };
            let vb = match i % 5 {
                0 => -H + (i as i64),
                1 => H - (i as i64),
                2 => H,
                _ => -((i as i64 * 777_777_123) % H),
            };
            a.push(va);
            b.push(vb);
            w.push(((i * 11 + 1) % 3) as i8 - 1);
            lut_a.push(((i * 3) % 3) as i8 - 1);
            lut_b.push(((i * 5 + 1) % 3) as i8 - 1);
            lut_c.push(((i * 7 + 2) % 3) as i8 - 1);
            let t5a = std::array::from_fn(|k| (((i + k) % 3) as i8) - 1);
            let t5b = std::array::from_fn(|k| (((i * 2 + k + 1) % 3) as i8) - 1);
            pa.push(pack5(t5a));
            pb.push(pack5(t5b));
        }

        let mut out_add = vec![0i64; n];
        let mut out_sub = vec![0i64; n];
        let mut out_mul = vec![0i64; n];
        engine.add_w27(&mut out_add, &a, &b).unwrap();
        engine.sub_w27(&mut out_sub, &a, &b).unwrap();
        engine.mul_w27(&mut out_mul, &a, &b).unwrap();

        for i in 0..n {
            assert_eq!(out_add[i], wrap_w27(i128::from(a[i]) + i128::from(b[i])));
            assert_eq!(out_sub[i], wrap_w27(i128::from(a[i]) - i128::from(b[i])));
            assert_eq!(out_mul[i], wrap_w27(i128::from(a[i]) * i128::from(b[i])));
        }

        let ref_sum: i128 = a.iter().copied().map(i128::from).sum();
        let ref_tdot: i128 = a
            .iter()
            .zip(&w)
            .map(|(&va, &wt)| i128::from(va) * i128::from(wt))
            .sum();
        let ref_dot: i128 = a
            .iter()
            .zip(&b)
            .map(|(&va, &vb)| i128::from(va) * i128::from(vb))
            .sum();
        assert_eq!(engine.sum_w27(&a).unwrap(), ref_sum);
        assert_eq!(engine.tdot_w27(&a, &w).unwrap(), ref_tdot);
        assert_eq!(engine.dot_w27(&a, &b).unwrap(), ref_dot);

        let table: [i8; 27] = std::array::from_fn(|i| ((i * 5 + 1) % 3) as i8 - 1);
        let mut gpu_lut = lut_a.clone();
        engine.lut3(&mut gpu_lut, &lut_b, &lut_c, &table).unwrap();
        for i in 0..n {
            let idx = (9 * i16::from(lut_a[i]) + 3 * i16::from(lut_b[i]) + i16::from(lut_c[i]) + 13)
                as usize;
            assert_eq!(gpu_lut[i], table[idx]);
        }

        let mut gpu_not = pa.clone();
        engine.packed_not(&mut gpu_not).unwrap();
        for i in 0..n {
            assert_eq!(gpu_not[i], 242 - pa[i]);
        }

        for op in [LogicOp::And, LogicOp::Or, LogicOp::Xor] {
            let mut gpu_logic = pa.clone();
            engine.packed_logic(op, &mut gpu_logic, &pb).unwrap();
            for i in 0..n {
                let da = unpack5(pa[i]);
                let db = unpack5(pb[i]);
                let ref_d = std::array::from_fn(|k| match op {
                    LogicOp::And => da[k].min(db[k]),
                    LogicOp::Or => da[k].max(db[k]),
                    LogicOp::Xor => {
                        let s = da[k] + db[k];
                        if s > 1 {
                            s - 3
                        } else if s < -1 {
                            s + 3
                        } else {
                            s
                        }
                    }
                });
                assert_eq!(gpu_logic[i], pack5(ref_d));
            }
        }
    }
}

#[test]
fn gpu_resident_batching_handles_rollover_aliases_and_host_dirty_reupload() {
    let Some(engine) = try_global_arc() else {
        return;
    };
    let session = ResidentSession::new(engine);
    let n = 257usize;
    let mut host_a: Vec<i64> = (0..n).map(|i| (i as i64) * 17 - 1000).collect();
    let host_b: Vec<i64> = (0..n).map(|i| (i as i64) * 29 + 500).collect();
    let host_c = std::cell::RefCell::new(vec![0i64; n]);

    let mut ref_a = host_a.clone();
    let ref_b = host_b.clone();
    let mut ref_c = host_c.borrow().clone();

    let mut dirty_a = false;
    let read_span =
        |a: &[i64], b: &[i64], c: &std::cell::RefCell<Vec<i64>>, addr: i64, dst: &mut [i64]| {
            match addr {
                1000 => dst.copy_from_slice(a),
                10_000 => dst.copy_from_slice(b),
                20_000 => dst.copy_from_slice(&c.borrow()),
                _ => panic!("unexpected read addr {addr}"),
            }
        };

    // 40 queued binops (> MAX_BATCH_DISPATCHES = 32) including aliased dst==a and a mid-batch host dirty re-upload.
    for round in 0..40usize {
        if round == 20 {
            // Mutate host_a mid-batch and mark host_dirty.
            host_a[7] = H - 3;
            ref_a[7] = H - 3;
            dirty_a = true;
        }
        let op = match round % 3 {
            0 => W27BinOp::Add,
            1 => W27BinOp::Sub,
            _ => W27BinOp::Mul,
        };
        let (dst, lhs, rhs) = if round % 2 == 0 {
            (20_000, 1000, 10_000)
        } else {
            (20_000, 20_000, 10_000)
        };
        session
            .exec_w27_binop(
                op,
                dst,
                lhs,
                rhs,
                n,
                |addr, _| addr == 1000 && dirty_a,
                |addr, out| read_span(&host_a, &host_b, &host_c, addr, out),
                |addr, vals| match addr {
                    20_000 => host_c.borrow_mut().copy_from_slice(vals),
                    _ => panic!("unexpected write addr {addr}"),
                },
            )
            .unwrap();
        dirty_a = false;

        for i in 0..n {
            let va = if round % 2 == 0 { ref_a[i] } else { ref_c[i] };
            let vb = ref_b[i];
            ref_c[i] = match op {
                W27BinOp::Add => wrap_w27(i128::from(va) + i128::from(vb)),
                W27BinOp::Sub => wrap_w27(i128::from(va) - i128::from(vb)),
                W27BinOp::Mul => wrap_w27(i128::from(va) * i128::from(vb)),
            };
        }
    }

    let red = session
        .exec_w27_reduce(
            W27ReduceOp::Sum,
            20_000,
            None,
            None,
            n,
            |_, _| false,
            |addr, out| read_span(&host_a, &host_b, &host_c, addr, out),
            |addr, vals| match addr {
                20_000 => host_c.borrow_mut().copy_from_slice(vals),
                _ => panic!("unexpected write addr {addr}"),
            },
        )
        .unwrap();
    let expected_sum: i128 = ref_c.iter().copied().map(i128::from).sum();
    assert_eq!(red.total, expected_sum);

    session
        .flush_dirty(|addr, vals| match addr {
            20_000 => host_c.borrow_mut().copy_from_slice(vals),
            _ => panic!("unexpected flush addr {addr}"),
        })
        .unwrap();
    assert_eq!(&*host_c.borrow(), &ref_c);
}

#[test]
fn gpu_btf_handles_special_values_and_sqrt() {
    let Some(engine) = try_global() else {
        return;
    };
    let a = vec![
        GpuFloat::zero(),
        GpuFloat::inf(1),
        GpuFloat::inf(-1),
        GpuFloat::nan(),
        GpuFloat::finite(1, 9, 0), // 9 / 3^44 * 3^0? Wait: finite(sign=1, mag=1, exp=0) in Float27/54
        GpuFloat::finite(-1, 4, 1),
    ];
    let b = vec![
        GpuFloat::finite(1, 1, 0),
        GpuFloat::inf(-1),
        GpuFloat::zero(),
        GpuFloat::finite(1, 1, 0),
        GpuFloat::zero(),
        GpuFloat::finite(1, 4, 1),
    ];

    let mut add_out = a.clone();
    engine
        .btf_binop(GpuFloatOp::Fadd, GpuFloatFormat::Float27, &mut add_out, &b)
        .unwrap();
    assert_eq!(add_out[0], b[0]);
    assert_eq!(add_out[1], GpuFloat::nan());
    assert_eq!(add_out[2], GpuFloat::inf(-1));
    assert_eq!(add_out[3], GpuFloat::nan());
    assert_eq!(add_out[4], a[4]);
    assert_eq!(add_out[5], GpuFloat::zero());

    let mut sqrt_in = vec![
        GpuFloat::zero(),
        GpuFloat::inf(1),
        GpuFloat::inf(-1),
        GpuFloat::nan(),
        GpuFloat::finite(-1, 1_743_392_201, 0),
    ];
    engine
        .btf_unary(GpuFloatOp::Fsqrt, GpuFloatFormat::Float27, &mut sqrt_in)
        .unwrap();
    assert_eq!(sqrt_in[0], GpuFloat::zero());
    assert_eq!(sqrt_in[1], GpuFloat::inf(1));
    assert_eq!(sqrt_in[2], GpuFloat::nan());
    assert_eq!(sqrt_in[3], GpuFloat::nan());
    assert_eq!(sqrt_in[4], GpuFloat::nan());
}

#[test]
fn external_device_zero_copy_export_cow_and_import_roundtrip() {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
    let Ok(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        ..Default::default()
    })) else {
        return;
    };
    let Ok((device, queue)) =
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
    else {
        return;
    };

    let engine = GpuEngine::from_external(device, queue, GpuInfo::from_adapter(&adapter));
    let session = ResidentSession::with_config(
        Arc::clone(&engine),
        ResidentConfig {
            max_spans: 8,
            max_bytes: 16 << 20,
            extra_usages: wgpu::BufferUsages::VERTEX,
        },
    );

    let n = 257usize;
    let host_a: Vec<i64> = (0..n).map(|i| (i as i64) * 13 + 7).collect();
    let host_b: Vec<i64> = (0..n).map(|i| (i as i64) * 5 - 3).collect();
    let mut host_dst = vec![0i64; n];

    session
        .exec_w27_binop(
            W27BinOp::Add,
            30_000,
            1_000,
            10_000,
            n,
            |_, _| false,
            |addr, out| match addr {
                1_000 => out.copy_from_slice(&host_a),
                10_000 => out.copy_from_slice(&host_b),
                _ => panic!("unexpected read {addr}"),
            },
            |_, _| panic!("unexpected early flush during binop"),
        )
        .unwrap();

    // Zero-copy borrow for renderer use (VERTEX usage present, no CPU flush).
    let (view, uploaded) = session
        .borrow_buffer(
            30_000,
            n,
            |_, _| false,
            |_, _| panic!("unexpected cpu read"),
        )
        .unwrap()
        .expect("dst should already be resident in VRAM");
    assert!(uploaded.is_empty());
    assert!(view.dirty);
    assert!(view.buffer.usage().contains(wgpu::BufferUsages::VERTEX));
    assert_eq!(view.byte_len, (n * size_of::<i64>()) as u64);

    // Copy the exported view on the GPU right after VM mutates span 30_000 again.
    // Because `view` was exported (Copy-On-Write), the VM write allocates a fresh buffer
    // rather than mutating or recycling `view.buffer` while a render pass could read it.
    let expected_first: Vec<i64> = host_a
        .iter()
        .zip(&host_b)
        .map(|(&a, &b)| wrap_w27(i128::from(a) + i128::from(b)))
        .collect();
    session
        .exec_w27_binop(
            W27BinOp::Mul,
            30_000,
            30_000,
            10_000,
            n,
            |_, _| false,
            |_, _| panic!("unexpected cpu read"),
            |addr, vals| {
                if addr == 30_000 {
                    host_dst.copy_from_slice(vals);
                }
            },
        )
        .unwrap();

    let staging = engine.device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("test_cow_readback"),
        size: view.byte_len,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut enc = engine
        .device()
        .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
    enc.copy_buffer_to_buffer(&view.buffer, 0, &staging, 0, view.byte_len);
    let copy_sub = engine.queue().submit([enc.finish()]);
    let mut captured_first = vec![0i64; n];
    crate::ops::readback_bytes(
        engine.device(),
        &staging,
        view.byte_len,
        bytemuck::cast_slice_mut(&mut captured_first),
        copy_sub,
    )
    .unwrap();
    assert_eq!(
        captured_first, expected_first,
        "exported buffer must stay immutable across later VM mutations (Copy-On-Write)"
    );

    // Import an externally authored GPU buffer into a resident span and verify GPU SUM reduction.
    let ext_vals: Vec<i64> = (0..n).map(|i| (i as i64) * 3 - 50).collect();
    let ext_bytes = (n * size_of::<i64>()) as u64;
    let ext_buf = engine.device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("test_external_import"),
        size: ext_bytes,
        usage: wgpu::BufferUsages::STORAGE
            | wgpu::BufferUsages::COPY_SRC
            | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    engine
        .queue()
        .write_buffer(&ext_buf, 0, bytemuck::cast_slice(&ext_vals));
    session
        .import_buffer(50_000, n, ext_buf, true, |_, _| {})
        .unwrap();
    let red = session
        .exec_w27_reduce(
            W27ReduceOp::Sum,
            50_000,
            None,
            None,
            n,
            |_, _| false,
            |_, _| panic!("import should prevent cpu upload"),
            |_, _| {},
        )
        .unwrap();
    let expected_sum: i128 = ext_vals.iter().copied().map(i128::from).sum();
    assert_eq!(red.total, expected_sum);
    assert!(red.resident_hit);

    session
        .trim_to(0, |addr, vals| {
            if addr == 30_000 {
                host_dst.copy_from_slice(vals);
            }
        })
        .unwrap();
    assert_eq!(session.resident_bytes(), 0);
    assert!(!session.has_any());
    assert!(!session.has_dirty());
}

#[cfg(target_os = "windows")]
#[test]
fn dx12_fxc_compiles_all_pipelines_and_matches_btf() {
    fn verify_adapter(force_fallback: bool) {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = wgpu::Backends::DX12;
        let mut opts = wgpu::BackendOptions::default();
        opts.dx12.shader_compiler = wgpu::Dx12Compiler::Fxc;
        desc.backend_options = opts;
        let instance = wgpu::Instance::new(desc);

        let Ok(adapter) =
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                force_fallback_adapter: force_fallback,
                ..Default::default()
            }))
        else {
            return;
        };
        let Ok((device, queue)) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
        else {
            return;
        };

        let engine = GpuEngine::from_external(device, queue, GpuInfo::from_adapter(&adapter));

        let mut out_add = vec![0i64; 4];
        engine
            .add_w27(&mut out_add, &[10, H, -H, 42], &[5, 1, -1, -100])
            .unwrap();
        assert_eq!(out_add, vec![15, -H, H, -58]);

        let mut out_mul = vec![0i64; 3];
        engine
            .mul_w27(&mut out_mul, &[123_456, -H, 3], &[654_321, 2, -9])
            .unwrap();
        assert_eq!(
            out_mul,
            vec![
                wrap_w27(123_456i128 * 654_321),
                wrap_w27(-i128::from(H) * 2),
                -27
            ]
        );

        // Canonical Float54 values (mantissa in [min_normal, max_mag], fractional_trits = 44):
        // 1.0 = 3^44 * 3^(0-44), 2.0 = (2*3^43) * 3^(1-44), 3.0 = 3^44 * 3^(1-44), 4.0 = (4*3^43) * 3^(1-44)
        let pow3_43: u128 = 3u128.pow(43);
        let pow3_44: u128 = pow3_43 * 3;
        let one = GpuFloat::finite(1, pow3_44, 0);
        let two = GpuFloat::finite(1, pow3_43 * 2, 1);
        let four = GpuFloat::finite(1, pow3_43 * 4, 1);
        let three = GpuFloat::finite(1, pow3_44, 1);

        let mut out_fadd = vec![one, two];
        engine
            .btf_binop(
                GpuFloatOp::Fadd,
                GpuFloatFormat::Float54,
                &mut out_fadd,
                &[two, one],
            )
            .unwrap();
        assert_eq!(out_fadd, vec![three, three]);

        let mut out_fsub = vec![four, three];
        engine
            .btf_binop(
                GpuFloatOp::Fsub,
                GpuFloatFormat::Float54,
                &mut out_fsub,
                &[one, one],
            )
            .unwrap();
        assert_eq!(out_fsub, vec![three, two]);

        let mut out_fmul = vec![two, three];
        engine
            .btf_binop(
                GpuFloatOp::Fmul,
                GpuFloatFormat::Float54,
                &mut out_fmul,
                &[two, one],
            )
            .unwrap();
        assert_eq!(out_fmul, vec![four, three]);

        let mut out_fdiv = vec![four, three];
        engine
            .btf_binop(
                GpuFloatOp::Fdiv,
                GpuFloatFormat::Float54,
                &mut out_fdiv,
                &[two, three],
            )
            .unwrap();
        assert_eq!(out_fdiv, vec![two, one]);

        let mut out_fsqrt = vec![four, one, GpuFloat::zero()];
        engine
            .btf_unary(GpuFloatOp::Fsqrt, GpuFloatFormat::Float54, &mut out_fsqrt)
            .unwrap();
        assert_eq!(out_fsqrt, vec![two, one, GpuFloat::zero()]);
    }

    // Exercise both primary DX12 hardware adapter and WARP software fallback (CI runner).
    verify_adapter(false);
    verify_adapter(true);

    // Concurrent DX12 FXC WARP pipeline compilation across threads must stay heap-safe.
    let handles: Vec<_> = (0..2)
        .map(|_| std::thread::spawn(|| verify_adapter(true)))
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
}
