//! Balanced ternary integers and low-trit-first storage primitives.

use std::fmt;

pub const N: u32 = 27;
pub const M: i64 = 7_625_597_484_987;
pub const H: i64 = (M - 1) / 2;
pub const BANK_SIZE: i64 = 19_683;
pub const PACKED_BANK_BYTES: usize = 3_937;
pub const ZERO_PACKED_BYTE: u8 = 121;

pub(crate) const UNPACK_5TRITS: [[Trit; 5]; 243] = {
    let mut table = [[0; 5]; 243];
    let mut byte = 0;
    while byte < 243 {
        let mut value = byte;
        let mut digit = 0;
        while digit < 5 {
            table[byte][digit] = (value % 3) as Trit - 1;
            value /= 3;
            digit += 1;
        }
        byte += 1;
    }
    table
};

pub type Trit = i8;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Width {
    W1 = 1,
    W3 = 3,
    W9 = 9,
    W27 = 27,
}

impl Width {
    pub const fn trits(self) -> u32 {
        self as u32
    }

    pub const fn modulus(self) -> i64 {
        pow3(self.trits()) as i64
    }

    pub const fn half_bound(self) -> i64 {
        (self.modulus() - 1) / 2
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CoreError {
    InvalidTrit(Trit),
    InvalidPackedByte(u8),
    IntegerOutOfRange,
    DivisionByZero,
}

impl fmt::Display for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidTrit(trit) => write!(f, "invalid trit {trit}"),
            Self::InvalidPackedByte(byte) => write!(f, "invalid packed trit byte {byte}"),
            Self::IntegerOutOfRange => f.write_str("integer out of range"),
            Self::DivisionByZero => f.write_str("division by zero"),
        }
    }
}

impl std::error::Error for CoreError {}

/// Returns 3^n for n up to 80, the largest exponent representable by i128.
pub const fn pow3(n: u32) -> i128 {
    assert!(n <= 80, "power of three exceeds i128");
    3i128.pow(n)
}

pub const fn h_bound(n: u32) -> i128 {
    (pow3(n) - 1) / 2
}

const FAST_ENCODE_BOUNDS: [i64; 40] = {
    let mut bounds = [0; 40];
    let mut width = 1;
    while width < bounds.len() {
        bounds[width] = bounds[width - 1] * 3 + 1;
        width += 1;
    }
    bounds
};

pub fn validate_trit(trit: Trit) -> Result<(), CoreError> {
    match trit {
        -1..=1 => Ok(()),
        _ => Err(CoreError::InvalidTrit(trit)),
    }
}

/// Returns R_w(x). Widths up to 40 have a balanced range that fits i64.
pub fn reduce_balanced(x: i128, w: u32) -> i64 {
    assert!(w <= 40, "balanced width exceeds i64");
    let modulus = pow3(w);
    let residue = x.rem_euclid(modulus);
    // Centering the residue avoids overflow in x + H(w).
    if residue > (modulus - 1) / 2 {
        (residue - modulus) as i64
    } else {
        residue as i64
    }
}

pub fn add_mod(a: i64, b: i64, w: u32) -> i64 {
    if let Some(&h) = FAST_ENCODE_BOUNDS.get(w as usize) {
        if (-h..=h).contains(&a) && (-h..=h).contains(&b) {
            let sum = a + b;
            let modulus = 2 * h + 1;
            return if sum > h {
                sum - modulus
            } else if sum < -h {
                sum + modulus
            } else {
                sum
            };
        }
    }
    reduce_balanced(i128::from(a) + i128::from(b), w)
}

pub fn sub_mod(a: i64, b: i64, w: u32) -> i64 {
    if let Some(&h) = FAST_ENCODE_BOUNDS.get(w as usize) {
        if (-h..=h).contains(&a) && (-h..=h).contains(&b) {
            let diff = a - b;
            let modulus = 2 * h + 1;
            return if diff > h {
                diff - modulus
            } else if diff < -h {
                diff + modulus
            } else {
                diff
            };
        }
    }
    reduce_balanced(i128::from(a) - i128::from(b), w)
}

