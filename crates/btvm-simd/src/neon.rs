//! NEON kernels for aarch64 targets.

use core::arch::aarch64::*;

use crate::{H, M, scalar};

/// Negates packed base-243 bytes (`242 - b`) 16 bytes per iteration on aarch64 NEON.
///
/// # Safety
/// Caller must run on aarch64 with NEON available (standard on aarch64).
#[target_feature(enable = "neon")]
pub(crate) unsafe fn packed_not_neon(bytes: &mut [u8]) {
    let n = bytes.len();
    let ptr = bytes.as_mut_ptr();
    let mut i = 0;
    let c242 = vdupq_n_u8(242);
    while i + 16 <= n {
        // SAFETY: `i + 16 <= n`.
        unsafe {
            let v = vld1q_u8(ptr.add(i));
            vst1q_u8(ptr.add(i), vsubq_u8(c242, v));
        }
        i += 16;
    }
    scalar::packed_not_scalar(&mut bytes[i..]);
}

/// Evaluates `LUT3` across 16 trits per iteration using NEON `vqtbl1q_s8`.
///
/// # Safety
/// Caller must run on aarch64 with NEON available and valid `-1..=1` trits.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn lut3_neon(out: &mut [i8], b: &[i8], c: &[i8], table: &[i8; 27]) {
    let n = out.len().min(b.len()).min(c.len());
    let mut lo16 = [0i8; 16];
    let mut hi16 = [0i8; 16];
    lo16.copy_from_slice(&table[..16]);
    hi16[..11].copy_from_slice(&table[16..27]);
    // SAFETY: `lo16` and `hi16` are 16 bytes each.
    let (lut_lo, lut_hi) = unsafe { (vld1q_s8(lo16.as_ptr()), vld1q_s8(hi16.as_ptr())) };
    let c3 = vdupq_n_s8(3);
    let c9 = vdupq_n_s8(9);
    let c13 = vdupq_n_s8(13);
    let c16 = vdupq_n_s8(16);
    let out_ptr = out.as_mut_ptr();
    let b_ptr = b.as_ptr();
    let c_ptr = c.as_ptr();
    let mut i = 0;
    while i + 16 <= n {
        // SAFETY: `i + 16 <= n`.
        unsafe {
            let va = vld1q_s8(out_ptr.add(i));
            let vb = vld1q_s8(b_ptr.add(i));
            let vc = vld1q_s8(c_ptr.add(i));
            let idx = vaddq_s8(
                vaddq_s8(vmulq_s8(va, c9), vmulq_s8(vb, c3)),
                vaddq_s8(vc, c13),
            );
            let idx_u = vreinterpretq_u8_s8(idx);
            let lo = vqtbl1q_s8(lut_lo, idx_u);
            let hi = vqtbl1q_s8(lut_hi, vsubq_u8(idx_u, vreinterpretq_u8_s8(c16)));
            let mask_hi = vcgeq_s8(idx, c16);
            let res = vbslq_s8(mask_hi, hi, lo);
            vst1q_s8(out_ptr.add(i), res);
        }
        i += 16;
    }
    scalar::lut3_scalar(&mut out[i..], &b[i..], &c[i..], table);
}

/// Branchless balanced-ternary `ADD.27` (`2 x i64` per iteration).
///
/// # Safety
/// Caller must run on aarch64 with NEON available.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn add_w27_neon(out: &mut [i64], a: &[i64], b: &[i64]) {
    let n = out.len().min(a.len()).min(b.len());
    let vh = vdupq_n_s64(H);
    let vnh = vdupq_n_s64(-H);
    let vm = vdupq_n_s64(M);
    let out_ptr = out.as_mut_ptr();
    let a_ptr = a.as_ptr();
    let b_ptr = b.as_ptr();
    let mut i = 0;
    while i + 2 <= n {
        // SAFETY: `i + 2 <= n`.
        unsafe {
            let va = vld1q_s64(a_ptr.add(i));
            let vb = vld1q_s64(b_ptr.add(i));
            let s = vaddq_s64(va, vb);
            let gt_h = vcgtq_s64(s, vh);
            let lt_nh = vcltq_s64(s, vnh);
            let s1 = vsubq_s64(
                s,
                vreinterpretq_s64_u64(vandq_u64(gt_h, vreinterpretq_u64_s64(vm))),
            );
            let res = vaddq_s64(
                s1,
                vreinterpretq_s64_u64(vandq_u64(lt_nh, vreinterpretq_u64_s64(vm))),
            );
            vst1q_s64(out_ptr.add(i), res);
        }
        i += 2;
    }
    scalar::add_w27_scalar(&mut out[i..n], &a[i..n], &b[i..n]);
}

