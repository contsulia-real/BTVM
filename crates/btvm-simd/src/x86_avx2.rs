//! AVX2 kernels for packed base-243 logic, `LUT3`, `pack_5trits`, and balanced `W27` arithmetic.

use core::arch::x86_64::*;

use crate::{H, LogicOp, M, scalar};

/// Negates base-243 packed bytes (`242 - b`) 32 bytes at a time.
///
/// # Safety
/// Caller must guarantee CPU supports AVX2 (`is_x86_feature_detected!("avx2")`).
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn packed_not_avx2(bytes: &mut [u8]) {
    let n = bytes.len();
    let ptr = bytes.as_mut_ptr();
    let mut i = 0;
    let c242 = _mm256_set1_epi8(242u8 as i8);
    while i + 32 <= n {
        // SAFETY: `i + 32 <= n`, so reading and writing 32 unaligned bytes at `ptr.add(i)` is in-bounds.
        unsafe {
            let v = _mm256_loadu_si256(ptr.add(i) as *const __m256i);
            let out = _mm256_sub_epi8(c242, v);
            _mm256_storeu_si256(ptr.add(i) as *mut __m256i, out);
        }
        i += 32;
    }
    scalar::packed_not_scalar(&mut bytes[i..]);
}

#[inline(always)]
fn div3_epu16(x: __m256i, recip3: __m256i) -> __m256i {
    // SAFETY: pure AVX2 register arithmetic; valid when target_feature avx2 is enabled.
    unsafe { _mm256_mulhi_epu16(x, recip3) }
}

/// Evaluates packed base-243 `AND`, `OR`, or `XOR` in register without LUT cache misses,
/// processing 16 packed bytes (80 trits) per iteration.
///
/// # Safety
/// Caller must guarantee CPU supports AVX2 (`is_x86_feature_detected!("avx2")`).
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn packed_logic_avx2(op: LogicOp, dst: &mut [u8], rhs: &[u8]) {
    let n = dst.len().min(rhs.len());
    let d_ptr = dst.as_mut_ptr();
    let r_ptr = rhs.as_ptr();
    let recip3 = _mm256_set1_epi16(21_846);
    let c2 = _mm256_set1_epi16(2);
    let c3 = _mm256_set1_epi16(3);
    let p9 = _mm256_set1_epi16(9);
    let p27 = _mm256_set1_epi16(27);
    let p81 = _mm256_set1_epi16(81);
    let mut i = 0;
    while i + 16 <= n {
        // SAFETY: `i + 16 <= n`, so loading 16 bytes from `d_ptr`/`r_ptr` and storing 16 bytes to `d_ptr` is in-bounds.
        unsafe {
            let va_u8 = _mm_loadu_si128(d_ptr.add(i) as *const __m128i);
            let vb_u8 = _mm_loadu_si128(r_ptr.add(i) as *const __m128i);
            let mut a = _mm256_cvtepu8_epi16(va_u8);
            let mut b = _mm256_cvtepu8_epi16(vb_u8);

            let mut acc = _mm256_setzero_si256();
            let weights = [_mm256_set1_epi16(1), c3, p9, p27, p81];
            let mut k = 0;
            while k < 5 {
                let qa = div3_epu16(a, recip3);
                let qb = div3_epu16(b, recip3);
                let da = _mm256_sub_epi16(a, _mm256_mullo_epi16(qa, c3));
                let db = _mm256_sub_epi16(b, _mm256_mullo_epi16(qb, c3));
                a = qa;
                b = qb;

                let dc = match op {
                    LogicOp::And => _mm256_min_epi16(da, db),
                    LogicOp::Or => _mm256_max_epi16(da, db),
                    LogicOp::Xor => {
                        let s = _mm256_add_epi16(_mm256_add_epi16(da, db), c2);
                        let ge3 = _mm256_cmpgt_epi16(s, c2);
                        let s1 = _mm256_sub_epi16(s, _mm256_and_si256(ge3, c3));
                        let ge3b = _mm256_cmpgt_epi16(s1, c2);
                        _mm256_sub_epi16(s1, _mm256_and_si256(ge3b, c3))
                    }
                };
                acc = _mm256_add_epi16(acc, _mm256_mullo_epi16(dc, weights[k]));
                k += 1;
            }
            let packed16 = _mm256_packus_epi16(acc, acc);
            let ordered = _mm256_permute4x64_epi64::<0xD8>(packed16);
            _mm_storeu_si128(
                d_ptr.add(i) as *mut __m128i,
                _mm256_castsi256_si128(ordered),
            );
        }
        i += 16;
    }
    scalar::packed_logic_scalar(op, &mut dst[i..], &rhs[i..]);
}

