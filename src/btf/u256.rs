use std::cmp::Ordering;
use std::ops::{Add, Mul, Shl, Shr, Sub};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct U256(pub(super) [u64; 4]);

const fn mul_u64_const(a: U256, rhs: u64) -> U256 {
    let mut out = [0u64; 4];
    let mut carry = 0u128;
    let mut i = 0;
    while i < 4 {
        let product = (a.0[i] as u128) * (rhs as u128) + carry;
        out[i] = product as u64;
        carry = product >> 64;
        i += 1;
    }
    U256(out)
}

const POW3_TABLE: [U256; 162] = {
    let mut table = [U256::ZERO; 162];
    table[0] = U256::ONE;
    let mut i = 1;
    while i < 162 {
        table[i] = mul_u64_const(table[i - 1], 3);
        i += 1;
    }
    table
};

impl U256 {
    pub(super) const ZERO: Self = Self([0; 4]);
    pub(super) const ONE: Self = Self([1, 0, 0, 0]);

    pub(super) fn bits(self) -> usize {
        self.0
            .iter()
            .rposition(|&word| word != 0)
            .map_or(0, |i| i * 64 + (64 - self.0[i].leading_zeros() as usize))
    }

    pub(super) fn as_u128(self) -> u128 {
        assert_eq!(&self.0[2..], &[0, 0]);
        (u128::from(self.0[1]) << 64) | u128::from(self.0[0])
    }

    pub(super) fn mul_u64(self, rhs: u64) -> Self {
        let mut carry = 0;
        Self(self.0.map(|word| {
            let product = u128::from(word) * u128::from(rhs) + carry;
            carry = product >> 64;
            product as u64
        }))
    }

