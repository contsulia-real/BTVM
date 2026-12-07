use super::*;

#[test]
fn simd_kernels_match_scalar_across_lengths_and_boundaries() {
    let table: [i8; 27] = std::array::from_fn(|i| (((i * 7 + 1) % 3) as i8) - 1);

    for len in [
        0usize, 1, 3, 4, 5, 7, 15, 16, 17, 31, 32, 33, 63, 64, 129, 255, 257, 515,
    ] {
        // packed_not + packed_logic
        let mut lhs_p: Vec<u8> = (0..len).map(|i| ((i * 37 + 11) % 243) as u8).collect();
        let rhs_p: Vec<u8> = (0..len).map(|i| ((i * 53 + 7) % 243) as u8).collect();

        let mut not_ref = lhs_p.clone();
        scalar::packed_not_scalar(&mut not_ref);
        let mut not_simd = lhs_p.clone();
        packed_not(&mut not_simd);
        assert_eq!(not_simd, not_ref, "packed_not len={len}");

        for op in [LogicOp::And, LogicOp::Or, LogicOp::Xor] {
            let mut log_ref = lhs_p.clone();
            scalar::packed_logic_scalar(op, &mut log_ref, &rhs_p);
            let mut log_simd = lhs_p.clone();
            packed_logic(op, &mut log_simd, &rhs_p);
            assert_eq!(log_simd, log_ref, "packed_logic {op:?} len={len}");
        }
        lhs_p.clear();

        // lut3
        let a_t: Vec<i8> = (0..len).map(|i| ((i * 5) % 3) as i8 - 1).collect();
        let b_t: Vec<i8> = (0..len).map(|i| ((i * 7 + 1) % 3) as i8 - 1).collect();
        let c_t: Vec<i8> = (0..len).map(|i| ((i * 11 + 2) % 3) as i8 - 1).collect();
        let mut lut_ref = a_t.clone();
        scalar::lut3_scalar(&mut lut_ref, &b_t, &c_t, &table);
        let mut lut_simd = a_t.clone();
        lut3(&mut lut_simd, &b_t, &c_t, &table);
        assert_eq!(lut_simd, lut_ref, "lut3 len={len}");

        // pack_5trits_batch & unpack_5trits_batch
        let trit_src: Vec<i8> = (0..len * 5).map(|i| ((i * 13 + 1) % 3) as i8 - 1).collect();
        let mut pack_ref = vec![0u8; len];
        let mut pack_simd = vec![0u8; len];
        scalar::pack_5trits_scalar(&trit_src, &mut pack_ref);
        pack_5trits_batch(&trit_src, &mut pack_simd);
        assert_eq!(pack_simd, pack_ref, "pack len={len}");
        let mut unpacked = vec![9i8; len * 5];
        unpack_5trits_batch(&pack_simd, &mut unpacked);
        assert_eq!(unpacked, trit_src, "unpack len={len}");

        // W27 ADD / SUB / TDOT / SUM including +-H wraparounds
        let a_w: Vec<i64> = (0..len)
            .map(|i| match i % 5 {
                0 => H,
                1 => -H,
                2 => H - (i as i64) * 97,
                3 => -H + (i as i64) * 89,
                _ => ((i as i64) * 1_000_003) - 500_000,
            })
            .collect();
        let b_w: Vec<i64> = (0..len)
            .map(|i| match i % 4 {
                0 => H,
                1 => -H,
                2 => (i as i64) * 7_919,
                _ => -(i as i64) * 6_113,
            })
            .collect();
        let weights: Vec<i8> = (0..len).map(|i| ((i * 17 + 1) % 3) as i8 - 1).collect();

        let mut add_ref = vec![0i64; len];
        let mut add_simd = vec![0i64; len];
        scalar::add_w27_scalar(&mut add_ref, &a_w, &b_w);
        add_w27(&mut add_simd, &a_w, &b_w);
        assert_eq!(add_simd, add_ref, "add_w27 len={len}");

        let mut sub_ref = vec![0i64; len];
        let mut sub_simd = vec![0i64; len];
        scalar::sub_w27_scalar(&mut sub_ref, &a_w, &b_w);
        sub_w27(&mut sub_simd, &a_w, &b_w);
        assert_eq!(sub_simd, sub_ref, "sub_w27 len={len}");

        assert_eq!(
            tdot_w27(&a_w, &weights),
            scalar::tdot_w27_scalar(&a_w, &weights),
            "tdot len={len}"
        );
        assert_eq!(sum_w27(&a_w), scalar::sum_w27_scalar(&a_w), "sum len={len}");

        let mut mul_ref = vec![0i64; len];
        let mut mul_simd = vec![0i64; len];
        scalar::mul_w27_scalar(&mut mul_ref, &a_w, &b_w);
        mul_w27(&mut mul_simd, &a_w, &b_w);
        assert_eq!(mul_simd, mul_ref, "mul_w27 len={len}");

        assert_eq!(
            dot_w27(&a_w, &b_w),
            scalar::dot_w27_scalar(&a_w, &b_w),
            "dot_w27 len={len}"
        );
    }
}

#[test]
fn mul_and_dot_w27_match_exact_i128_across_extremes_and_large_chunks() {
    let edges = [
        0i64,
        1,
        -1,
        2,
        -2,
        H,
        -H,
        H - 1,
        -H + 1,
        H / 2,
        -(H / 2),
        H / 3,
        -(H / 3),
        3_812_798_742_492,
        -3_812_798_742_492,
        2_761_445,
        -2_761_445,
        1_234_567_891,
        -987_654_321,
    ];
    let mut a = Vec::new();
    let mut b = Vec::new();
    for &x in &edges {
        for &y in &edges {
            a.push(x);
            b.push(y);
        }
    }
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    while a.len() < 2100 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let va = ((state >> 16) as i64 % M) - H;
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let vb = ((state >> 16) as i64 % M) - H;
        a.push(va);
        b.push(vb);
    }

    let mut mul_ref = vec![0i64; a.len()];
    let mut mul_simd = vec![0i64; a.len()];
    scalar::mul_w27_scalar(&mut mul_ref, &a, &b);
    mul_w27(&mut mul_simd, &a, &b);
    assert_eq!(mul_simd, mul_ref);

    assert_eq!(dot_w27(&a, &b), scalar::dot_w27_scalar(&a, &b));
}

#[test]
fn w27_aligned_5x_codec_round_trips_and_matches_byte_bounds() {
    let vals: Vec<i64> = (0..55)
        .map(|i| match i % 6 {
            0 => H,
            1 => -H,
            2 => 0,
            3 => 1,
            4 => -1,
            _ => (i as i64) * 987_654_321 - 4_000_000_000,
        })
        .collect();
    let mut packed = vec![121u8; (vals.len() / 5) * 27];
    encode_w27_aligned_5x(&vals, &mut packed);
    assert!(packed.iter().all(|&b| b < 243));
    let mut decoded = vec![0i64; vals.len()];
    decode_w27_aligned_5x(&packed, &mut decoded);
    assert_eq!(decoded, vals);
}