/// Evaluates `LUT3` across 32 trits per iteration via dual `_mm256_shuffle_epi8` table lookups.
///
/// # Safety
/// Caller must guarantee CPU supports AVX2 (`is_x86_feature_detected!("avx2")`) and every
/// trit in `out`, `b`, `c` lies in `-1..=1`.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn lut3_avx2(out: &mut [i8], b: &[i8], c: &[i8], table: &[i8; 27]) {
    let n = out.len().min(b.len()).min(c.len());
    let mut lo16 = [0i8; 16];
    let mut hi16 = [0i8; 16];
    lo16.copy_from_slice(&table[..16]);
    hi16[..11].copy_from_slice(&table[16..27]);

    // SAFETY: pure register setup inside target_feature(enable = "avx2").
    let (lut_lo, lut_hi, c3, c13, c15, c16) = unsafe {
        let lo_v = _mm_loadu_si128(lo16.as_ptr() as *const __m128i);
        let hi_v = _mm_loadu_si128(hi16.as_ptr() as *const __m128i);
        (
            _mm256_broadcastsi128_si256(lo_v),
            _mm256_broadcastsi128_si256(hi_v),
            _mm256_set1_epi8(3),
            _mm256_set1_epi8(13),
            _mm256_set1_epi8(15),
            _mm256_set1_epi8(16),
        )
    };

    let out_ptr = out.as_mut_ptr();
    let b_ptr = b.as_ptr();
    let c_ptr = c.as_ptr();
    let mut i = 0;
    while i + 32 <= n {
        // SAFETY: `i + 32 <= n`, so loading/storing 32 bytes at `i` is in-bounds on all three slices.
        unsafe {
            let va = _mm256_loadu_si256(out_ptr.add(i) as *const __m256i);
            let vb = _mm256_loadu_si256(b_ptr.add(i) as *const __m256i);
            let vc = _mm256_loadu_si256(c_ptr.add(i) as *const __m256i);

            // 9*a = 8*a + a; 3*b computed in byte lanes (sum ranges 0..=26, never overflows i8).
            let a8 = _mm256_slli_epi16::<3>(va);
            // Mask off cross-byte shift bits: va is -1, 0, or 1 so low 3 bits shift cleanly per byte via add chains!
            let _ = a8;
            let a2 = _mm256_add_epi8(va, va);
            let a4 = _mm256_add_epi8(a2, a2);
            let a8b = _mm256_add_epi8(a4, a4);
            let a9 = _mm256_add_epi8(a8b, va);
            let b3 = _mm256_add_epi8(_mm256_add_epi8(vb, vb), vb);
            let idx = _mm256_add_epi8(_mm256_add_epi8(a9, b3), _mm256_add_epi8(vc, c13));

            let res_lo = _mm256_shuffle_epi8(lut_lo, idx);
            let res_hi = _mm256_shuffle_epi8(lut_hi, _mm256_sub_epi8(idx, c16));
            let mask_hi = _mm256_cmpgt_epi8(idx, c15);
            let res = _mm256_blendv_epi8(res_lo, res_hi, mask_hi);
            _mm256_storeu_si256(out_ptr.add(i) as *mut __m256i, res);
            let _ = c3;
        }
        i += 32;
    }
    scalar::lut3_scalar(&mut out[i..], &b[i..], &c[i..], table);
}

