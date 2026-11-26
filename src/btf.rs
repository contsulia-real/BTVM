//! Balanced ternary floating point with exact, fixed-width integer arithmetic.
//!
//! Numerical operations take canonical decoded values. Binary instructions
//! use one format for both operands. Use `fcvt` to change the format.

use std::cmp::Ordering;
use std::fmt;
use std::ops::{Add, Mul, Shl, Shr, Sub};

use crate::core::{
    decode_balanced_int, encode_int_unchecked, encode_shifted_u64, h_bound, pow3, Trit, H, N,
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct U256([u64; 4]);

impl U256 {
    const ZERO: Self = Self([0; 4]);
    const ONE: Self = Self([1, 0, 0, 0]);

    fn bits(self) -> usize {
        self.0
            .iter()
            .rposition(|&word| word != 0)
            .map_or(0, |i| i * 64 + (64 - self.0[i].leading_zeros() as usize))
    }

    fn as_u128(self) -> u128 {
        assert_eq!(&self.0[2..], &[0, 0]);
        (u128::from(self.0[1]) << 64) | u128::from(self.0[0])
    }

    fn mul_u64(self, rhs: u64) -> Self {
        let mut carry = 0;
        Self(self.0.map(|word| {
            let product = u128::from(word) * u128::from(rhs) + carry;
            carry = product >> 64;
            product as u64
        }))
    }

    fn div_rem_u64(self, rhs: u64) -> (Self, u64) {
        let mut quotient = self;
        let mut remainder = 0;
        let rhs = u128::from(rhs);
        for word in quotient.0.iter_mut().rev() {
            let dividend = (remainder << 64) | u128::from(*word);
            *word = (dividend / rhs) as u64;
            remainder = dividend % rhs;
        }
        (quotient, remainder as u64)
    }

    fn div_rem(mut self, rhs: Self) -> (Self, Self) {
        assert_ne!(rhs, Self::ZERO);
        if rhs == Self::ONE {
            return (self, Self::ZERO);
        }
        if rhs.bits() <= 64 {
            let (quotient, remainder) = self.div_rem_u64(rhs.0[0]);
            return (quotient, Self::from(u128::from(remainder)));
        }
        let mut quotient = Self::ZERO;
        if let Some(shift) = self.bits().checked_sub(rhs.bits()) {
            let mut divisor = rhs << shift;
            for bit in (0..=shift).rev() {
                if self >= divisor {
                    self = self - divisor;
                    quotient.0[bit / 64] |= 1 << (bit % 64);
                }
                divisor = divisor >> 1;
            }
        }
        (quotient, self)
    }

    fn isqrt(self) -> (Self, Self) {
        let mut root = Self::ZERO;
        let mut remainder = Self::ZERO;
        for pair in (0..self.bits().div_ceil(2)).rev() {
            let digits = (self.0[pair / 32] >> (2 * (pair % 32))) & 3;
            remainder = remainder << 2;
            remainder.0[0] |= digits;
            root = root << 1;
            let trial = (root << 1) + Self::ONE;
            if remainder >= trial {
                remainder = remainder - trial;
                root = root + Self::ONE;
            }
        }
        (root, remainder)
    }

    fn log3(self) -> i32 {
        // 646/1024 is just below log_3(2). With at most 256 bits,
        // the estimate is either exact or one below the ternary order.
        let order = ((self.bits() - 1) * 646 / 1024) as u32;
        (order + u32::from(self >= pow3_u256(order + 1))) as i32
    }
}

impl From<u128> for U256 {
    fn from(value: u128) -> Self {
        Self([value as u64, (value >> 64) as u64, 0, 0])
    }
}

impl Ord for U256 {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.iter().rev().cmp(other.0.iter().rev())
    }
}

impl PartialOrd for U256 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Add for U256 {
    type Output = Self;

    fn add(self, rhs: Self) -> Self {
        let mut carry = 0;
        Self(std::array::from_fn(|i| {
            let sum = u128::from(self.0[i]) + u128::from(rhs.0[i]) + carry;
            carry = sum >> 64;
            sum as u64
        }))
    }
}

impl Sub for U256 {
    type Output = Self;

    fn sub(self, rhs: Self) -> Self {
        let mut borrow = false;
        Self(std::array::from_fn(|i| {
            let (word, first) = self.0[i].overflowing_sub(rhs.0[i]);
            let (word, second) = word.overflowing_sub(u64::from(borrow));
            borrow = first || second;
            word
        }))
    }
}

impl Mul for U256 {
    type Output = Self;

    fn mul(self, rhs: Self) -> Self {
        let mut product = Self::ZERO;
        for (i, &word) in self.0.iter().enumerate() {
            let mut carry = 0;
            for (j, &other) in rhs.0[..4 - i].iter().enumerate() {
                let sum =
                    u128::from(word) * u128::from(other) + u128::from(product.0[i + j]) + carry;
                product.0[i + j] = sum as u64;
                carry = sum >> 64;
            }
        }
        product
    }
}

impl Shl<usize> for U256 {
    type Output = Self;

