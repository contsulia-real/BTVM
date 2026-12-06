//! Balanced ternary floating point with exact, fixed-width integer arithmetic.
//!
//! Numerical operations take canonical decoded values. Binary instructions
//! use one format for both operands. Use `fcvt` to change the format.

use std::cmp::Ordering;
use std::fmt;

use crate::core::{
    H, M, N, Trit, decode_balanced_int, decode_int_unchecked, encode_int_unchecked,
    encode_shifted_u64, h_bound, pow3,
};

#[cfg(test)]
mod tests;
mod u256;

use u256::{U256, pow3_u256};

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

    fn classify_decoded(self, mantissa: i128, exponent: i32) -> DecodedFloat {
        let (sign, mag) = (mantissa.signum() as i8, mantissa.unsigned_abs());
        match (mag, exponent) {
            (0, 0) => Zero,
            (1, e) if e == self.e_spec() => Inf(sign),
            _ if self.contains_finite(mag, exponent) => Finite {
                sign,
                mag,
                exp: exponent,
            },
            _ => NaN,
        }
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
        self.classify_decoded(mantissa, exponent as i32)
    }

    /// Decodes storage whose trits are already guaranteed valid (`-1 | 0 | 1`).
    pub(crate) fn decode_unchecked(self, trits: &[Trit]) -> DecodedFloat {
        debug_assert_eq!(trits.len(), self.total());
        let (m, e) = trits.split_at(self.precision() as usize);
        let (mantissa, exponent) = match self {
            Float27 => {
                let man = i128::from(
                    decode_int_unchecked(&m[0..9])
                        + 19_683 * decode_int_unchecked(&m[9..18])
                        + 387_420_489 * decode_int_unchecked(&m[18..21]),
                );
                let exp = decode_int_unchecked(&e[0..3]) + 27 * decode_int_unchecked(&e[3..6]);
                (man, exp as i32)
            }
            Float54 => {
                const POW3_36: i128 = pow3(36);
                let man = i128::from(decode_int_unchecked(&m[0..27]))
                    + i128::from(M) * i128::from(decode_int_unchecked(&m[27..36]))
                    + POW3_36 * i128::from(decode_int_unchecked(&m[36..45]));
                let exp = decode_int_unchecked(e) as i32;
                (man, exp)
            }
        };
        self.classify_decoded(mantissa, exponent)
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

pub(crate) fn decode27_unchecked(trits: &[Trit; 27]) -> DecodedFloat {
    Float27.decode_unchecked(trits)
}

pub(crate) fn decode54_unchecked(trits: &[Trit; 54]) -> DecodedFloat {
    Float54.decode_unchecked(trits)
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
            if ea > eb {
                ma = ma * pow3_u256(gap);
            } else if eb > ea {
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