/// Packs 30 valid trits per iteration (`6` base-243 bytes) using AVX2 `_mm256_maddubs_epi16`.
///
/// # Safety
/// Caller must guarantee CPU supports AVX2 and every trit in `trits` lies in `-1..=1`.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn pack_5trits_avx2(trits: &[i8], out: &mut [u8]) {
    let groups = (trits.len() / 5).min(out.len());
    let mut g = 0;
    let t_ptr = trits.as_ptr();
    let o_ptr = out.as_mut_ptr();

    // Two 128-bit lanes each hold 3 five-trit groups ([0..5, 5..10, 10..15] and [15..20, 20..25, 25..30]).
    // Collect (d0,d1) pairs for groups 0,1,2 in each 128-bit lane, (d2,d3) pairs, and d4 bytes.
    let shuf_01 = _mm256_setr_epi8(
        0, 1, 5, 6, 10, 11, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, 0, 1, 5, 6, 10, 11, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1,
    );
    let shuf_23 = _mm256_setr_epi8(
        2, 3, 7, 8, 12, 13, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, 2, 3, 7, 8, 12, 13, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1,
    );
    let shuf_4 = _mm256_setr_epi8(
        4, -1, 9, -1, 14, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, 4, -1, 9, -1, 14, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1,
    );
    let ones = _mm256_set1_epi8(1);
    let w01 = _mm256_set1_epi16(i16::from_le_bytes([1, 3]));
    let w23 = _mm256_set1_epi16(i16::from_le_bytes([9, 27]));
    let w4 = _mm256_set1_epi16(81);

    // `hi` loads 16 bytes from `g * 5 + 15`, so require `g * 5 + 31 <= trits.len()`.
    while g + 6 <= groups && g * 5 + 31 <= trits.len() {
        // SAFETY: `g * 5 + 31 <= trits.len()` (`groups * 5 <= trits.len()` and `g + 6 <= groups`) and `g + 8 <= out.len()`.
        unsafe {
            let lo = _mm_loadu_si128(t_ptr.add(g * 5) as *const __m128i);
            let hi = _mm_loadu_si128(t_ptr.add(g * 5 + 15) as *const __m128i);
            let biased = _mm256_add_epi8(_mm256_set_m128i(hi, lo), ones);
            let p01 = _mm256_maddubs_epi16(_mm256_shuffle_epi8(biased, shuf_01), w01);
            let p23 = _mm256_maddubs_epi16(_mm256_shuffle_epi8(biased, shuf_23), w23);
            let p4 = _mm256_mullo_epi16(_mm256_shuffle_epi8(biased, shuf_4), w4);
            let sum = _mm256_add_epi16(_mm256_add_epi16(p01, p23), p4);
            let bytes = _mm256_packus_epi16(sum, sum);
            let lo32 = _mm_cvtsi128_si32(_mm256_castsi256_si128(bytes)) as u32;
            let hi32 = _mm_cvtsi128_si32(_mm256_extracti128_si256::<1>(bytes)) as u32;
            let combined =
                (u64::from(lo32) & 0x00ff_ffff) | ((u64::from(hi32) & 0x00ff_ffff) << 24);
            // Store 4 + 2 bytes directly to avoid overwriting beyond g + 6.
            core::ptr::write_unaligned(o_ptr.add(g) as *mut u32, combined as u32);
            core::ptr::write_unaligned(o_ptr.add(g + 4) as *mut u16, (combined >> 32) as u16);
        }
        g += 6;
    }
    scalar::pack_5trits_scalar(&trits[g * 5..groups * 5], &mut out[g..groups]);
}

/// Branchless balanced-ternary `ADD.27` (`4 x i64` per iteration).
///
/// # Safety
/// Caller must guarantee CPU supports AVX2 and all elements of `a`, `b` lie in `-H..=H`.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn add_w27_avx2(out: &mut [i64], a: &[i64], b: &[i64]) {
    let n = out.len().min(a.len()).min(b.len());
    let vh = _mm256_set1_epi64x(H);
    let vnh = _mm256_set1_epi64x(-H);
    let vm = _mm256_set1_epi64x(M);
    let out_ptr = out.as_mut_ptr();
    let a_ptr = a.as_ptr();
    let b_ptr = b.as_ptr();
    let mut i = 0;
    while i + 4 <= n {
        // SAFETY: `i + 4 <= n`, so loading and storing 4 `i64` elements at offset `i` is in-bounds.
        unsafe {
            let va = _mm256_loadu_si256(a_ptr.add(i) as *const __m256i);
            let vb = _mm256_loadu_si256(b_ptr.add(i) as *const __m256i);
            let s = _mm256_add_epi64(va, vb);
            let gt_h = _mm256_cmpgt_epi64(s, vh);
            let lt_nh = _mm256_cmpgt_epi64(vnh, s);
            let s1 = _mm256_sub_epi64(s, _mm256_and_si256(gt_h, vm));
            let res = _mm256_add_epi64(s1, _mm256_and_si256(lt_nh, vm));
            _mm256_storeu_si256(out_ptr.add(i) as *mut __m256i, res);
        }
        i += 4;
    }
    scalar::add_w27_scalar(&mut out[i..n], &a[i..n], &b[i..n]);
}