/// Branchless balanced-ternary `SUB.27` (`2 x i64` per iteration).
///
/// # Safety
/// Caller must run on aarch64 with NEON available.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn sub_w27_neon(out: &mut [i64], a: &[i64], b: &[i64]) {
    let n = out.len().min(a.len()).min(b.len());
    let vh = vdupq_n_s64(H);
    let vnh = vdupq_n_s64(-H);
    let vm = vdupq_n_s64(M);
    let out_ptr = out.as_mut_ptr();
    let a_ptr = a.as_ptr();
    let b_ptr = b.as_ptr();
    let mut i = 0;
    while i + 2 <= n {
        // SAFETY: `i + 2 <= n`.
        unsafe {
            let va = vld1q_s64(a_ptr.add(i));
            let vb = vld1q_s64(b_ptr.add(i));
            let d = vsubq_s64(va, vb);
            let gt_h = vcgtq_s64(d, vh);
            let lt_nh = vcltq_s64(d, vnh);
            let d1 = vsubq_s64(
                d,
                vreinterpretq_s64_u64(vandq_u64(gt_h, vreinterpretq_u64_s64(vm))),
            );
            let res = vaddq_s64(
                d1,
                vreinterpretq_s64_u64(vandq_u64(lt_nh, vreinterpretq_u64_s64(vm))),
            );
            vst1q_s64(out_ptr.add(i), res);
        }
        i += 2;
    }
    scalar::sub_w27_scalar(&mut out[i..n], &a[i..n], &b[i..n]);
}

/// `TDOT.27` on NEON (`2 x i64` per iteration).
///
/// # Safety
/// Caller must run on aarch64 with NEON available.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn tdot_w27_neon(lhs: &[i64], weights: &[i8]) -> i128 {
    let n = lhs.len().min(weights.len());
    let mut total = 0i128;
    let l_ptr = lhs.as_ptr();
    let mut offset = 0;
    while offset < n {
        let end = (offset + 1024).min(n);
        let mut acc = vdupq_n_s64(0);
        let mut i = offset;
        while i + 2 <= end {
            // SAFETY: `i + 2 <= end <= n`.
            unsafe {
                let lv = vld1q_s64(l_ptr.add(i));
                let w_pair = [i64::from(weights[i]), i64::from(weights[i + 1])];
                let wv = vld1q_s64(w_pair.as_ptr());
                let pos = vreinterpretq_s64_u64(vcgtq_s64(wv, vdupq_n_s64(0)));
                let neg = vreinterpretq_s64_u64(vcltq_s64(wv, vdupq_n_s64(0)));
                acc = vaddq_s64(acc, vandq_s64(lv, pos));
                acc = vsubq_s64(acc, vandq_s64(lv, neg));
            }
            i += 2;
        }
        let mut chunk_sum = vaddvq_s64(acc);
        while i < end {
            chunk_sum += lhs[i] * i64::from(weights[i]);
            i += 1;
        }
        total += i128::from(chunk_sum);
        offset = end;
    }
    total
}

#[inline(always)]
unsafe fn mul_lo64_neon(x: int64x2_t, y: int64x2_t) -> int64x2_t {
    // SAFETY: pure NEON register arithmetic inside `target_feature(enable = "neon")`.
    unsafe {
        let ux = vreinterpretq_u64_s64(x);
        let uy = vreinterpretq_u64_s64(y);
        let x_lo = vmovn_u64(ux);
        let y_lo = vmovn_u64(uy);
        let x_hi = vmovn_u64(vshrq_n_u64::<32>(ux));
        let y_hi = vmovn_u64(vshrq_n_u64::<32>(uy));
        let p0 = vmull_u32(x_lo, y_lo);
        let p1 = vmull_u32(x_lo, y_hi);
        let p2 = vmull_u32(x_hi, y_lo);
        let hi = vshlq_n_u64::<32>(vaddq_u64(p1, p2));
        vreinterpretq_s64_u64(vaddq_u64(p0, hi))
    }
}

/// Branchless balanced-ternary `MUL.27` on NEON (`2 x i64` per iteration).
///
/// # Safety
/// Caller must run on aarch64 with NEON available and all elements in `-H..=H`.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn mul_w27_neon(out: &mut [i64], a: &[i64], b: &[i64]) {
    let n = out.len().min(a.len()).min(b.len());
    let vinv_m = vdupq_n_f64(1.0_f64 / (M as f64));
    let vh = vdupq_n_s64(H);
    let vnh = vdupq_n_s64(-H);
    let vm = vdupq_n_s64(M);
    let out_ptr = out.as_mut_ptr();
    let a_ptr = a.as_ptr();
    let b_ptr = b.as_ptr();
    let mut i = 0;
    while i + 2 <= n {
        // SAFETY: `i + 2 <= n`.
        unsafe {
            let va = vld1q_s64(a_ptr.add(i));
            let vb = vld1q_s64(b_ptr.add(i));
            let fa = vcvtq_f64_s64(va);
            let fb = vcvtq_f64_s64(vb);
            let qf = vmulq_f64(vmulq_f64(fa, fb), vinv_m);
            let q = vcvtq_s64_f64(vrndnq_f64(qf));
            let rem = vsubq_s64(mul_lo64_neon(va, vb), mul_lo64_neon(q, vm));
            let gt_h = vcgtq_s64(rem, vh);
            let lt_nh = vcltq_s64(rem, vnh);
            let r1 = vsubq_s64(
                rem,
                vreinterpretq_s64_u64(vandq_u64(gt_h, vreinterpretq_u64_s64(vm))),
            );
            let res = vaddq_s64(
                r1,
                vreinterpretq_s64_u64(vandq_u64(lt_nh, vreinterpretq_u64_s64(vm))),
            );
            vst1q_s64(out_ptr.add(i), res);
        }
        i += 2;
    }
    scalar::mul_w27_scalar(&mut out[i..n], &a[i..n], &b[i..n]);
}

