use std::cmp::Ordering;
use std::ops::{Add, Mul, Shl, Shr, Sub};

use crate::core::pow3;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct U256(pub(super) [u64; 4]);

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

    pub(super) fn div_rem(mut self, rhs: Self) -> (Self, Self) {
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

    pub(super) fn isqrt(self) -> (Self, Self) {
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

pub(super) fn pow3_u256(mut n: u32) -> U256 {
    assert!(n <= 161, "power of three exceeds U256");
    let mut power = U256::ONE;
    while n >= 40 {
        power = power.mul_u64(pow3(40) as u64);
        n -= 40;
    }
    power.mul_u64(3u64.pow(n))
}