/// Branchless balanced-ternary `SUB.27` (`4 x i64` per iteration).
///
/// # Safety
/// Caller must guarantee CPU supports AVX2 and all elements of `a`, `b` lie in `-H..=H`.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn sub_w27_avx2(out: &mut [i64], a: &[i64], b: &[i64]) {
    let n = out.len().min(a.len()).min(b.len());
    let vh = _mm256_set1_epi64x(H);
    let vnh = _mm256_set1_epi64x(-H);
    let vm = _mm256_set1_epi64x(M);
    let out_ptr = out.as_mut_ptr();
    let a_ptr = a.as_ptr();
    let b_ptr = b.as_ptr();
    let mut i = 0;
    while i + 4 <= n {
        // SAFETY: `i + 4 <= n`, so loading and storing 4 `i64` elements at offset `i` is in-bounds.
        unsafe {
            let va = _mm256_loadu_si256(a_ptr.add(i) as *const __m256i);
            let vb = _mm256_loadu_si256(b_ptr.add(i) as *const __m256i);
            let d = _mm256_sub_epi64(va, vb);
            let gt_h = _mm256_cmpgt_epi64(d, vh);
            let lt_nh = _mm256_cmpgt_epi64(vnh, d);
            let d1 = _mm256_sub_epi64(d, _mm256_and_si256(gt_h, vm));
            let res = _mm256_add_epi64(d1, _mm256_and_si256(lt_nh, vm));
            _mm256_storeu_si256(out_ptr.add(i) as *mut __m256i, res);
        }
        i += 4;
    }
    scalar::sub_w27_scalar(&mut out[i..n], &a[i..n], &b[i..n]);
}

/// Branchless ternary dot product (`TDOT.27`) across `4 x i64` elements per iteration.
///
/// # Safety
/// Caller must guarantee CPU supports AVX2 and all `weights` lie in `-1..=1`.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn tdot_w27_avx2(lhs: &[i64], weights: &[i8]) -> i128 {
    let n = lhs.len().min(weights.len());
    let mut total = 0i128;
    let zero = _mm256_setzero_si256();
    let mut offset = 0;
    while offset < n {
        let end = (offset + 1024).min(n);
        let mut acc = _mm256_setzero_si256();
        let mut i = offset;
        let l_ptr = lhs.as_ptr();
        let w_ptr = weights.as_ptr();
        while i + 4 <= end {
            // SAFETY: `i + 4 <= end <= n`, so loading 4 `i64` and 4 `i8` is in-bounds.
            unsafe {
                let lv = _mm256_loadu_si256(l_ptr.add(i) as *const __m256i);
                let w32 = _mm_cvtsi32_si128(core::ptr::read_unaligned(w_ptr.add(i) as *const i32));
                let w64 = _mm256_cvtepi8_epi64(w32);
                let pos_mask = _mm256_cmpgt_epi64(w64, zero);
                let neg_mask = _mm256_cmpgt_epi64(zero, w64);
                acc = _mm256_add_epi64(acc, _mm256_and_si256(lv, pos_mask));
                acc = _mm256_sub_epi64(acc, _mm256_and_si256(lv, neg_mask));
            }
            i += 4;
        }
        let mut lanes = [0i64; 4];
        // SAFETY: `lanes` has room for 4 `i64` (32 bytes).
        unsafe {
            _mm256_storeu_si256(lanes.as_mut_ptr() as *mut __m256i, acc);
        }
        let mut chunk_sum = lanes[0] + lanes[1] + lanes[2] + lanes[3];
        while i < end {
            chunk_sum += lhs[i] * i64::from(weights[i]);
            i += 1;
        }
        total += i128::from(chunk_sum);
        offset = end;
    }
    total
}

