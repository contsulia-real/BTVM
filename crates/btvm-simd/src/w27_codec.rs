//! Zero-RMW 5-word/27-byte aligned base-243 codecs for `W27` integers.

const M: i64 = 7_625_597_484_987;
const H: i64 = (M - 1) / 2;
const POW3_15: u64 = 14_348_907;
const POW3_21: u64 = 10_460_353_203;
const POW3_22: u64 = 31_381_059_609;
const POW3_23: u64 = 94_143_178_827;
const POW3_24: u64 = 282_429_536_481;
const POW3_25: u64 = 847_288_609_443;

#[inline(always)]
fn mid20(b0: u8, b1: u8, b2: u8, b3: u8) -> u64 {
    u64::from(b0) + 243 * (u64::from(b1) + 243 * (u64::from(b2) + 243 * u64::from(b3)))
}

#[inline(always)]
fn split_lo3(lo: u32) -> (u8, u8, u8) {
    let q1 = lo / 243;
    let q2 = q1 / 243;
    ((lo - q1 * 243) as u8, (q1 - q2 * 243) as u8, q2 as u8)
}

#[inline(always)]
fn split_hi3(hi: u32) -> (u8, u8, u32) {
    let q1 = hi / 243;
    let q2 = q1 / 243;
    ((hi - q1 * 243) as u8, (q1 - q2 * 243) as u8, q2)
}

/// Decodes `5 * k` consecutive `W27` words from `27 * k` aligned packed bytes (`offset % 5 == 0`).
pub fn decode_w27_aligned_5x(packed: &[u8], out: &mut [i64]) {
    let groups = out.len() / 5;
    debug_assert!(packed.len() >= groups * 27);
    let mut g = 0;
    while g < groups {
        let b = &packed[g * 27..g * 27 + 27];
        let o = g * 5;

        // Word 0 (phase 0, bytes 0..=5)
        let u0 =
            u64::from(b[0]) + mid20(b[1], b[2], b[3], b[4]) * 243 + u64::from(b[5] % 9) * POW3_25;

        // Word 1 (phase 2, bytes 5..=10)
        let u1 = u64::from(b[5] / 9)
            + mid20(b[6], b[7], b[8], b[9]) * 27
            + u64::from(b[10] % 81) * POW3_23;

        // Word 2 (phase 4, bytes 10..=16)
        let u2 = u64::from(b[10] / 81)
            + mid20(b[11], b[12], b[13], b[14]) * 3
            + (u64::from(b[15]) + 243 * u64::from(b[16] % 3)) * POW3_21;

        // Word 3 (phase 1, bytes 16..=21)
        let u3 = u64::from(b[16] / 3)
            + mid20(b[17], b[18], b[19], b[20]) * 81
            + u64::from(b[21] % 27) * POW3_24;

        // Word 4 (phase 3, bytes 21..=26)
        let u4 = u64::from(b[21] / 27)
            + mid20(b[22], b[23], b[24], b[25]) * 9
            + u64::from(b[26]) * POW3_22;

        out[o] = u0 as i64 - H;
        out[o + 1] = u1 as i64 - H;
        out[o + 2] = u2 as i64 - H;
        out[o + 3] = u3 as i64 - H;
        out[o + 4] = u4 as i64 - H;
        g += 1;
    }
}

/// Encodes `5 * k` consecutive `W27` words into `27 * k` aligned packed bytes (`offset % 5 == 0`)
/// without reading existing destination bytes.
pub fn encode_w27_aligned_5x(vals: &[i64], packed: &mut [u8]) {
    let groups = vals.len() / 5;
    debug_assert!(packed.len() >= groups * 27);
    let mut g = 0;
    while g < groups {
        let s = g * 5;
        let b = &mut packed[g * 27..g * 27 + 27];

        // Word 0 (phase 0)
        let u0 = (vals[s] + H) as u64;
        let hi0 = u0 / POW3_15;
        let lo0 = (u0 - hi0 * POW3_15) as u32;
        let (l00, l01, l02) = split_lo3(lo0);
        let (h00, h01, tail0) = split_hi3(hi0 as u32);
        b[0] = l00;
        b[1] = l01;
        b[2] = l02;
        b[3] = h00;
        b[4] = h01;

        // Word 1 (phase 2)
        let c1 = ((vals[s + 1] + H) as u64) * 9;
        let hi1 = c1 / POW3_15;
        let lo1 = (c1 - hi1 * POW3_15) as u32;
        let (l10, l11, l12) = split_lo3(lo1);
        let (h10, h11, tail1) = split_hi3(hi1 as u32);
        b[5] = tail0 as u8 + l10;
        b[6] = l11;
        b[7] = l12;
        b[8] = h10;
        b[9] = h11;

        // Word 2 (phase 4)
        let c2 = ((vals[s + 2] + H) as u64) * 81;
        let hi2 = c2 / POW3_15;
        let lo2 = (c2 - hi2 * POW3_15) as u32;
        let (l20, l21, l22) = split_lo3(lo2);
        let (h20, h21, hq22) = split_hi3(hi2 as u32);
        let tail2 = hq22 / 243;
        let h22 = hq22 - tail2 * 243;
        b[10] = tail1 as u8 + l20;
        b[11] = l21;
        b[12] = l22;
        b[13] = h20;
        b[14] = h21;
        b[15] = h22 as u8;

        // Word 3 (phase 1)
        let c3 = ((vals[s + 3] + H) as u64) * 3;
        let hi3 = c3 / POW3_15;
        let lo3 = (c3 - hi3 * POW3_15) as u32;
        let (l30, l31, l32) = split_lo3(lo3);
        let (h30, h31, tail3) = split_hi3(hi3 as u32);
        b[16] = tail2 as u8 + l30;
        b[17] = l31;
        b[18] = l32;
        b[19] = h30;
        b[20] = h31;

        // Word 4 (phase 3)
        let c4 = ((vals[s + 4] + H) as u64) * 27;
        let hi4 = c4 / POW3_15;
        let lo4 = (c4 - hi4 * POW3_15) as u32;
        let (l40, l41, l42) = split_lo3(lo4);
        let (h40, h41, h42) = split_hi3(hi4 as u32);
        b[21] = tail3 as u8 + l40;
        b[22] = l41;
        b[23] = l42;
        b[24] = h40;
        b[25] = h41;
        b[26] = h42 as u8;

        g += 1;
    }
}