    fn shl(self, shift: usize) -> Self {
        let (words, bits) = (shift / 64, shift % 64);
        let mut out = Self::ZERO;
        for i in words..4 {
            out.0[i] = self.0[i - words] << bits;
            if bits != 0 && i > words {
                out.0[i] |= self.0[i - words - 1] >> (64 - bits);
            }
        }
        out
    }
}

impl Shr<usize> for U256 {
    type Output = Self;

    fn shr(self, shift: usize) -> Self {
        let (words, bits) = (shift / 64, shift % 64);
        let mut out = Self::ZERO;
        for i in words..4 {
            out.0[i - words] = self.0[i] >> bits;
            if bits != 0 && i < 3 {
                out.0[i - words] |= self.0[i + 1] << (64 - bits);
            }
        }
        out
    }
}

fn pow3_u256(mut n: u32) -> U256 {
    assert!(n <= 161, "power of three exceeds U256");
    let mut power = U256::ONE;
    while n >= 40 {
        power = power.mul_u64(pow3(40) as u64);
        n -= 40;
    }
    power.mul_u64(3u64.pow(n))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FloatFormat {
    Float27,
    Float54,
}

impl FloatFormat {
    pub const fn total(self) -> usize {
        (self.precision() + self.exponent_width()) as usize
    }

    pub const fn precision(self) -> u32 {
        match self {
            Self::Float27 => 21,
            Self::Float54 => 45,
        }
    }

    pub const fn exponent_width(self) -> u32 {
        match self {
            Self::Float27 => 6,
            Self::Float54 => 9,
        }
    }

    pub const fn e_spec(self) -> i32 {
        -self.e_max()
    }

    pub const fn e_min(self) -> i32 {
        self.e_spec() + 1
    }

    pub const fn e_max(self) -> i32 {
        h_bound(self.exponent_width()) as i32
    }

    const fn fractional_trits(self) -> i32 {
        self.precision() as i32 - 1
    }

    const fn max_mag(self) -> u128 {
        h_bound(self.precision()) as u128
    }

    const fn min_normal(self) -> u128 {
        h_bound(self.precision() - 1) as u128 + 1
    }

    fn contains_finite(self, mag: u128, exp: i32) -> bool {
        (self.e_min()..=self.e_max()).contains(&exp)
            && (1..=self.max_mag()).contains(&mag)
            && (exp == self.e_min() || mag >= self.min_normal())
    }

    /// Decodes low-trit-first storage. Invalid fields or widths yield NaN.
    pub fn decode(self, trits: &[Trit]) -> DecodedFloat {
        if trits.len() != self.total() {
            return NaN;
        }
        let (mantissa, exponent) = trits.split_at(self.precision() as usize);
        let (Ok(mantissa), Ok(exponent)) =
            (decode_balanced_int(mantissa), decode_balanced_int(exponent))
        else {
            return NaN;
        };
        let (sign, mag, exp) = (
            mantissa.signum() as i8,
            mantissa.unsigned_abs(),
            exponent as i32,
        );
        match (mag, exp) {
            (0, 0) => Zero,
            (1, e) if e == self.e_spec() => Inf(sign),
            _ if self.contains_finite(mag, exp) => Finite { sign, mag, exp },
            _ => NaN,
        }
    }

    /// Encodes a canonical value. Returns false for a destination of the
    /// wrong width, leaving it untouched. Invalid values encode as quiet NaN.
    pub fn encode_into(self, value: DecodedFloat, trits: &mut [Trit]) -> bool {
        if trits.len() != self.total() {
            return false;
        }
        let (mantissa, exponent) = match value {
            Zero => (0, 0),
            Inf(sign @ (-1 | 1)) => (i128::from(sign), self.e_spec()),
            Finite {
                sign: sign @ (-1 | 1),
                mag,
                exp,
            } if self.contains_finite(mag, exp) => (i128::from(sign) * mag as i128, exp),
            _ => (0, self.e_spec()),
        };
        let (m, e) = trits.split_at_mut(self.precision() as usize);
        match self {
            Float27 => encode_int_unchecked(mantissa as i64, m),
            Float54 => {
                const LOW_WIDTH: usize = 20;
                const RADIX: u128 = pow3(LOW_WIDTH as u32) as u128;
                // Bias the entire field before splitting so neither chunk needs a carry.
                let shifted = (mantissa + h_bound(45)) as u128;
                let upper = shifted / RADIX;
                let (low, high) = m.split_at_mut(LOW_WIDTH);
                encode_shifted_u64((shifted - upper * RADIX) as u64, low);
                encode_shifted_u64(upper as u64, high);
            }
        }
        encode_int_unchecked(i64::from(exponent), e);
        true
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecodedFloat {
    Zero,
    Finite { sign: i8, mag: u128, exp: i32 },
    Inf(i8),
    NaN,
}

use DecodedFloat::{Finite, Inf, NaN, Zero};
use FloatFormat::{Float27, Float54};

pub fn decode27(trits: &[Trit; 27]) -> DecodedFloat {
    Float27.decode(trits)
}

pub fn decode54(trits: &[Trit; 54]) -> DecodedFloat {
    Float54.decode(trits)
}

pub fn encode27(value: DecodedFloat) -> [Trit; 27] {
    let mut trits = [0; 27];
    Float27.encode_into(value, &mut trits);
    trits
}

pub fn encode54(value: DecodedFloat) -> [Trit; 54] {
    let mut trits = [0; 54];
    Float54.encode_into(value, &mut trits);
    trits
}

// The initial exponent is the ternary order of the exact magnitude, clamped
// to e_min. q is its floor in those units. Compare with the doubled midpoint
// in the original units so both rational and square-root inputs stay exact.
fn round(
    sign: i8,
    mut q: u128,
    mut exp: i32,
    format: FloatFormat,
    compare_midpoint: impl FnOnce(u128) -> Ordering,
) -> DecodedFloat {
    let max = format.max_mag();
    let midpoint_factor = if q >= max + 2 {
        q /= 3;
        exp += 1;
        3
    } else {
        1
    };
    if exp > format.e_max() {
        return Inf(sign);
    }

    let midpoint = if q < max { 2 * q + 1 } else { 2 * (max + 1) };
    let round_up = compare_midpoint(midpoint * midpoint_factor) == Ordering::Greater;
    let (mag, exp) = match (q < max, round_up) {
        (true, _) => (q + u128::from(round_up), exp),
        (false, false) => (max, exp),
        (false, true) => (format.min_normal(), exp + 1),
    };
    if exp > format.e_max() {
        Inf(sign)
    } else if mag == 0 {
        Zero
    } else {
        Finite { sign, mag, exp }
    }
}

fn round_scaled(
    sign: i8,
    mut num: U256,
    mut den: U256,
    scale: i32,
    format: FloatFormat,
) -> DecodedFloat {
    if num == U256::ZERO {
        return Zero;
    }

    // The input significands are at most 90T after multiplication or
    // addition. Here the exact power comparison aligns their ternary orders.
    let log_diff = num.log3() - den.log3();
    let power = pow3_u256(log_diff.unsigned_abs());
    let below_power = if log_diff >= 0 {
        num < den * power
    } else {
        num * power < den
    };
    let order = scale + log_diff - i32::from(below_power);
    if order > format.e_max() {
        return Inf(sign);
    }
    if order < format.e_min() - format.precision() as i32 {
        return Zero;
    }

    let exp = order.max(format.e_min());
    let shift = scale - exp + format.fractional_trits();
    if shift >= 0 {
        num = num * pow3_u256(shift as u32);
    } else {
        den = den * pow3_u256(shift.unsigned_abs());
    }

    let (q, rem) = num.div_rem(den);
    let q = q.as_u128();
    round(sign, q, exp, format, |midpoint| {
        // Compare 2 * (q + rem/den) with the doubled midpoint.
        // For ordinary gaps with no exponent change this is 2*rem vs den.
        match midpoint.checked_sub(2 * q) {
            Some(distance) => (rem << 1).cmp(&den.mul_u64(distance as u64)),
            None => Ordering::Greater,
        }
    })
}

pub fn fadd(a: DecodedFloat, b: DecodedFloat, format: FloatFormat) -> DecodedFloat {
    match (a, b) {
        (NaN, _) | (_, NaN) => NaN,
        (Inf(a), Inf(b)) if a != b => NaN,
        (Inf(sign), _) | (_, Inf(sign)) => Inf(sign),
        (Zero, value) | (value, Zero) => value,
        (
            Finite {
                sign: sa,
                mag: ma,
                exp: ea,
            },
            Finite {
                sign: sb,
                mag: mb,
                exp: eb,
            },
        ) => {
            let gap = ea.abs_diff(eb);
            if gap > format.precision() {
                // The smaller term is below 1/6 of the larger operand's
                // quantum. Even the shorter gap below a normal boundary
                // has its midpoint 1/3 of that quantum away.
                return if ea > eb { a } else { b };
            }
            let mut ma = U256::from(ma);
            let mut mb = U256::from(mb);
            if ea >= eb {
                ma = ma * pow3_u256(gap);
            } else {
                mb = mb * pow3_u256(gap);
            }
            let (sign, mag) = if sa == sb {
                (sa, ma + mb)
            } else if ma >= mb {
                (sa, ma - mb)
            } else {
                (sb, mb - ma)
            };
            round_scaled(
                sign,
                mag,
                U256::ONE,
                ea.min(eb) - format.fractional_trits(),
                format,
            )
        }
    }
}

pub fn fsub(a: DecodedFloat, b: DecodedFloat, format: FloatFormat) -> DecodedFloat {
    fadd(a, fneg(b), format)
}

pub fn fmul(a: DecodedFloat, b: DecodedFloat, format: FloatFormat) -> DecodedFloat {
    match (a, b) {
        (NaN, _) | (_, NaN) | (Zero, Inf(_)) | (Inf(_), Zero) => NaN,
        (Zero, _) | (_, Zero) => Zero,
        (Inf(a), Inf(b) | Finite { sign: b, .. }) | (Finite { sign: a, .. }, Inf(b)) => Inf(a * b),
        (
            Finite {
                sign: sa,
                mag: ma,
                exp: ea,
            },
            Finite {
                sign: sb,
                mag: mb,
                exp: eb,
            },
        ) => round_scaled(
            sa * sb,
            U256::from(ma) * U256::from(mb),
            U256::ONE,
            ea + eb - 2 * format.fractional_trits(),
            format,
        ),
    }
}

pub fn fdiv(a: DecodedFloat, b: DecodedFloat, format: FloatFormat) -> DecodedFloat {
    match (a, b) {
        (NaN, _) | (_, NaN) | (Zero, Zero) | (Inf(_), Inf(_)) => NaN,
        (Zero, _) | (_, Inf(_)) => Zero,
        (Inf(sign) | Finite { sign, .. }, Zero) => Inf(sign),
        (Inf(a), Finite { sign: b, .. }) => Inf(a * b),
        (
            Finite {
                sign: sa,
                mag: ma,
                exp: ea,
            },
            Finite {
                sign: sb,
                mag: mb,
                exp: eb,
            },
        ) => round_scaled(sa * sb, U256::from(ma), U256::from(mb), ea - eb, format),
    }
}

pub fn fneg(a: DecodedFloat) -> DecodedFloat {
    match a {
        Inf(sign) => Inf(-sign),
        Finite { sign, mag, exp } => Finite {
            sign: -sign,
            mag,
            exp,
        },
        Zero | NaN => a,
    }
}

pub fn fabs(a: DecodedFloat) -> DecodedFloat {
    match a {
        Inf(sign) => Inf(sign.abs()),
        Finite { sign, mag, exp } => Finite {
            sign: sign.abs(),
            mag,
            exp,
        },
        Zero | NaN => a,
    }
}

pub fn fsqrt(a: DecodedFloat, format: FloatFormat) -> DecodedFloat {
    match a {
        Zero | Inf(1) => a,
        Finite { sign: 1, mag, exp } => {
            let mag = U256::from(mag);
            let scale = exp - format.fractional_trits();
            // Even the square root of the smallest subnormal is normal
            // in both supported formats. The radicand's scaling is integral.
            let exp = (mag.log3() + scale).div_euclid(2);
            let shift = scale - 2 * (exp - format.fractional_trits());
            let radicand = mag * pow3_u256(shift as u32);
            let (root, _) = radicand.isqrt();
            round(1, root.as_u128(), exp, format, |midpoint| {
                let midpoint = U256::from(midpoint);
                (radicand << 2).cmp(&(midpoint * midpoint))
            })
        }
        _ => NaN,
    }
}

/// Compares two decoded values in the same format.
pub fn fcmp(a: DecodedFloat, b: DecodedFloat) -> (Trit, Trit) {
    let key = |value| match value {
        Inf(sign) => (3 * sign, 0, 0),
        Finite { sign, mag, exp } => (sign, i32::from(sign) * exp, i128::from(sign) * mag as i128),
        Zero | NaN => (0, 0, 0),
    };
    if a == NaN || b == NaN {
        (0, -1)
    } else {
        (key(a).cmp(&key(b)) as Trit, 1)
    }
}

// Canonical finite field pairs are disjoint between formats. A Float54
// normal mantissa exceeds H(21), and its subnormals use exponent -9840.
fn finite_format(mag: u128, exp: i32) -> Option<FloatFormat> {
    [Float27, Float54]
        .into_iter()
        .find(|&format| format.contains_finite(mag, exp))
}

pub fn fclass(a: DecodedFloat) -> i8 {
    match a {
        Inf(sign) => 3 * sign,
        Zero => 0,
        NaN => 4,
        Finite { sign, mag, exp } => match finite_format(mag, exp) {
            Some(format) if mag >= format.min_normal() => 2 * sign,
            Some(_) => sign,
            None => 4,
        },
    }
}

pub fn itof(val: i64, format: FloatFormat) -> DecodedFloat {
    round_scaled(
        val.signum() as i8,
        U256::from(u128::from(val.unsigned_abs())),
        U256::ONE,
        0,
        format,
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FloatConvError;

impl fmt::Display for FloatConvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("value cannot be converted to a 27-trit integer")
    }
}

impl std::error::Error for FloatConvError {}

pub fn ftoi(a: DecodedFloat) -> Result<i64, FloatConvError> {
    let Finite { sign, mag, exp } = a else {
        return if a == Zero {
            Ok(0)
        } else {
            Err(FloatConvError)
        };
    };
    let format = finite_format(mag, exp).ok_or(FloatConvError)?;
    let scale = exp - format.fractional_trits();
    let truncated = if scale >= N as i32 {
        return Err(FloatConvError);
    } else if scale <= -(format.precision() as i32) {
        0
    } else if scale < 0 {
        mag / pow3(scale.unsigned_abs()) as u128
    } else {
        mag * pow3(scale as u32) as u128
    };
    if truncated > H as u128 {
        return Err(FloatConvError);
    }
    Ok(i64::from(sign) * truncated as i64)
}

pub fn fcvt(a: DecodedFloat, from: FloatFormat, to: FloatFormat) -> DecodedFloat {
    match a {
        Finite { sign, mag, exp } if from != to => round_scaled(
            sign,
            U256::from(mag),
            U256::ONE,
            exp - from.fractional_trits(),
            to,
        ),
        _ => a,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::encode_balanced_into;

    const FORMATS: [FloatFormat; 2] = [Float27, Float54];

    fn finite(sign: i8, mag: u128, exp: i32) -> DecodedFloat {
        Finite { sign, mag, exp }
    }

    fn raw(format: FloatFormat, mag: i128, exp: i32) -> [Trit; 54] {
        let mut trits = [0; 54];
        let (m, e) = trits[..format.total()].split_at_mut(format.precision() as usize);
        encode_balanced_into(mag, m).unwrap();
        encode_balanced_into(i128::from(exp), e).unwrap();
        trits
    }

    fn rational(sign: i8, num: u128, den: u128, exp: i32, format: FloatFormat) -> DecodedFloat {
        round_scaled(
            sign,
            U256::from(num),
            U256::from(den),
            exp - format.fractional_trits(),
            format,
        )
    }

    #[test]
    fn float54_chunked_mantissa_matches_wide_encoding() {
        const H45: i128 = h_bound(45);
        const RADIX: i128 = pow3(20);
        let exp = Float54.e_min();
        for mantissa in [-H45, -H45 + RADIX - 1, -H45 + RADIX, H45 - RADIX, H45] {
            let value = finite(mantissa.signum() as i8, mantissa.unsigned_abs(), exp);
            assert_eq!(encode54(value), raw(Float54, mantissa, exp));
        }
    }

    #[test]
    fn u256_arithmetic_across_limbs() {
        let max = U256([u64::MAX; 4]);
        let top = U256::ONE << 255;
        assert_eq!(max + U256::ONE, U256::ZERO);
        assert_eq!(U256::ZERO - U256::ONE, max);
        for bit in [0, 63, 64, 65, 127, 128, 129, 191, 192, 193, 255] {
            let shifted = U256::ONE << bit;
            assert_eq!(shifted.bits(), bit + 1);
            assert_eq!(shifted >> bit, U256::ONE);
        }
        assert_eq!(top << 1, U256::ZERO);
        assert_eq!(max >> 256, U256::ZERO);
        assert_eq!(max * max, U256::ONE);
        for (trits, bits) in [
            (90, 143),
            (92, 146),
            (93, 148),
            (94, 149),
            (100, 159),
            (160, 254),
        ] {
            let power = pow3_u256(trits);
            assert_eq!(power.bits(), bits);
            assert_eq!(power.log3(), trits as i32);
            assert_eq!((power - U256::ONE).log3(), trits as i32 - 1);
            assert_eq!(pow3_u256(trits / 2) * pow3_u256(trits.div_ceil(2)), power);
        }
        assert!((pow3_u256(160)) < (U256::ONE << 254));
        assert!((U256::ONE << 254) < max);
        assert_eq!(pow3_u256(94).mul_u64(2).bits(), 150);
        assert_eq!(max.log3(), 161);

        let divisor = pow3_u256(45);
        let quotient = pow3_u256(55);
        let remainder = divisor - U256::ONE;
        let value = quotient * divisor + remainder;
        assert_eq!(value.div_rem(divisor), (quotient, remainder));
        assert_eq!(remainder.div_rem(divisor), (U256::ZERO, remainder));
        assert_eq!(value.mul_u64(7).div_rem_u64(7), (value, 0));
        assert_eq!((value.mul_u64(7) + U256::ONE).div_rem_u64(7), (value, 1));
        assert_eq!(max.div_rem(top), (U256::ONE, top - U256::ONE));
    }

    #[test]
    fn u256_square_root_identity_and_remainder_bounds() {
        for value in [
            U256::ZERO,
            U256::ONE,
            U256::from(2),
            pow3_u256(90) - U256::ONE,
            pow3_u256(90),
            pow3_u256(94) + U256::ONE,
            pow3_u256(100).mul_u64(2),
            U256([u64::MAX; 4]),
        ] {
            let (root, remainder) = value.isqrt();
            assert_eq!(root * root + remainder, value);
            assert!(remainder < (root << 1) + U256::ONE);
        }
        assert_eq!(pow3_u256(90).isqrt(), (pow3_u256(45), U256::ZERO));
    }

    #[test]
    fn canonical_codecs_and_classification() {
        assert_eq!(
            (
                Float27.total(),
                Float27.precision(),
                Float27.exponent_width()
            ),
            (27, 21, 6)
        );
        assert_eq!(
            (
                Float54.total(),
                Float54.precision(),
                Float54.exponent_width()
            ),
            (54, 45, 9)
        );
        assert_eq!(
            (Float27.e_spec(), Float27.e_min(), Float27.e_max()),
            (-364, -363, 364)
        );
        assert_eq!(
            (Float54.e_spec(), Float54.e_min(), Float54.e_max()),
            (-9841, -9840, 9841)
        );
        assert_eq!(encode27(Zero), [0; 27]);
        assert_eq!(encode54(Zero), [0; 54]);
        for format in FORMATS {
            let max = format.max_mag();
            let sub = format.min_normal() - 1;
            for (value, m, e, class) in [
                (Inf(-1), -1, format.e_spec(), -3),
                (
                    finite(-1, max, format.e_max()),
                    -(max as i128),
                    format.e_max(),
                    -2,
                ),
                (
                    finite(-1, sub, format.e_min()),
                    -(sub as i128),
                    format.e_min(),
                    -1,
                ),
                (Zero, 0, 0, 0),
                (finite(1, 1, format.e_min()), 1, format.e_min(), 1),
                (
                    finite(1, sub + 1, format.e_min()),
                    sub as i128 + 1,
                    format.e_min(),
                    2,
                ),
                (Inf(1), 1, format.e_spec(), 3),
                (NaN, 0, format.e_spec(), 4),
            ] {
                let expected = raw(format, m, e);
                let encoded = match format {
                    Float27 => {
                        let trits = encode27(value);
                        assert_eq!(decode27(&trits), value);
                        let mut extended = [0; 54];
                        extended[..27].copy_from_slice(&trits);
                        extended
                    }
                    Float54 => {
                        let trits = encode54(value);
                        assert_eq!(decode54(&trits), value);
                        trits
                    }
                };
                assert_eq!(encoded, expected);
                assert_eq!(fclass(value), class);
                assert_eq!(fneg(fneg(value)), value);
                assert_eq!(fabs(value), if class < 0 { fneg(value) } else { value });
            }
            let mut wrong_width = [1; 9];
            assert!(!format.encode_into(Zero, &mut wrong_width));
            assert_eq!(wrong_width, [1; 9]);
            assert_eq!(format.decode(&wrong_width), NaN);
        }
    }

    #[test]
    fn noncanonical_inputs_propagate_as_quiet_nan() {
        for format in FORMATS {
            let one = itof(1, format);
            for (m, e) in [
                (0, format.e_spec()),
                (2, format.e_spec()),
                (-(format.max_mag() as i128), format.e_spec()),
                (0, format.e_min()),
                (0, 1),
                (1, 0),
                (-(format.min_normal() as i128 - 1), format.e_min() + 1),
            ] {
                let trits = raw(format, m, e);
                let decoded = format.decode(&trits[..format.total()]);
                assert_eq!(decoded, NaN);
                assert_eq!(fclass(decoded), 4);
                assert_eq!(fcmp(decoded, one), (0, -1));
                assert_eq!(fcmp(one, decoded), (0, -1));
                assert_eq!(fneg(decoded), NaN);
                assert_eq!(fabs(decoded), NaN);
                assert_eq!(fadd(decoded, one, format), NaN);
                assert_eq!(fsub(one, decoded, format), NaN);
                assert_eq!(fmul(decoded, Zero, format), NaN);
                assert_eq!(fdiv(decoded, Inf(1), format), NaN);
                assert_eq!(fsqrt(decoded, format), NaN);
                assert_eq!(ftoi(decoded), Err(FloatConvError));
                let mut out = [0; 54];
                assert!(format.encode_into(fneg(decoded), &mut out[..format.total()]));
                assert_eq!(out, raw(format, 0, format.e_spec()));
            }
            let mut invalid = raw(format, 0, 0);
            invalid[0] = 2;
            assert_eq!(format.decode(&invalid[..format.total()]), NaN);
            assert!(format.encode_into(finite(1, 1, 0), &mut invalid[..format.total()]));
            assert_eq!(invalid, raw(format, 0, format.e_spec()));
        }
    }

    #[test]
    fn comparison_orders_signed_values_and_exponent_neighbors() {
        for format in FORMATS {
            let ordered = [
                Inf(-1),
                finite(-1, format.min_normal(), 1),
                finite(-1, format.max_mag(), 0),
                finite(-1, 1, format.e_min()),
                Zero,
                finite(1, 1, format.e_min()),
                finite(1, format.max_mag(), 0),
                finite(1, format.min_normal(), 1),
                Inf(1),
            ];
            for (i, &a) in ordered.iter().enumerate() {
                for (j, &b) in ordered.iter().enumerate() {
                    assert_eq!(fcmp(a, b), (i.cmp(&j) as Trit, 1));
                }
            }
        }
    }

    #[test]
    fn ordinary_midpoints_and_gradual_underflow() {
        for format in FORMATS {
            let e_min = format.e_min();
            let den = 2 * pow3(9) as u128;
            for sign in [-1, 1] {
                for (k, exp) in [
                    (format.min_normal(), 0),
                    (format.max_mag() - 1, 0),
                    (format.min_normal() - 1, e_min),
                    (1, e_min),
                ] {
                    let midpoint = k * den + den / 2;
                    assert_eq!(
                        rational(sign, midpoint - 1, den, exp, format),
                        finite(sign, k, exp)
                    );
                    assert_eq!(
                        rational(sign, midpoint, den, exp, format),
                        finite(sign, k, exp)
                    );
                    assert_eq!(
                        rational(sign, midpoint + 1, den, exp, format),
                        finite(sign, k + 1, exp)
                    );
                }
                // The input scale is nine trits below the minimum quantum.
                let half = den / 2 * pow3(9) as u128;
                assert_eq!(rational(sign, half - 1, den, e_min - 9, format), Zero);
                assert_eq!(rational(sign, half, den, e_min - 9, format), Zero);
                assert_eq!(
                    rational(sign, half + 1, den, e_min - 9, format),
                    finite(sign, 1, e_min)
                );
                assert_eq!(rational(sign, 1, 1, e_min - 1000, format), Zero);
            }
        }
    }

    #[test]
    fn exponent_boundary_midpoint_and_overflow() {
        for format in FORMATS {
            let max = format.max_mag();
            let den = pow3(12) as u128;
            for sign in [-1, 1] {
                for exp in [format.e_min(), 0, format.e_max()] {
                    let midpoint = (max + 1) * den;
                    let upper = if exp == format.e_max() {
                        Inf(sign)
                    } else {
                        finite(sign, format.min_normal(), exp + 1)
                    };
                    for num in [max * den + 2 * den / 3, midpoint - 1, midpoint] {
                        assert_eq!(
                            rational(sign, num, den, exp, format),
                            finite(sign, max, exp)
                        );
                    }
                    assert_eq!(rational(sign, midpoint + 1, den, exp, format), upper);
                    assert_eq!(rational(sign, (max + 2) * den, den, exp, format), upper);
                }
            }
        }
    }

    #[test]
    fn add_subtract_align_and_cancel_exactly() {
        for format in FORMATS {
            let tiny = finite(1, 1, format.e_min());
            let shift = format.fractional_trits();
            let trit = pow3(shift as u32) as u128;
            let max = finite(1, format.max_mag(), 0);
            assert_eq!(fadd(max, finite(1, trit - 1, -shift), format), max);
            assert_eq!(fadd(max, finite(1, trit, -shift), format), max);
            let next = finite(1, format.min_normal(), 1);
            assert_eq!(fadd(max, finite(1, trit + 1, -shift), format), next);
            assert_eq!(
                fsub(next, max, format),
                finite(1, 2 * (trit / 3), 1 - shift)
            );
            assert_eq!(fadd(next, fneg(next), format), Zero);
            assert_eq!(fsub(next, next, format), Zero);
            assert_eq!(fadd(tiny, tiny, format), finite(1, 2, format.e_min()));

            let hi = finite(1, format.min_normal(), format.e_max());
            assert_eq!(fadd(hi, tiny, format), hi);
            assert_eq!(fsub(hi, tiny, format), hi);
            let p = format.precision() as i32;
            let lo = finite(1, format.max_mag(), format.e_max() - p);
            assert_eq!(
                fsub(hi, lo, format),
                finite(1, format.max_mag(), format.e_max() - 1)
            );
            let below_midpoint = finite(1, format.max_mag(), format.e_max() - p - 1);
            assert_eq!(fsub(hi, below_midpoint, format), hi);
        }
    }

    #[test]
    fn multiplication_and_division_keep_full_precision() {
        for format in FORMATS {
            let one = itof(1, format);
            let two = itof(2, format);
            let three = itof(3, format);
            let max = finite(1, format.max_mag(), 0);
            let normal_units = pow3(format.fractional_trits() as u32) as u128;
            assert_eq!(
                fmul(max, max, format),
                finite(1, 3 * (normal_units - 1) / 4, 1)
            );
            assert_eq!(fmul(fneg(two), three, format), itof(-6, format));
            assert_eq!(fdiv(max, max, format), one);
            assert_eq!(fdiv(one, two, format), finite(1, format.max_mag(), -1));
            assert_eq!(
                fdiv(fneg(one), two, format),
                finite(-1, format.max_mag(), -1)
            );
            assert_eq!(fdiv(one, three, format), finite(1, normal_units, -1));

            let min_sub = finite(1, 1, format.e_min());
            let max_finite = finite(1, format.max_mag(), format.e_max());
            assert_eq!(fdiv(min_sub, two, format), Zero);
            assert_eq!(fdiv(fadd(min_sub, min_sub, format), three, format), min_sub);
            assert_eq!(fmul(min_sub, min_sub, format), Zero);
            assert_eq!(fmul(max_finite, two, format), Inf(1));
            assert_eq!(fdiv(fneg(max_finite), min_sub, format), Inf(-1));
        }
    }

    #[test]
    fn infinity_zero_and_sign_propagation() {
        for format in FORMATS {
            let a = itof(2, format);
            assert_eq!(fadd(Zero, a, format), a);
            assert_eq!(fadd(Inf(1), Inf(-1), format), NaN);
            assert_eq!(fsub(Inf(1), Inf(1), format), NaN);
            assert_eq!(fsub(a, Inf(1), format), Inf(-1));
            assert_eq!(fadd(Inf(-1), Inf(-1), format), Inf(-1));
            assert_eq!(fmul(Zero, Inf(-1), format), NaN);
            assert_eq!(fmul(Inf(1), Zero, format), NaN);
            assert_eq!(fmul(Inf(-1), Inf(-1), format), Inf(1));
            assert_eq!(fmul(fneg(a), Inf(1), format), Inf(-1));
            assert_eq!(fmul(a, Zero, format), Zero);
            assert_eq!(fdiv(Zero, Zero, format), NaN);
            assert_eq!(fdiv(Inf(-1), Inf(1), format), NaN);
            assert_eq!(fdiv(Zero, Inf(-1), format), Zero);
            assert_eq!(fdiv(a, Inf(-1), format), Zero);
            assert_eq!(fdiv(Zero, fneg(a), format), Zero);
            assert_eq!(fdiv(a, Zero, format), Inf(1));
            assert_eq!(fdiv(fneg(a), Zero, format), Inf(-1));
            assert_eq!(fdiv(Inf(-1), Zero, format), Inf(-1));
            assert_eq!(fdiv(Inf(-1), fneg(a), format), Inf(1));
            assert_eq!(fsqrt(Zero, format), Zero);
            assert_eq!(fsqrt(Inf(1), format), Inf(1));
            assert_eq!(fsqrt(Inf(-1), format), NaN);
            assert_eq!(fsqrt(fneg(a), format), NaN);
        }
    }

    #[test]
    fn sqrt_matches_exact_squares_and_irrational_midpoint_bounds() {
        for format in FORMATS {
            for n in [1, 2, 3, 7, 64] {
                assert_eq!(fsqrt(itof(n * n, format), format), itof(n, format));
            }
            for (n, exp, mag) in match format {
                Float27 => [(2, 0, 4_931_057_789), (3, 1, 2_013_095_913)],
                Float54 => [
                    (2, 0, 1_392_676_365_698_451_567_485),
                    (3, 1, 568_557_745_465_818_567_888),
                ],
            } {
                assert_eq!(fsqrt(itof(n, format), format), finite(1, mag, exp));
                let units = pow3_u256((format.fractional_trits() - exp) as u32);
                let four_x = (units * units).mul_u64(4 * n as u64);
                let lo = U256::from(2 * mag - 1);
                let hi = U256::from(2 * mag + 1);
                assert!(lo * lo < four_x && four_x <= hi * hi);
            }
            let min_exp = format.e_min() - format.fractional_trits();
            let shift = min_exp / 2;
            let root = finite(1, pow3(format.fractional_trits() as u32) as u128, shift);
            // Select the smallest subnormal with an even power of three.
            let exact_square = finite(1, if min_exp % 2 == 0 { 1 } else { 3 }, format.e_min());
            assert_eq!(fsqrt(exact_square, format), root);
            assert_eq!(fclass(fsqrt(finite(1, 1, format.e_min()), format)), 2);

            // The square of the output exponent midpoint is strictly
            // between these adjacent inputs at exponent 1.
            let units = pow3(format.fractional_trits() as u32) as u128;
            let below = 3 * (units - 1) / 4 + 1;
            assert_eq!(
                fsqrt(finite(1, below, 1), format),
                finite(1, format.max_mag(), 0)
            );
            assert_eq!(
                fsqrt(finite(1, below + 1, 1), format),
                finite(1, format.min_normal(), 1)
            );
        }
    }

    #[test]
    fn integer_conversions_respect_balanced_limits_and_truncation() {
        assert_eq!(ftoi(Zero), Ok(0));
        for sign in [-1, 1] {
            let s = i64::from(sign);
            for val in [0, 1, 2, H - 1, H] {
                assert_eq!(ftoi(itof(s * val, Float54)), Ok(s * val));
            }
            // Int27 H lands just below the exponent boundary midpoint.
            assert_eq!(itof(s * H, Float27), finite(sign, Float27.max_mag(), 26));
            assert_eq!(
                ftoi(itof(s * H, Float27)),
                Ok(s * (H - (pow3(6) as i64 - 1) / 2))
            );
            let almost = rational(sign, H as u128 * 1000 + 999, 1000, 44, Float54);
            assert_eq!(ftoi(almost), Ok(s * H));
            assert_eq!(ftoi(itof(s * (H + 1), Float54)), Err(FloatConvError));
            assert_eq!(ftoi(Inf(sign)), Err(FloatConvError));
            for format in FORMATS {
                assert_eq!(ftoi(finite(sign, 1, format.e_min())), Ok(0));
                assert_eq!(
                    ftoi(finite(sign, format.max_mag(), format.e_max())),
                    Err(FloatConvError)
                );
            }
        }
    }

    #[test]
    fn format_conversion_widens_exactly_and_rounds_on_narrowing() {
        for a in [Zero, Inf(-1), Inf(1), NaN] {
            assert_eq!(fcvt(a, Float27, Float54), a);
            assert_eq!(fcvt(a, Float54, Float27), a);
        }
        for sign in [-1, 1] {
            for a in [
                finite(sign, 1, Float27.e_min()),
                finite(sign, Float27.min_normal() - 1, Float27.e_min()),
                finite(sign, Float27.min_normal(), Float27.e_min()),
                finite(sign, Float27.max_mag(), Float27.e_max()),
            ] {
                let wide = fcvt(a, Float27, Float54);
                assert_eq!(fclass(wide), 2 * sign);
                assert_eq!(fcvt(wide, Float54, Float27), a);
                assert_eq!(fcvt(wide, Float54, Float54), wide);
            }
            for (trits, expected) in [(1, Zero), (2, finite(sign, 1, Float27.e_min()))] {
                let wide = rational(sign, trits, 3, Float27.e_min() + 24, Float54);
                assert_eq!(fcvt(wide, Float54, Float27), expected);
            }
            let max = Float27.max_mag();
            let exp = Float27.e_max();
            let at_midpoint = rational(sign, max + 1, 1, exp + 24, Float54);
            assert_eq!(fcvt(at_midpoint, Float54, Float27), finite(sign, max, exp));
            let above_midpoint = rational(sign, 3 * (max + 1) + 1, 3, exp + 24, Float54);
            assert_eq!(fcvt(above_midpoint, Float54, Float27), Inf(sign));
        }
    }
}