/// Dual-accumulator `SUM.27` reduction (`8 x i64` per iteration).
///
/// # Safety
/// Caller must guarantee CPU supports AVX2.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn sum_w27_avx2(lhs: &[i64]) -> i128 {
    let n = lhs.len();
    let mut total = 0i128;
    let l_ptr = lhs.as_ptr();
    let mut offset = 0;
    while offset < n {
        let end = (offset + 1024).min(n);
        let mut acc0 = _mm256_setzero_si256();
        let mut acc1 = _mm256_setzero_si256();
        let mut i = offset;
        while i + 8 <= end {
            // SAFETY: `i + 8 <= end <= n`.
            unsafe {
                let v0 = _mm256_loadu_si256(l_ptr.add(i) as *const __m256i);
                let v1 = _mm256_loadu_si256(l_ptr.add(i + 4) as *const __m256i);
                acc0 = _mm256_add_epi64(acc0, v0);
                acc1 = _mm256_add_epi64(acc1, v1);
            }
            i += 8;
        }
        let combined = _mm256_add_epi64(acc0, acc1);
        let mut lanes = [0i64; 4];
        // SAFETY: `lanes` holds 32 bytes.
        unsafe {
            _mm256_storeu_si256(lanes.as_mut_ptr() as *mut __m256i, combined);
        }
        let mut chunk_sum = lanes[0] + lanes[1] + lanes[2] + lanes[3];
        while i < end {
            chunk_sum += lhs[i];
            i += 1;
        }
        total += i128::from(chunk_sum);
        offset = end;
    }
    total
}

#[inline(always)]
unsafe fn mul_lo64_avx2(x: __m256i, y: __m256i) -> __m256i {
    // SAFETY: pure AVX2 register arithmetic inside `target_feature(enable = "avx2")`.
    unsafe {
        let p0 = _mm256_mul_epu32(x, y);
        let p1 = _mm256_mul_epu32(x, _mm256_srli_epi64::<32>(y));
        let p2 = _mm256_mul_epu32(_mm256_srli_epi64::<32>(x), y);
        let hi = _mm256_slli_epi64::<32>(_mm256_add_epi64(p1, p2));
        _mm256_add_epi64(p0, hi)
    }
}

/// Branchless balanced-ternary `MUL.27` (`4 x i64` per iteration, zero divisions).
///
/// # Safety
/// Caller must guarantee CPU supports AVX2 and all elements of `a`, `b` lie in `-H..=H`.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn mul_w27_avx2(out: &mut [i64], a: &[i64], b: &[i64]) {
    const BIAS_BITS: i64 = 0x4338_0000_0000_0000_u64 as i64;
    const BIAS_F64: f64 = f64::from_bits(0x4338_0000_0000_0000);
    let n = out.len().min(a.len()).min(b.len());
    let vbias_i = _mm256_set1_epi64x(BIAS_BITS);
    let vbias_f = _mm256_set1_pd(BIAS_F64);
    let vinv_m = _mm256_set1_pd(1.0_f64 / (M as f64));
    let vh = _mm256_set1_epi64x(H);
    let vnh = _mm256_set1_epi64x(-H);
    let vm = _mm256_set1_epi64x(M);

    let out_ptr = out.as_mut_ptr();
    let a_ptr = a.as_ptr();
    let b_ptr = b.as_ptr();
    let mut i = 0;
    while i + 4 <= n {
        // SAFETY: `i + 4 <= n`, so loading and storing 4 `i64` elements at offset `i` is in-bounds.
        unsafe {
            let va = _mm256_loadu_si256(a_ptr.add(i) as *const __m256i);
            let vb = _mm256_loadu_si256(b_ptr.add(i) as *const __m256i);

            let fa = _mm256_sub_pd(_mm256_castsi256_pd(_mm256_add_epi64(va, vbias_i)), vbias_f);
            let fb = _mm256_sub_pd(_mm256_castsi256_pd(_mm256_add_epi64(vb, vbias_i)), vbias_f);
            let qf = _mm256_mul_pd(_mm256_mul_pd(fa, fb), vinv_m);
            let q = _mm256_sub_epi64(_mm256_castpd_si256(_mm256_add_pd(qf, vbias_f)), vbias_i);

            let ab_lo = mul_lo64_avx2(va, vb);
            let qm_lo = mul_lo64_avx2(q, vm);
            let rem = _mm256_sub_epi64(ab_lo, qm_lo);

            let gt_h = _mm256_cmpgt_epi64(rem, vh);
            let lt_nh = _mm256_cmpgt_epi64(vnh, rem);
            let r1 = _mm256_sub_epi64(rem, _mm256_and_si256(gt_h, vm));
            let res = _mm256_add_epi64(r1, _mm256_and_si256(lt_nh, vm));
            _mm256_storeu_si256(out_ptr.add(i) as *mut __m256i, res);
        }
        i += 4;
    }
    scalar::mul_w27_scalar(&mut out[i..n], &a[i..n], &b[i..n]);
}

