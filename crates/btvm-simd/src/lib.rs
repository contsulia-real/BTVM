//! Isolated SIMD acceleration kernels exposing 100% Safe Rust APIs to `btvm`.

#[cfg(target_arch = "aarch64")]
mod neon;
#[cfg(test)]
mod tests;
pub mod w27_codec;
#[cfg(target_arch = "x86_64")]
mod x86_avx2;

pub use w27_codec::{decode_w27_aligned_5x, encode_w27_aligned_5x};

const M: i64 = 7_625_597_484_987;
const H: i64 = (M - 1) / 2;

/// Packed 5-trit logic operation kind.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LogicOp {
    And,
    Or,
    Xor,
}

/// Unpacked base-243 lookup table identical in layout to `btvm::core::UNPACK_5TRITS`.
pub(crate) const UNPACK_5TRITS: [[i8; 5]; 243] = {
    let mut table = [[0; 5]; 243];
    let mut byte = 0;
    while byte < 243 {
        let mut value = byte;
        let mut digit = 0;
        while digit < 5 {
            table[byte][digit] = (value % 3) as i8 - 1;
            value /= 3;
            digit += 1;
        }
        byte += 1;
    }
    table
};

pub(crate) mod scalar {
    use super::{H, LogicOp, M, UNPACK_5TRITS};

    pub(crate) fn packed_not_scalar(bytes: &mut [u8]) {
        for x in bytes {
            *x = 242 - *x;
        }
    }

    pub(crate) fn packed_logic_scalar(op: LogicOp, dst: &mut [u8], rhs: &[u8]) {
        for (d, &r) in dst.iter_mut().zip(rhs) {
            let mut ta = UNPACK_5TRITS[*d as usize];
            let tb = UNPACK_5TRITS[r as usize];
            for k in 0..5 {
                ta[k] = match op {
                    LogicOp::And => ta[k].min(tb[k]),
                    LogicOp::Or => ta[k].max(tb[k]),
                    LogicOp::Xor => {
                        let s = ta[k] + tb[k];
                        if s > 1 {
                            s - 3
                        } else if s < -1 {
                            s + 3
                        } else {
                            s
                        }
                    }
                };
            }
            let [a, b, c, e, f] = ta.map(|t| (t + 1) as u8);
            *d = a + 3 * b + 9 * c + 27 * e + 81 * f;
        }
    }

    pub(crate) fn lut3_scalar(out: &mut [i8], b: &[i8], c: &[i8], table: &[i8; 27]) {
        let mut padded = [0i8; 32];
        padded[..27].copy_from_slice(table);
        for ((dst, &vb), &vc) in out.iter_mut().zip(b).zip(c) {
            let idx =
                ((9 * i16::from(*dst) + 3 * i16::from(vb) + i16::from(vc) + 13) as usize) & 31;
            *dst = padded[idx];
        }
    }