pub fn mul_mod(a: i64, b: i64, w: u32) -> i64 {
    reduce_balanced(i128::from(a) * i128::from(b), w)
}

pub fn div_trunc(a: i64, b: i64) -> Result<i64, CoreError> {
    if b == 0 {
        return Err(CoreError::DivisionByZero);
    }
    a.checked_div(b).ok_or(CoreError::IntegerOutOfRange)
}

pub fn rem_trunc(a: i64, b: i64) -> Result<i64, CoreError> {
    if b == 0 {
        return Err(CoreError::DivisionByZero);
    }
    Ok((i128::from(a) % i128::from(b)) as i64)
}

pub fn div_rem_trunc(a: i64, b: i64) -> Result<(i64, i64), CoreError> {
    let quotient = div_trunc(a, b)?;
    Ok((quotient, a - b * quotient))
}

pub fn neg_val(a: i64) -> i64 {
    -a
}

pub fn abs_val(a: i64) -> i64 {
    a.abs()
}

pub fn sign_trit(a: i64) -> Trit {
    a.signum() as Trit
}

fn split_wide(x: i128, w: u32) -> (i64, i64) {
    let low = reduce_balanced(x, w);
    let high = (x - i128::from(low)) / pow3(w);
    (low, i64::try_from(high).expect("high word exceeds i64"))
}

pub fn add_overflow(a: i64, b: i64, w: u32) -> (i64, Trit) {
    add_with_carry(a, b, 0, w)
}

pub fn sub_overflow(a: i64, b: i64, w: u32) -> (i64, Trit) {
    sub_with_carry(a, b, 0, w)
}

fn split_carry(value: i128, w: u32) -> (i64, Trit) {
    let (low, high) = split_wide(value, w);
    assert!((-1..=1).contains(&high), "carry exceeds one trit");
    (low, high as Trit)
}

/// Operands must fit w trits and the input carry must be a valid trit.
pub fn add_with_carry(a: i64, b: i64, carry: Trit, w: u32) -> (i64, Trit) {
    assert!(validate_trit(carry).is_ok());
    split_carry(i128::from(a) + i128::from(b) + i128::from(carry), w)
}

/// Computes a - b + carry. Operands must fit w trits.
pub fn sub_with_carry(a: i64, b: i64, carry: Trit, w: u32) -> (i64, Trit) {
    assert!(validate_trit(carry).is_ok());
    split_carry(i128::from(a) - i128::from(b) + i128::from(carry), w)
}

/// Returns the two w-trit words of the product of two w-trit operands.
pub fn mul_wide(a: i64, b: i64, w: u32) -> (i64, i64) {
    split_wide(i128::from(a) * i128::from(b), w)
}

pub fn trit_not(a: Trit) -> Trit {
    -a
}

pub fn trit_and(a: Trit, b: Trit) -> Trit {
    a.min(b)
}

pub fn trit_or(a: Trit, b: Trit) -> Trit {
    a.max(b)
}

pub fn trit_xor(a: Trit, b: Trit) -> Trit {
    add_mod(i64::from(a), i64::from(b), 1) as Trit
}

pub fn lut3(table: &[Trit; 27], a: Trit, b: Trit, c: Trit) -> Trit {
    table[(9 * a + 3 * b + c + 13) as usize]
}

/// Extracts trit i from a representable w-trit value (i < w).
pub fn get_trit(v: i64, w: u32, i: u32) -> Trit {
    assert!(i < w, "trit index outside width");
    (((i128::from(v) + h_bound(w)) / pow3(i)) % 3 - 1) as Trit
}

pub fn set_trit(v: i64, w: u32, i: u32, trit: Trit) -> i64 {
    assert!(validate_trit(trit).is_ok());
    let delta = i128::from(trit - get_trit(v, w, i)) * pow3(i);
    i64::try_from(i128::from(v) + delta).expect("value exceeds i64")
}

