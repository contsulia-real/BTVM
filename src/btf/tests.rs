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
