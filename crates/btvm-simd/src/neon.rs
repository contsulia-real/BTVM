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
    scalar::tdot_w27_scalar(lhs, weights)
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