    pub(super) fn div_rem_u64(self, rhs: u64) -> (Self, u64) {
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

    pub(super) fn div_rem(self, rhs: Self) -> (Self, Self) {
        assert_ne!(rhs, Self::ZERO);
        if rhs == Self::ONE {
            return (self, Self::ZERO);
        }
        if self < rhs {
            return (Self::ZERO, self);
        }
        if (self.0[2] | self.0[3] | rhs.0[2] | rhs.0[3]) == 0 {
            let a = self.as_u128();
            let b = rhs.as_u128();
            return (Self::from(a / b), Self::from(a % b));
        }
        if (rhs.0[1] | rhs.0[2] | rhs.0[3]) == 0 {
            let (quotient, remainder) = self.div_rem_u64(rhs.0[0]);
            return (quotient, Self::from(u128::from(remainder)));
        }

        // Knuth Algorithm D (base 2^64) for 2..=4 limb divisors.
        let n = 4 - rhs.0.iter().rev().take_while(|&&w| w == 0).count();
        let m_plus_n = 4 - self.0.iter().rev().take_while(|&&w| w == 0).count();
        let m = m_plus_n - n;
        let s = rhs.0[n - 1].leading_zeros();

        let mut v = [0u64; 4];
        let mut u = [0u64; 5];
        if s == 0 {
            v[..n].copy_from_slice(&rhs.0[..n]);
            u[..m_plus_n].copy_from_slice(&self.0[..m_plus_n]);
        } else {
            let rs = 64 - s;
            for i in (1..n).rev() {
                v[i] = (rhs.0[i] << s) | (rhs.0[i - 1] >> rs);
            }
            v[0] = rhs.0[0] << s;
            u[m_plus_n] = self.0[m_plus_n - 1] >> rs;
            for i in (1..m_plus_n).rev() {
                u[i] = (self.0[i] << s) | (self.0[i - 1] >> rs);
            }
            u[0] = self.0[0] << s;
        }

        const BASE: u128 = 1u128 << 64;
        let v_hi = u128::from(v[n - 1]);
        let v_next = u128::from(v[n - 2]);
        let mut quotient = Self::ZERO;

        for j in (0..=m).rev() {
            let num = (u128::from(u[j + n]) << 64) | u128::from(u[j + n - 1]);
            let mut qhat = (num / v_hi).min(u128::from(u64::MAX));
            let mut rhat = num - qhat * v_hi;
            while rhat < BASE && qhat * v_next > (rhat << 64) | u128::from(u[j + n - 2]) {
                qhat -= 1;
                rhat += v_hi;
            }

            let mut borrow = 0u128;
            for i in 0..n {
                let sub = qhat * u128::from(v[i]) + borrow;
                let (new_u, did_borrow) = u[j + i].overflowing_sub(sub as u64);
                u[j + i] = new_u;
                borrow = (sub >> 64) + u128::from(did_borrow);
            }
            let (new_top, underflow) = u[j + n].overflowing_sub(borrow as u64);
            u[j + n] = new_top;
            if underflow {
                qhat -= 1;
                let mut carry = 0u128;
                for i in 0..n {
                    let sum = u128::from(u[j + i]) + u128::from(v[i]) + carry;
                    u[j + i] = sum as u64;
                    carry = sum >> 64;
                }
                u[j + n] = u[j + n].wrapping_add(carry as u64);
            }
            quotient.0[j] = qhat as u64;
        }

        let mut rem = Self::ZERO;
        if s == 0 {
            rem.0[..n].copy_from_slice(&u[..n]);
        } else {
            let ls = 64 - s;
            for i in 0..n - 1 {
                rem.0[i] = (u[i] >> s) | (u[i + 1] << ls);
            }
            rem.0[n - 1] = u[n - 1] >> s;
        }
        (quotient, rem)
    }

    pub(super) fn isqrt(self) -> (Self, Self) {
        if (self.0[2] | self.0[3]) == 0 {
            let a = self.as_u128();
            let root = a.isqrt();
            return (Self::from(root), Self::from(a - root * root));
        }
        let bits = self.bits();
        let shift_pairs = (bits - 128).div_ceil(2);
        let top = (self >> (2 * shift_pairs)).as_u128();
        let mut x = (Self::from(top.isqrt()) + Self::ONE) << shift_pairs;
        loop {
            let (q, _) = self.div_rem(x);
            let next = (x + q) >> 1;
            if next >= x {
                break;
            }
            x = next;
        }
        (x, self - x * x)
    }

    pub(super) fn log3(self) -> i32 {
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
        if (self.0[2] | self.0[3] | rhs.0[2] | rhs.0[3]) == 0 {
            let a0 = u128::from(self.0[0]);
            let a1 = u128::from(self.0[1]);
            let b0 = u128::from(rhs.0[0]);
            let b1 = u128::from(rhs.0[1]);
            let p0 = a0 * b0;
            let p1 = a0 * b1;
            let p2 = a1 * b0;
            let p3 = a1 * b1;
            let mid = (p0 >> 64) + u128::from(p1 as u64) + u128::from(p2 as u64);
            let hi = (mid >> 64) + (p1 >> 64) + (p2 >> 64) + p3;
            return Self([p0 as u64, mid as u64, hi as u64, (hi >> 64) as u64]);
        }
        let mut product = Self::ZERO;
        for (i, &word) in self.0.iter().enumerate() {
            if word == 0 {
                continue;
            }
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

pub(super) fn pow3_u256(n: u32) -> U256 {
    assert!(n <= 161, "power of three exceeds U256");
    POW3_TABLE[n as usize]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::pow3;

    fn ref_div_rem(mut lhs: U256, rhs: U256) -> (U256, U256) {
        let mut quotient = U256::ZERO;
        if let Some(shift) = lhs.bits().checked_sub(rhs.bits()) {
            let mut divisor = rhs << shift;
            for bit in (0..=shift).rev() {
                if lhs >= divisor {
                    lhs = lhs - divisor;
                    quotient.0[bit / 64] |= 1 << (bit % 64);
                }
                divisor = divisor >> 1;
            }
        }
        (quotient, lhs)
    }

    #[test]
    fn pow3_table_matches_exact_powers() {
        assert_eq!(pow3_u256(0), U256::ONE);
        for n in 0..=80u32 {
            assert_eq!(pow3_u256(n), U256::from(pow3(n) as u128));
        }
        for n in 81..=161u32 {
            assert_eq!(pow3_u256(n), pow3_u256(n - 1).mul_u64(3));
        }
    }

    #[test]
    fn mul_and_knuth_div_rem_match_reference() {
        let samples = [
            U256::from(0u128),
            U256::from(1u128),
            U256::from(u64::MAX as u128),
            U256::from(u128::MAX),
            U256([0, 1 << 63, 0, 0]),
            U256([u64::MAX, (1 << 63) - 1, 0, 0]),
            U256([0x1234_5678_9abc_def0, 0x8000_0000_0000_0000, 0, 0]),
            U256([u64::MAX, u64::MAX - 1, 0x8000_0000_0000_0001, 0]),
            U256([
                0xffff_ffff_ffff_ffff,
                0xffff_ffff_ffff_ffff,
                0x7fff_ffff_ffff_ffff,
                0x7fff_ffff_ffff_fffe,
            ]),
            U256([u64::MAX; 4]),
            pow3_u256(90),
            pow3_u256(161),
        ];

        for &a in &samples {
            for &b in &samples {
                if a != U256::ZERO && b != U256::ZERO {
                    let (q, r) = a.div_rem(b);
                    let (rq, rr) = ref_div_rem(a, b);
                    assert_eq!((q, r), (rq, rr), "a={a:?}, b={b:?}");
                    assert_eq!(q * b + r, a);
                    assert!(r < b);
                }
                if (a.0[2] | a.0[3] | b.0[2] | b.0[3]) == 0 {
                    let prod = a * b;
                    let mut wide = U256::ZERO;
                    for i in 0..2 {
                        let mut carry = 0u128;
                        for j in 0..2 {
                            let s = u128::from(a.0[i]) * u128::from(b.0[j])
                                + u128::from(wide.0[i + j])
                                + carry;
                            wide.0[i + j] = s as u64;
                            carry = s >> 64;
                        }
                        wide.0[i + 2] = carry as u64;
                    }
                    assert_eq!(prod, wide);
                }
            }
        }
    }

    #[test]
    fn isqrt_exact_across_edge_widths() {
        let inputs = [
            U256::ZERO,
            U256::ONE,
            U256::from(3u128),
            U256::from(8u128),
            U256::from(u128::MAX),
            U256([0, 0, 1, 0]),
            U256([u64::MAX, u64::MAX, 0, 1]),
            U256([u64::MAX, u64::MAX, u64::MAX, (1u64 << 63) - 1]),
            U256([0, 0, 0, 1u64 << 62]),
            U256([u64::MAX; 4]),
            pow3_u256(161),
        ];
        for n in inputs {
            let (root, rem) = n.isqrt();
            assert_eq!(root * root + rem, n, "n={n:?}");
            let next = root + U256::ONE;
            let overflowed_next = next.bits() > 128;
            if !overflowed_next {
                assert!(next * next > n, "n={n:?}, root={root:?}");
            }
        }
    }
}