/// Exact `DOT.27` reduction on NEON (`2 x i64` per iteration).
///
/// # Safety
/// Caller must run on aarch64 with NEON available and all elements in `-H..=H`.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn dot_w27_neon(lhs: &[i64], rhs: &[i64]) -> i128 {
    let n = lhs.len().min(rhs.len());
    let mut total = 0i128;
    let mask32 = vdupq_n_u64(0xFFFF_FFFF);
    let l_ptr = lhs.as_ptr();
    let r_ptr = rhs.as_ptr();
    let mut offset = 0;
    while offset < n {
        let end = (offset + 1024).min(n);
        let mut acc0 = vdupq_n_s64(0);
        let mut acc1 = vdupq_n_s64(0);
        let mut acc2 = vdupq_n_s64(0);
        let mut i = offset;
        while i + 2 <= end {
            // SAFETY: `i + 2 <= end <= n`.
            unsafe {
                let va = vld1q_s64(l_ptr.add(i));
                let vb = vld1q_s64(r_ptr.add(i));
                let sign_neg = vreinterpretq_s64_u64(vcltq_s64(veorq_s64(va, vb), vdupq_n_s64(0)));
                let ua = vreinterpretq_u64_s64(vabsq_s64(va));
                let ub = vreinterpretq_u64_s64(vabsq_s64(vb));
                let ua_lo = vmovn_u64(ua);
                let ub_lo = vmovn_u64(ub);
                let ua_hi = vmovn_u64(vshrq_n_u64::<32>(ua));
                let ub_hi = vmovn_u64(vshrq_n_u64::<32>(ub));

                let m00 = vmull_u32(ua_lo, ub_lo);
                let m01 = vmull_u32(ua_lo, ub_hi);
                let m10 = vmull_u32(ua_hi, ub_lo);
                let m11 = vmull_u32(ua_hi, ub_hi);

                let b0 = vreinterpretq_s64_u64(vandq_u64(m00, mask32));
                let b1 =
                    vreinterpretq_s64_u64(vaddq_u64(vaddq_u64(vshrq_n_u64::<32>(m00), m01), m10));
                let b2 = vreinterpretq_s64_u64(m11);

                let s0 = vsubq_s64(veorq_s64(b0, sign_neg), sign_neg);
                let s1 = vsubq_s64(veorq_s64(b1, sign_neg), sign_neg);
                let s2 = vsubq_s64(veorq_s64(b2, sign_neg), sign_neg);

                acc0 = vaddq_s64(acc0, s0);
                acc1 = vaddq_s64(acc1, s1);
                acc2 = vaddq_s64(acc2, s2);
            }
            i += 2;
        }
        let mut chunk_total = i128::from(vaddvq_s64(acc0))
            + (i128::from(vaddvq_s64(acc1)) << 32)
            + (i128::from(vaddvq_s64(acc2)) << 64);
        while i < end {
            chunk_total += i128::from(lhs[i]) * i128::from(rhs[i]);
            i += 1;
        }
        total += chunk_total;
        offset = end;
    }
    total
}

/// `SUM.27` on NEON (`2 x i64` per iteration).
///
/// # Safety
/// Caller must run on aarch64 with NEON available.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn sum_w27_neon(lhs: &[i64]) -> i128 {
    let n = lhs.len();
    let mut total = 0i128;
    let l_ptr = lhs.as_ptr();
    let mut offset = 0;
    while offset < n {
        let end = (offset + 1024).min(n);
        let mut acc = vdupq_n_s64(0);
        let mut i = offset;
        while i + 2 <= end {
            // SAFETY: `i + 2 <= end <= n`.
            unsafe {
                acc = vaddq_s64(acc, vld1q_s64(l_ptr.add(i)));
            }
            i += 2;
        }
        let mut chunk_sum = vaddvq_s64(acc);
        while i < end {
            chunk_sum += lhs[i];
            i += 1;
        }
        total += i128::from(chunk_sum);
        offset = end;
    }
    total
}