pub fn shl(v: i64, w: u32, k: u64) -> i64 {
    if k >= u64::from(w) {
        return 0;
    }
    assert!(w <= 40, "balanced width exceeds i64");
    reduce_balanced(i128::from(v) * pow3(k as u32), w)
}

pub fn shr(v: i64, w: u32, k: u64) -> i64 {
    if k >= u64::from(w) {
        return 0;
    }
    let k = k as u32;
    let shifted = (i128::from(v) + h_bound(w)) / pow3(k) - h_bound(w - k);
    i64::try_from(shifted).expect("shifted value exceeds i64")
}

pub fn rol(v: i64, w: u32, k: u64) -> i64 {
    let width = u64::from(w);
    let k = k % width;
    shl(v, w, k) + shr(v, w, width - k)
}

pub fn ror(v: i64, w: u32, k: u64) -> i64 {
    let width = u64::from(w);
    rol(v, w, width - k % width)
}

pub fn rev_trits(v: i64, w: u32) -> i64 {
    let reversed = (0..w).fold(0i128, |value, i| value * 3 + i128::from(get_trit(v, w, i)));
    i64::try_from(reversed).expect("reversed value exceeds i64")
}

/// Encodes an integer with the lowest trit first, padding with high zeroes.
pub fn encode_balanced_int(val: i128, width: usize) -> Result<Vec<Trit>, CoreError> {
    let mut trits = vec![0; width];
    encode_balanced_into(val, &mut trits)?;
    Ok(trits)
}

/// Encodes into caller-provided storage, lowest trit first. On error the output
/// contains the low trits of the value.
pub fn encode_balanced_into(mut val: i128, out: &mut [Trit]) -> Result<(), CoreError> {
    if let Some(&bound) = FAST_ENCODE_BOUNDS.get(out.len()) {
        let bound = i128::from(bound);
        if (-bound..=bound).contains(&val) {
            encode_shifted_u64((val + bound) as u64, out);
            return Ok(());
        }
    }

    for trit in out {
        let residue = val.rem_euclid(3);
        val = val.div_euclid(3);
        *trit = if residue == 2 {
            val += 1;
            -1
        } else {
            residue as Trit
        };
    }
    if val != 0 {
        return Err(CoreError::IntegerOutOfRange);
    }
    Ok(())
}

/// Encodes a value already known to fit the destination, which is at most 39 trits.
pub(crate) fn encode_int_unchecked(val: i64, out: &mut [Trit]) {
    let bound = FAST_ENCODE_BOUNDS[out.len()];
    debug_assert!((-bound..=bound).contains(&val));
    encode_shifted_u64((val + bound) as u64, out);
}

/// Encodes unsigned base-3 digits as trits by subtracting one from each digit.
pub(crate) fn encode_shifted_u64(mut u: u64, out: &mut [Trit]) {
    match out.len() {
        1 => out[0] = u as Trit - 1,
        3 => out.copy_from_slice(&UNPACK_5TRITS[u as usize][..3]),
        9 => {
            let u = u as u32;
            let q = u / 243;
            out[0..5].copy_from_slice(&UNPACK_5TRITS[(u - q * 243) as usize]);
            out[5..9].copy_from_slice(&UNPACK_5TRITS[q as usize][..4]);
        }
        27 => {
            const POW3_13: u64 = 1_594_323;
            let hi = (u / POW3_13) as u32;
            let lo = (u - u64::from(hi) * POW3_13) as u32;
            let lq1 = lo / 243;
            let lq2 = lq1 / 243;
            out[0..5].copy_from_slice(&UNPACK_5TRITS[(lo - lq1 * 243) as usize]);
            out[5..10].copy_from_slice(&UNPACK_5TRITS[(lq1 - lq2 * 243) as usize]);
            out[10..13].copy_from_slice(&UNPACK_5TRITS[lq2 as usize][..3]);
            let hq1 = hi / 243;
            let hq2 = hq1 / 243;
            out[13..18].copy_from_slice(&UNPACK_5TRITS[(hi - hq1 * 243) as usize]);
            out[18..23].copy_from_slice(&UNPACK_5TRITS[(hq1 - hq2 * 243) as usize]);
            out[23..27].copy_from_slice(&UNPACK_5TRITS[hq2 as usize][..4]);
        }
        _ => {
            let (chunks, tail) = out.as_chunks_mut::<5>();
            for chunk in chunks {
                let q = u / 243;
                chunk.copy_from_slice(&UNPACK_5TRITS[(u - q * 243) as usize]);
                u = q;
            }
            if !tail.is_empty() {
                tail.copy_from_slice(&UNPACK_5TRITS[u as usize][..tail.len()]);
            }
        }
    }
}