    pub(crate) fn add_w27_scalar(out: &mut [i64], a: &[i64], b: &[i64]) {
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

    pub(crate) fn sub_w27_scalar(out: &mut [i64], a: &[i64], b: &[i64]) {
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

    pub(crate) fn tdot_w27_scalar(lhs: &[i64], weights: &[i8]) -> i128 {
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

    pub(crate) fn sum_w27_scalar(lhs: &[i64]) -> i128 {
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

    pub(crate) fn mul_w27_scalar(out: &mut [i64], a: &[i64], b: &[i64]) {
        for ((dst, &va), &vb) in out.iter_mut().zip(a).zip(b) {
            let prod = i128::from(va) * i128::from(vb);
            let mut rem = (prod % i128::from(M)) as i64;
            if rem > H {
                rem -= M;
            } else if rem < -H {
                rem += M;
            }
            *dst = rem;
        }
    }

    pub(crate) fn dot_w27_scalar(lhs: &[i64], rhs: &[i64]) -> i128 {
        const CHUNK: usize = 1024;
        let mut total = 0i128;
        for (lc, rc) in lhs.chunks(CHUNK).zip(rhs.chunks(CHUNK)) {
            let mut partial = 0i128;
            for (&a, &b) in lc.iter().zip(rc) {
                partial += i128::from(a) * i128::from(b);
            }
            total += partial;
        }
        total
    }

    pub(crate) fn unpack_5trits_scalar(packed: &[u8], out: &mut [i8]) {
        let (chunks, _) = out.as_chunks_mut::<5>();
        for (&byte, chunk) in packed.iter().zip(chunks) {
            chunk.copy_from_slice(&UNPACK_5TRITS[byte as usize]);
        }
    }

    pub(crate) fn pack_5trits_scalar(trits: &[i8], out: &mut [u8]) {
        let (chunks, _) = trits.as_chunks::<5>();
        for (chunk, dst) in chunks.iter().zip(out.iter_mut()) {
            let [a, b, c, d, e] =
                [chunk[0], chunk[1], chunk[2], chunk[3], chunk[4]].map(|t| (t + 1) as u8);
            *dst = a + 3 * b + 9 * c + 27 * d + 81 * e;
        }
    }
}

/// Returns the highest SIMD instruction set active on this CPU.
pub fn detected_isa() -> &'static str {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            return "avx2";
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if std::arch::is_aarch64_feature_detected!("neon") {
            return "neon";
        }
    }
    "scalar"
}

/// Returns `true` when hardware SIMD kernels are supported on this CPU.
pub fn is_accelerated() -> bool {
    detected_isa() != "scalar"
}

pub fn packed_not(bytes: &mut [u8]) {
    #[cfg(target_arch = "x86_64")]
    if bytes.len() >= 32 && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: `is_x86_feature_detected!("avx2")` just succeeded.
        unsafe { x86_avx2::packed_not_avx2(bytes) };
        return;
    }
    #[cfg(target_arch = "aarch64")]
    if bytes.len() >= 16 && std::arch::is_aarch64_feature_detected!("neon") {
        // SAFETY: `is_aarch64_feature_detected!("neon")` just succeeded.
        unsafe { neon::packed_not_neon(bytes) };
        return;
    }
    scalar::packed_not_scalar(bytes);
}

pub fn packed_logic(op: LogicOp, dst: &mut [u8], rhs: &[u8]) {
    #[cfg(target_arch = "x86_64")]
    if dst.len().min(rhs.len()) >= 16 && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: `is_x86_feature_detected!("avx2")` just succeeded.
        unsafe { x86_avx2::packed_logic_avx2(op, dst, rhs) };
        return;
    }
    scalar::packed_logic_scalar(op, dst, rhs);
}

pub fn lut3(out: &mut [i8], b: &[i8], c: &[i8], table: &[i8; 27]) {
    #[cfg(target_arch = "x86_64")]
    if out.len().min(b.len()).min(c.len()) >= 32 && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: `is_x86_feature_detected!("avx2")` just succeeded.
        unsafe { x86_avx2::lut3_avx2(out, b, c, table) };
        return;
    }
    #[cfg(target_arch = "aarch64")]
    if out.len().min(b.len()).min(c.len()) >= 16 && std::arch::is_aarch64_feature_detected!("neon")
    {
        // SAFETY: `is_aarch64_feature_detected!("neon")` just succeeded.
        unsafe { neon::lut3_neon(out, b, c, table) };
        return;
    }
    scalar::lut3_scalar(out, b, c, table);
}

pub fn add_w27(out: &mut [i64], a: &[i64], b: &[i64]) {
    #[cfg(target_arch = "x86_64")]
    if out.len().min(a.len()).min(b.len()) >= 4 && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: `is_x86_feature_detected!("avx2")` just succeeded.
        unsafe { x86_avx2::add_w27_avx2(out, a, b) };
        return;
    }
    #[cfg(target_arch = "aarch64")]
    if out.len().min(a.len()).min(b.len()) >= 2 && std::arch::is_aarch64_feature_detected!("neon") {
        // SAFETY: `is_aarch64_feature_detected!("neon")` just succeeded.
        unsafe { neon::add_w27_neon(out, a, b) };
        return;
    }
    scalar::add_w27_scalar(out, a, b);
}

