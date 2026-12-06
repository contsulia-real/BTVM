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
