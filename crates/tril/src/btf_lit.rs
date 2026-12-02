//! Pure-integer decimal rational to BTF (`Float27` / `Float54`) converter.
//!
//! Strictly implements BTVM Specification §11.1 round-to-nearest, ties-toward-zero
//! using arbitrary-precision unsigned integers — never delegates to host `f32`/`f64`.

use std::cmp::Ordering;

use btvm::btf::{DecodedFloat, FloatFormat, encode27, encode54};
use btvm::core::Trit;

#[derive(Clone, Debug, Eq, PartialEq)]
struct BigUint {
    /// Little-endian base-2^32 limbs, normalized with no trailing zero limbs.
    limbs: Vec<u32>,
}

impl BigUint {
    fn zero() -> Self {
        Self { limbs: Vec::new() }
    }

    fn one() -> Self {
        Self { limbs: vec![1] }
    }

    fn from_u64(v: u64) -> Self {
        if v == 0 {
            Self::zero()
        } else if v <= u64::from(u32::MAX) {
            Self {
                limbs: vec![v as u32],
            }
        } else {
            Self {
                limbs: vec![v as u32, (v >> 32) as u32],
            }
        }
    }

    fn is_zero(&self) -> bool {
        self.limbs.is_empty()
    }

    fn normalize(&mut self) {
        while self.limbs.last() == Some(&0) {
            self.limbs.pop();
        }
    }

    fn bit_len(&self) -> usize {
        match self.limbs.last() {
            None => 0,
            Some(&top) => (self.limbs.len() - 1) * 32 + (32 - top.leading_zeros() as usize),
        }
    }

    fn shl1(&self) -> Self {
        if self.is_zero() {
            return Self::zero();
        }
        let mut out = Vec::with_capacity(self.limbs.len() + 1);
        let mut carry = 0u32;
        for &limb in &self.limbs {
            out.push((limb << 1) | carry);
            carry = limb >> 31;
        }
        if carry != 0 {
            out.push(carry);
        }
        Self { limbs: out }
    }

    fn mul_add_u32(&mut self, mul: u32, add: u32) {
        let mut carry = u64::from(add);
        for limb in &mut self.limbs {
            let prod = u64::from(*limb) * u64::from(mul) + carry;
            *limb = prod as u32;
            carry = prod >> 32;
        }
        if carry != 0 {
            self.limbs.push(carry as u32);
        }
        self.normalize();
    }

    fn mul_u64(&self, rhs: u64) -> Self {
        if self.is_zero() || rhs == 0 {
            return Self::zero();
        }
        let lo = rhs as u32;
        let hi = (rhs >> 32) as u32;
        if hi == 0 {
            let mut out = self.clone();
            out.mul_add_u32(lo, 0);
            out
        } else {
            self.mul(&Self::from_u64(rhs))
        }
    }

    fn mul(&self, rhs: &Self) -> Self {
        if self.is_zero() || rhs.is_zero() {
            return Self::zero();
        }
        let mut out = vec![0u32; self.limbs.len() + rhs.limbs.len()];
        for (i, &a) in self.limbs.iter().enumerate() {
            let mut carry = 0u64;
            for (j, &b) in rhs.limbs.iter().enumerate() {
                let prod = u64::from(a) * u64::from(b) + u64::from(out[i + j]) + carry;
                out[i + j] = prod as u32;
                carry = prod >> 32;
            }
            out[i + rhs.limbs.len()] = carry as u32;
        }
        let mut res = Self { limbs: out };
        res.normalize();
        res
    }

    fn pow(base: u32, mut exp: u32) -> Self {
        let mut acc = Self::one();
        let mut cur = Self { limbs: vec![base] };
        while exp > 0 {
            if exp & 1 == 1 {
                acc = acc.mul(&cur);
            }
            exp >>= 1;
            if exp > 0 {
                cur = cur.mul(&cur);
            }
        }
        acc
    }