pub fn sub_w27(out: &mut [i64], a: &[i64], b: &[i64]) {
    #[cfg(target_arch = "x86_64")]
    if out.len().min(a.len()).min(b.len()) >= 4 && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: `is_x86_feature_detected!("avx2")` just succeeded.
        unsafe { x86_avx2::sub_w27_avx2(out, a, b) };
        return;
    }
    #[cfg(target_arch = "aarch64")]
    if out.len().min(a.len()).min(b.len()) >= 2 && std::arch::is_aarch64_feature_detected!("neon") {
        // SAFETY: `is_aarch64_feature_detected!("neon")` just succeeded.
        unsafe { neon::sub_w27_neon(out, a, b) };
        return;
    }
    scalar::sub_w27_scalar(out, a, b);
}

pub fn tdot_w27(lhs: &[i64], weights: &[i8]) -> i128 {
    #[cfg(target_arch = "x86_64")]
    if lhs.len().min(weights.len()) >= 4 && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: `is_x86_feature_detected!("avx2")` just succeeded.
        return unsafe { x86_avx2::tdot_w27_avx2(lhs, weights) };
    }
    #[cfg(target_arch = "aarch64")]
    if lhs.len().min(weights.len()) >= 2 && std::arch::is_aarch64_feature_detected!("neon") {
        // SAFETY: `is_aarch64_feature_detected!("neon")` just succeeded.
        return unsafe { neon::tdot_w27_neon(lhs, weights) };
    }
    scalar::tdot_w27_scalar(lhs, weights)
}

pub fn sum_w27(lhs: &[i64]) -> i128 {
    #[cfg(target_arch = "x86_64")]
    if lhs.len() >= 8 && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: `is_x86_feature_detected!("avx2")` just succeeded.
        return unsafe { x86_avx2::sum_w27_avx2(lhs) };
    }
    #[cfg(target_arch = "aarch64")]
    if lhs.len() >= 2 && std::arch::is_aarch64_feature_detected!("neon") {
        // SAFETY: `is_aarch64_feature_detected!("neon")` just succeeded.
        return unsafe { neon::sum_w27_neon(lhs) };
    }
    scalar::sum_w27_scalar(lhs)
}

pub fn mul_w27(out: &mut [i64], a: &[i64], b: &[i64]) {
    #[cfg(target_arch = "x86_64")]
    if out.len().min(a.len()).min(b.len()) >= 4 && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: `is_x86_feature_detected!("avx2")` just succeeded.
        unsafe { x86_avx2::mul_w27_avx2(out, a, b) };
        return;
    }
    #[cfg(target_arch = "aarch64")]
    if out.len().min(a.len()).min(b.len()) >= 2 && std::arch::is_aarch64_feature_detected!("neon") {
        // SAFETY: `is_aarch64_feature_detected!("neon")` just succeeded.
        unsafe { neon::mul_w27_neon(out, a, b) };
        return;
    }
    scalar::mul_w27_scalar(out, a, b);
}

pub fn dot_w27(lhs: &[i64], rhs: &[i64]) -> i128 {
    #[cfg(target_arch = "x86_64")]
    if lhs.len().min(rhs.len()) >= 4 && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: `is_x86_feature_detected!("avx2")` just succeeded.
        return unsafe { x86_avx2::dot_w27_avx2(lhs, rhs) };
    }
    #[cfg(target_arch = "aarch64")]
    if lhs.len().min(rhs.len()) >= 2 && std::arch::is_aarch64_feature_detected!("neon") {
        // SAFETY: `is_aarch64_feature_detected!("neon")` just succeeded.
        return unsafe { neon::dot_w27_neon(lhs, rhs) };
    }
    scalar::dot_w27_scalar(lhs, rhs)
}

pub fn unpack_5trits_batch(packed: &[u8], out: &mut [i8]) {
    scalar::unpack_5trits_scalar(packed, out);
}

pub fn pack_5trits_batch(trits: &[i8], out: &mut [u8]) {
    #[cfg(target_arch = "x86_64")]
    if out.len() >= 8 && trits.len() >= out.len() * 5 && std::arch::is_x86_feature_detected!("avx2")
    {
        // SAFETY: `is_x86_feature_detected!("avx2")` just succeeded.
        unsafe { x86_avx2::pack_5trits_avx2(trits, out) };
        return;
    }
    scalar::pack_5trits_scalar(trits, out);
}