pub fn decode_balanced_int(trits: &[Trit]) -> Result<i128, CoreError> {
    let mut value = 0i128;
    for &trit in trits.iter().rev() {
        validate_trit(trit)?;
        // For opposite signs, apply part of the digit before multiplication
        // so a representable result cannot overflow at the intermediate step.
        value = match trit {
            1 if value < 0 => (value + 1).checked_mul(3).and_then(|v| v.checked_sub(2)),
            -1 if value > 0 => (value - 1).checked_mul(3).and_then(|v| v.checked_add(2)),
            _ => value
                .checked_mul(3)
                .and_then(|v| v.checked_add(i128::from(trit))),
        }
        .ok_or(CoreError::IntegerOutOfRange)?;
    }
    Ok(value)
}

pub fn encode_balanced_i64(val: i64, width: usize) -> Result<Vec<Trit>, CoreError> {
    encode_balanced_int(i128::from(val), width)
}

pub fn decode_balanced_i64(trits: &[Trit]) -> Result<i64, CoreError> {
    i64::try_from(decode_balanced_int(trits)?).map_err(|_| CoreError::IntegerOutOfRange)
}

#[inline(always)]
fn decode3(t: &[Trit]) -> i64 {
    i64::from(t[0]) + 3 * i64::from(t[1]) + 9 * i64::from(t[2])
}

#[inline(always)]
fn decode9(t: &[Trit]) -> i64 {
    decode3(&t[0..3]) + 27 * decode3(&t[3..6]) + 729 * decode3(&t[6..9])
}

/// Decodes a validated slice of at most 27 trits.
pub(crate) fn decode_int_unchecked(trits: &[Trit]) -> i64 {
    match trits.len() {
        1 => i64::from(trits[0]),
        3 => decode3(trits),
        9 => decode9(trits),
        27 => {
            decode9(&trits[0..9])
                + 19_683 * decode9(&trits[9..18])
                + 387_420_489 * decode9(&trits[18..27])
        }
        _ => trits
            .iter()
            .rev()
            .fold(0, |value, &trit| value * 3 + i64::from(trit)),
    }
}

pub fn pack_5trits(trits: [Trit; 5]) -> u8 {
    trits.iter().rev().fold(0, |byte, &trit| {
        assert!(validate_trit(trit).is_ok());
        byte * 3 + (trit + 1) as u8
    })
}

pub fn unpack_5trits(mut byte: u8) -> Result<[Trit; 5], CoreError> {
    if byte >= 243 {
        return Err(CoreError::InvalidPackedByte(byte));
    }
    let mut trits = [0; 5];
    for trit in &mut trits {
        *trit = (byte % 3) as Trit - 1;
        byte /= 3;
    }
    Ok(trits)
}