/// Exact `DOT.27` reduction (`4 x i64` per iteration) using 3-limb 32-bit partial products.
///
/// # Safety
/// Caller must guarantee CPU supports AVX2 and all elements of `lhs`, `rhs` lie in `-H..=H`.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn dot_w27_avx2(lhs: &[i64], rhs: &[i64]) -> i128 {
    let n = lhs.len().min(rhs.len());
    let mut total = 0i128;
    let zero = _mm256_setzero_si256();
    let mask32 = _mm256_set1_epi64x(0xFFFF_FFFF);
    let l_ptr = lhs.as_ptr();
    let r_ptr = rhs.as_ptr();

    let mut offset = 0;
    while offset < n {
        let end = (offset + 1024).min(n);
        let mut acc0 = _mm256_setzero_si256();
        let mut acc1 = _mm256_setzero_si256();
        let mut acc2 = _mm256_setzero_si256();
        let mut i = offset;
        while i + 4 <= end {
            // SAFETY: `i + 4 <= end <= n`, so loading 4 `i64` from each slice is in-bounds.
            unsafe {
                let va = _mm256_loadu_si256(l_ptr.add(i) as *const __m256i);
                let vb = _mm256_loadu_si256(r_ptr.add(i) as *const __m256i);

                let sign_neg = _mm256_cmpgt_epi64(zero, _mm256_xor_si256(va, vb));
                let neg_a = _mm256_cmpgt_epi64(zero, va);
                let neg_b = _mm256_cmpgt_epi64(zero, vb);
                let ua = _mm256_sub_epi64(_mm256_xor_si256(va, neg_a), neg_a);
                let ub = _mm256_sub_epi64(_mm256_xor_si256(vb, neg_b), neg_b);

                let ua_hi = _mm256_srli_epi64::<32>(ua);
                let ub_hi = _mm256_srli_epi64::<32>(ub);

                let m00 = _mm256_mul_epu32(ua, ub);
                let m01 = _mm256_mul_epu32(ua, ub_hi);
                let m10 = _mm256_mul_epu32(ua_hi, ub);
                let m11 = _mm256_mul_epu32(ua_hi, ub_hi);

                let b0 = _mm256_and_si256(m00, mask32);
                let b1 = _mm256_add_epi64(_mm256_add_epi64(_mm256_srli_epi64::<32>(m00), m01), m10);
                let b2 = m11;

                let s0 = _mm256_sub_epi64(_mm256_xor_si256(b0, sign_neg), sign_neg);
                let s1 = _mm256_sub_epi64(_mm256_xor_si256(b1, sign_neg), sign_neg);
                let s2 = _mm256_sub_epi64(_mm256_xor_si256(b2, sign_neg), sign_neg);

                acc0 = _mm256_add_epi64(acc0, s0);
                acc1 = _mm256_add_epi64(acc1, s1);
                acc2 = _mm256_add_epi64(acc2, s2);
            }
            i += 4;
        }
        let mut l0 = [0i64; 4];
        let mut l1 = [0i64; 4];
        let mut l2 = [0i64; 4];
        // SAFETY: `l0`, `l1`, `l2` each hold 32 bytes.
        unsafe {
            _mm256_storeu_si256(l0.as_mut_ptr() as *mut __m256i, acc0);
            _mm256_storeu_si256(l1.as_mut_ptr() as *mut __m256i, acc1);
            _mm256_storeu_si256(l2.as_mut_ptr() as *mut __m256i, acc2);
        }
        let sum0 = i128::from(l0[0] + l0[1] + l0[2] + l0[3]);
        let sum1 = i128::from(l1[0] + l1[1] + l1[2] + l1[3]);
        let sum2 = i128::from(l2[0] + l2[1] + l2[2] + l2[3]);
        let mut chunk_total = sum0 + (sum1 << 32) + (sum2 << 64);
        while i < end {
            chunk_total += i128::from(lhs[i]) * i128::from(rhs[i]);
            i += 1;
        }
        total += chunk_total;
        offset = end;
    }
    total
}