    fn as_u128(&self) -> Option<u128> {
        if self.limbs.len() > 4 {
            return None;
        }
        let mut v = 0u128;
        for (i, &limb) in self.limbs.iter().enumerate() {
            v |= u128::from(limb) << (i * 32);
        }
        Some(v)
    }

    fn set_bit(&mut self, bit: usize) {
        let idx = bit / 32;
        if idx >= self.limbs.len() {
            self.limbs.resize(idx + 1, 0);
        }
        self.limbs[idx] |= 1u32 << (bit % 32);
    }

    fn bit(&self, bit: usize) -> bool {
        let idx = bit / 32;
        if idx >= self.limbs.len() {
            false
        } else {
            ((self.limbs[idx] >> (bit % 32)) & 1) != 0
        }
    }

    fn sub_assign(&mut self, rhs: &Self) {
        let mut borrow = 0i64;
        for i in 0..self.limbs.len() {
            let r = rhs.limbs.get(i).copied().unwrap_or(0);
            let diff = i64::from(self.limbs[i]) - i64::from(r) - borrow;
            if diff < 0 {
                self.limbs[i] = (diff + (1i64 << 32)) as u32;
                borrow = 1;
            } else {
                self.limbs[i] = diff as u32;
                borrow = 0;
            }
        }
        debug_assert_eq!(borrow, 0);
        self.normalize();
    }

    fn div_rem(&self, rhs: &Self) -> (Self, Self) {
        assert!(!rhs.is_zero());
        if self < rhs {
            return (Self::zero(), self.clone());
        }
        if rhs.limbs.len() == 1 && rhs.limbs[0] == 1 {
            return (self.clone(), Self::zero());
        }
        let mut q = Self::zero();
        let mut r = Self::zero();
        for bit in (0..self.bit_len()).rev() {
            r = r.shl1();
            if self.bit(bit) {
                if r.is_zero() {
                    r.limbs.push(1);
                } else {
                    r.limbs[0] |= 1;
                }
            }
            if r >= *rhs {
                r.sub_assign(rhs);
                q.set_bit(bit);
            }
        }
        q.normalize();
        r.normalize();
        (q, r)
    }
}

impl Ord for BigUint {
    fn cmp(&self, other: &Self) -> Ordering {
        self.limbs
            .len()
            .cmp(&other.limbs.len())
            .then_with(|| self.limbs.iter().rev().cmp(other.limbs.iter().rev()))
    }
}