pub fn trit_chars(trits: &[Trit]) -> impl Iterator<Item = char> + '_ {
    trits.iter().map(|&trit| match trit {
        -1 => '-',
        0 => '0',
        1 => '+',
        _ => unreachable!("invalid trit {trit}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn balanced_ranges_and_wide_arithmetic() {
        assert_eq!((pow3(N), h_bound(N)), (i128::from(M), i128::from(H)));
        assert_eq!(pow3(54), i128::from(M).pow(2));
        for (width, bound) in [
            (Width::W1, 1),
            (Width::W3, 13),
            (Width::W9, 9_841),
            (Width::W27, H),
        ] {
            let w = width.trits();
            assert_eq!(width.half_bound(), bound);
            assert_eq!(width.modulus(), 2 * bound + 1);
            for value in [-bound, bound] {
                assert_eq!(reduce_balanced(i128::from(value), w), value);
                assert_eq!(neg_val(value), -value);
                assert_eq!(abs_val(value), bound);
                assert_eq!(sign_trit(value), if value < 0 { -1 } else { 1 });
                for other in [-bound, 0, bound] {
                    let (low, high) = mul_wide(value, other, w);
                    assert_eq!(low, mul_mod(value, other, w));
                    assert!((-bound..=bound).contains(&low));
                    assert!((-bound..=bound).contains(&high));
                    assert_eq!(
                        i128::from(low) + i128::from(high) * pow3(w),
                        i128::from(value) * i128::from(other)
                    );
                }
            }
            assert_eq!(add_mod(bound, 1, w), -bound);
            assert_eq!(sub_mod(-bound, 1, w), bound);
            assert_eq!(add_overflow(bound, 1, w), (-bound, 1));
            assert_eq!(sub_overflow(-bound, 1, w), (bound, -1));
        }
        assert_eq!(sign_trit(0), 0);
        assert_eq!(reduce_balanced(i128::MAX, 1), 1);
        assert_eq!(reduce_balanced(i128::MIN, 1), 1);
    }

    #[test]
    fn full_adder_and_subc() {
        let sums = [(0, -1), (1, -1), (-1, 0), (0, 0), (1, 0), (-1, 1), (0, 1)];
        for a in -1..=1 {
            for b in -1..=1 {
                for carry in -1..=1 {
                    assert_eq!(
                        add_with_carry(a, b, carry, 1),
                        sums[(a + b + i64::from(carry) + 3) as usize]
                    );
                    assert_eq!(
                        sub_with_carry(a, b, carry, 1),
                        sums[(a - b + i64::from(carry) + 3) as usize]
                    );
                }
            }
        }
        assert_eq!(sub_with_carry(H, -H, 1, N), (0, 1));
        assert_eq!(add_with_carry(-H, -H, -1, N), (0, -1));
    }

    #[test]
    fn division_truncates_toward_zero() {
        for (a, b, q, r) in [
            (13, 3, 4, 1),
            (-13, 3, -4, -1),
            (13, -3, -4, 1),
            (-13, -3, 4, -1),
            (-H, -1, H, 0),
            (1, 3, 0, 1),
        ] {
            assert_eq!(div_trunc(a, b), Ok(q));
            assert_eq!(rem_trunc(a, b), Ok(r));
            assert_eq!(div_rem_trunc(a, b), Ok((q, r)));
        }
        assert_eq!(div_trunc(0, 0), Err(CoreError::DivisionByZero));
        assert_eq!(rem_trunc(1, 0), Err(CoreError::DivisionByZero));
        assert_eq!(div_rem_trunc(-1, 0), Err(CoreError::DivisionByZero));
    }

    #[test]
    fn logic_truth_tables_and_lut_index_order() {
        let and = [-1, -1, -1, -1, 0, 0, -1, 0, 1];
        let or = [-1, 0, 1, 0, 0, 1, 1, 1, 1];
        let xor = [1, -1, 0, -1, 0, 1, 0, 1, -1];
        let mut index = 0;
        for (a, not) in [(-1, 1), (0, 0), (1, -1)] {
            assert_eq!(trit_not(a), not);
            for b in -1..=1 {
                assert_eq!(trit_and(a, b), and[index / 3]);
                assert_eq!(trit_or(a, b), or[index / 3]);
                assert_eq!(trit_xor(a, b), xor[index / 3]);
                for c in -1..=1 {
                    let mut table = [-1; 27];
                    table[index] = 1;
                    assert_eq!(lut3(&table, a, b, c), 1);
                    index += 1;
                }
            }
        }
    }

    #[test]
    fn shifts_rotations_and_digit_edits_follow_trit_order() {
        for v in -13..=13 {
            let digits = encode_balanced_i64(v, 3).unwrap();
            for i in 0..3 {
                assert_eq!(get_trit(v, 3, i), digits[i as usize]);
                for trit in -1..=1 {
                    let mut edited = digits.clone();
                    edited[i as usize] = trit;
                    assert_eq!(
                        set_trit(v, 3, i, trit),
                        decode_balanced_i64(&edited).unwrap()
                    );
                }
            }
            let reversed: Vec<_> = digits.iter().rev().copied().collect();
            assert_eq!(rev_trits(v, 3), decode_balanced_i64(&reversed).unwrap());
            for k in [0, 1, 2, 3, 4, H as u64] {
                let n = k.min(3) as usize;
                let mut left = [0; 3];
                let mut right = [0; 3];
                left[n..].copy_from_slice(&digits[..3 - n]);
                right[..3 - n].copy_from_slice(&digits[n..]);
                assert_eq!(shl(v, 3, k), decode_balanced_i64(&left).unwrap());
                assert_eq!(shr(v, 3, k), decode_balanced_i64(&right).unwrap());
                let mut rotated_left = digits.clone();
                let mut rotated_right = digits.clone();
                rotated_left.rotate_right((k % 3) as usize);
                rotated_right.rotate_left((k % 3) as usize);
                assert_eq!(rol(v, 3, k), decode_balanced_i64(&rotated_left).unwrap());
                assert_eq!(ror(v, 3, k), decode_balanced_i64(&rotated_right).unwrap());
            }
        }
        assert_eq!(shr(2, 3, 1), 1);
        assert_eq!(shr(-2, 3, 1), -1);
    }

    #[test]
    fn integer_codecs_cover_tef_and_host_bounds() {
        assert_eq!(encode_balanced_i64(2, 4), Ok(vec![-1, 1, 0, 0]));
        for w in [0, 1, 2, 3, 4, 9, 27, 30, 39, 40, 54, 80] {
            let h = h_bound(w);
            for value in [-h, 0, h] {
                let encoded = encode_balanced_int(value, w as usize).unwrap();
                assert_eq!(encoded.len(), w as usize);
                assert_eq!(decode_balanced_int(&encoded), Ok(value));
                assert!(encoded.iter().all(|&trit| trit == value.signum() as Trit));
            }
            for (value, low) in [(h + 1, -h), (-h - 1, h)] {
                let mut encoded = vec![2; w as usize];
                assert_eq!(
                    encode_balanced_into(value, &mut encoded),
                    Err(CoreError::IntegerOutOfRange)
                );
                assert_eq!(decode_balanced_int(&encoded), Ok(low));
            }
        }
        assert_eq!(
            decode_balanced_i64(&encode_balanced_i64(M, 30).unwrap()),
            Ok(M)
        );
        for value in [i128::MIN, i128::MAX] {
            assert_eq!(
                decode_balanced_int(&encode_balanced_int(value, 100).unwrap()),
                Ok(value)
            );
        }
        assert_eq!(
            decode_balanced_int(&[1; 81]),
            Err(CoreError::IntegerOutOfRange)
        );
        assert_eq!(
            decode_balanced_int(&[0, -2, 1]),
            Err(CoreError::InvalidTrit(-2))
        );
        assert_eq!(
            decode_balanced_i64(&[1; 41]),
            Err(CoreError::IntegerOutOfRange)
        );
    }

    #[test]
    fn packed_bytes_round_trip_and_reject_invalid_codes() {
        assert_eq!(pack_5trits([0; 5]), ZERO_PACKED_BYTE);
        assert_eq!(pack_5trits([1, 0, 0, 0, -1]), 41);
        for byte in 0..=242 {
            assert_eq!(pack_5trits(unpack_5trits(byte).unwrap()), byte);
        }
        for byte in 243..=255 {
            assert_eq!(unpack_5trits(byte), Err(CoreError::InvalidPackedByte(byte)));
        }
    }
}