impl PartialOrd for BigUint {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn format_constants(format: FloatFormat) -> (u128, u128, i32) {
    match format {
        FloatFormat::Float27 => {
            // H(21) = (3^21 - 1)/2, min_normal = H(20)+1 = (3^20 + 1)/2
            let h21 = (3u128.pow(21) - 1) / 2;
            let min_norm = 3u128.pow(20).div_ceil(2);
            (h21, min_norm, 20)
        }
        FloatFormat::Float54 => {
            // H(45) = (3^45 - 1)/2, min_normal = H(44)+1 = (3^44 + 1)/2
            let h45 = (3u128.pow(45) - 1) / 2;
            let min_norm = 3u128.pow(44).div_ceil(2);
            (h45, min_norm, 44)
        }
    }
}

/// Parses an unsigned decimal float literal (without `_`) and rounds it exactly
/// to `format` using BTVM §11.1 round-to-nearest, ties-toward-zero.
pub fn parse_decimal_btf(
    raw: &str,
    negative: bool,
    format: FloatFormat,
) -> Result<DecodedFloat, String> {
    let (mant_part, exp_part) = match raw.find(['e', 'E']) {
        Some(idx) => (&raw[..idx], Some(&raw[idx + 1..])),
        None => (raw, None),
    };
    let (int_part, frac_part) = match mant_part.find('.') {
        Some(idx) => (&mant_part[..idx], &mant_part[idx + 1..]),
        None => (mant_part, ""),
    };
    let explicit_exp: i64 = match exp_part {
        Some(s) => s
            .parse::<i64>()
            .map_err(|_| format!("invalid float exponent in '{raw}'"))?,
        None => 0,
    };
    let mut digits = String::with_capacity(int_part.len() + frac_part.len());
    digits.push_str(int_part);
    digits.push_str(frac_part);
    let trimmed_end = digits.trim_end_matches('0');
    if trimmed_end.is_empty() {
        return Ok(DecodedFloat::Zero);
    }
    let trailing_zeros = (digits.len() - trimmed_end.len()) as i64;
    let dec_exp = explicit_exp
        .checked_sub(frac_part.len() as i64)
        .and_then(|v| v.checked_add(trailing_zeros))
        .ok_or_else(|| format!("float exponent overflow in '{raw}'"))?;
    let trimmed = trimmed_end.trim_start_matches('0');
    let sign = if negative { -1 } else { 1 };

    // Proven integer-only magnitude bounds check using 3^209 < 10^100 < 3^210.
    // Let dec_order = (trimmed.len() - 1) + dec_exp, so 10^dec_order <= V < 10^(dec_order + 1).
    let dec_order = (trimmed.len() as i128 - 1) + i128::from(dec_exp);
    let max_ternary_exp = i128::from(format.e_max()) + 1;
    if dec_order > 0 && dec_order.saturating_mul(209) >= max_ternary_exp * 100 {
        return Ok(DecodedFloat::Inf(sign));
    }
    let min_ternary_exp = i128::from(format.e_min() - format.precision() as i32 - 1);
    if dec_order + 1 < 0 && (-(dec_order + 1)).saturating_mul(209) >= (-min_ternary_exp) * 100 {
        return Ok(DecodedFloat::Zero);
    }

    let mut mant = BigUint::zero();
    for ch in trimmed.bytes() {
        mant.mul_add_u32(10, u32::from(ch - b'0'));
    }
    let (num, den) = if dec_exp >= 0 {
        let pow =
            u32::try_from(dec_exp).map_err(|_| format!("float exponent too large in '{raw}'"))?;
        (mant.mul(&BigUint::pow(10, pow)), BigUint::one())
    } else {
        let pow =
            u32::try_from(-dec_exp).map_err(|_| format!("float exponent too large in '{raw}'"))?;
        (mant, BigUint::pow(10, pow))
    };

    Ok(round_rational(sign, num, den, format))
}

/// Encodes a parsed `DecodedFloat` into fixed low-trit-first trit vector.
pub fn encode_btf_trits(value: DecodedFloat, format: FloatFormat) -> Vec<Trit> {
    match format {
        FloatFormat::Float27 => encode27(value).to_vec(),
        FloatFormat::Float54 => encode54(value).to_vec(),
    }
}

fn round_rational(
    sign: i8,
    mut num: BigUint,
    mut den: BigUint,
    format: FloatFormat,
) -> DecodedFloat {
    if num.is_zero() {
        return DecodedFloat::Zero;
    }
    // Find exact `order = floor(log_3(num / den))` via binary search over bounded range.
    let lo_bound = format.e_min() - format.precision() as i32 - 5;
    let hi_bound = format.e_max() + 5;
    let mut lo = lo_bound;
    let mut hi = hi_bound;
    while lo < hi {
        let mid = lo + (hi - lo + 1) / 2;
        let cmp = if mid >= 0 {
            num.cmp(&den.mul(&BigUint::pow(3, mid as u32)))
        } else {
            num.mul(&BigUint::pow(3, (-mid) as u32)).cmp(&den)
        };
        if cmp != Ordering::Less {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let order = lo;
    if order > format.e_max() {
        return DecodedFloat::Inf(sign);
    }
    if order < format.e_min() - format.precision() as i32 {
        return DecodedFloat::Zero;
    }

    let (max_mag, min_normal, frac_trits) = format_constants(format);
    let mut exp = order.max(format.e_min());
    let shift = frac_trits - exp;
    if shift >= 0 {
        num = num.mul(&BigUint::pow(3, shift as u32));
    } else {
        den = den.mul(&BigUint::pow(3, (-shift) as u32));
    }

    let (q_big, rem) = num.div_rem(&den);
    let mut q = q_big.as_u128().expect("scaled significand fits u128");

    let midpoint_factor: u128 = if q >= max_mag + 2 {
        q /= 3;
        exp += 1;
        3
    } else {
        1
    };
    if exp > format.e_max() {
        return DecodedFloat::Inf(sign);
    }

    let midpoint = if q < max_mag {
        2 * q + 1
    } else {
        2 * (max_mag + 1)
    };
    let target = midpoint * midpoint_factor;
    let q_orig = q_big.as_u128().unwrap_or(0);
    let round_up = match target.checked_sub(2 * q_orig) {
        Some(distance) => rem.shl1() > den.mul_u64(distance as u64),
        None => true,
    };

    let (mag, final_exp) = match (q < max_mag, round_up) {
        (true, _) => (q + u128::from(round_up), exp),
        (false, false) => (max_mag, exp),
        (false, true) => (min_normal, exp + 1),
    };
    if final_exp > format.e_max() {
        DecodedFloat::Inf(sign)
    } else if mag == 0 {
        DecodedFloat::Zero
    } else {
        DecodedFloat::Finite {
            sign,
            mag,
            exp: final_exp,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use btvm::btf::{decode27, decode54};

    #[test]
    fn exact_decimal_and_rounding_match_btf() {
        let zero = parse_decimal_btf("0.0", false, FloatFormat::Float54).unwrap();
        assert_eq!(zero, DecodedFloat::Zero);
        assert_eq!(encode54(zero), [0; 54]);

        let one_half = parse_decimal_btf("0.5", true, FloatFormat::Float27).unwrap();
        assert_eq!(decode27(&encode27(one_half)), one_half);
        // 0.5 = 0.111..._3, ties toward zero or strict > 1/2: 0.5 * 3^20 rounds cleanly.
        assert!(matches!(one_half, DecodedFloat::Finite { sign: -1, .. }));

        let big = parse_decimal_btf("1e10000", false, FloatFormat::Float27).unwrap();
        assert_eq!(big, DecodedFloat::Inf(1));

        let tiny = parse_decimal_btf("1e-10000", true, FloatFormat::Float54).unwrap();
        assert_eq!(tiny, DecodedFloat::Zero);

        let three = parse_decimal_btf("1.5", false, FloatFormat::Float27).unwrap();
        // 1.5 = (3/2) -> 4.5 * 3^-1? Let's verify FTOI/round-trip with btvm::btf!
        assert_eq!(btvm::btf::ftoi(three).unwrap(), 1);
        let one_point_5 = decode54(&encode54(
            parse_decimal_btf("1.5", false, FloatFormat::Float54).unwrap(),
        ));
        let twice = btvm::btf::fadd(one_point_5, one_point_5, FloatFormat::Float54);
        assert_eq!(btvm::btf::ftoi(twice).unwrap(), 3);
    }

    #[test]
    fn long_significant_digits_do_not_falsely_underflow_or_overflow() {
        // 2000-digit literal near 10^-160 is well within Float27 subnormal/normal range (> 3^-384),
        // unlike the earlier approximate truncation bug.
        let tiny_2000 = format!("1.{}e-160", "0".repeat(1998) + "5");
        let parsed_tiny = parse_decimal_btf(&tiny_2000, false, FloatFormat::Float27).unwrap();
        let ref_tiny = parse_decimal_btf("1e-160", false, FloatFormat::Float27).unwrap();
        assert!(matches!(parsed_tiny, DecodedFloat::Finite { sign: 1, .. }));
        assert_eq!(parsed_tiny, ref_tiny);

        // 2000-digit literal near 10^173 is finite in Float27 (max finite ~ 3^365 * 0.5 ~ 1.46e174? wait: 3^364 * (3/2) ~ 2.19e173).
        let huge_2000 = format!("1.{}e173", "0".repeat(1998) + "1");
        let parsed_huge = parse_decimal_btf(&huge_2000, false, FloatFormat::Float27).unwrap();
        assert!(matches!(parsed_huge, DecodedFloat::Finite { sign: 1, .. }));
    }
}
