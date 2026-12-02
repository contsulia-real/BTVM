use std::collections::HashMap;
use std::sync::RwLock;

use crate::core::{
    BANK_SIZE, CoreError, PACKED_BANK_BYTES, Trit, UNPACK_5TRITS, ZERO_PACKED_BYTE, validate_trit,
};

pub struct PackedBank {
    pub(super) bytes: [u8; PACKED_BANK_BYTES],
}

impl Default for PackedBank {
    fn default() -> Self {
        Self {
            bytes: [ZERO_PACKED_BYTE; PACKED_BANK_BYTES],
        }
    }
}

impl PackedBank {
    const POWERS: [u8; 5] = [1, 3, 9, 27, 81];

    pub fn get(&self, offset: usize) -> Trit {
        assert!(offset < BANK_SIZE as usize);
        let byte = self.bytes[offset / 5];
        (byte / Self::POWERS[offset % 5] % 3) as Trit - 1
    }

    pub fn set(&mut self, offset: usize, trit: Trit) {
        assert!(validate_trit(trit).is_ok());
        let old = self.get(offset);
        let byte = &mut self.bytes[offset / 5];
        let delta = i16::from(trit - old) * i16::from(Self::POWERS[offset % 5]);
        *byte = (i16::from(*byte) + delta) as u8;
    }

    pub fn read_slice(&self, offset: usize, mut dst: &mut [Trit]) {
        assert!(offset <= BANK_SIZE as usize && dst.len() <= BANK_SIZE as usize - offset);
        let mut bytes = &self.bytes[offset / 5..];
        let digit = offset % 5;
        if digit != 0 && !dst.is_empty() {
            let len = dst.len().min(5 - digit);
            let (head, rest) = dst.split_at_mut(len);
            head.copy_from_slice(&UNPACK_5TRITS[bytes[0] as usize][digit..digit + len]);
            dst = rest;
            bytes = &bytes[1..];
        }
        let (chunks, tail) = dst.as_chunks_mut::<5>();
        for (chunk, &byte) in chunks.iter_mut().zip(bytes) {
            chunk.copy_from_slice(&UNPACK_5TRITS[byte as usize]);
        }
        if !tail.is_empty() {
            tail.copy_from_slice(&UNPACK_5TRITS[bytes[chunks.len()] as usize][..tail.len()]);
        }
    }

    pub fn write_slice(&mut self, offset: usize, src: &[Trit]) {
        self.try_write_slice(offset, src)
            .expect("invalid trit in slice");
    }

    // Return an invalid trit after writing its valid prefix. Shared callers
    // release the Bank lock before turning this error into a panic.
    pub(super) fn try_write_slice(
        &mut self,
        mut offset: usize,
        mut src: &[Trit],
    ) -> Result<(), CoreError> {
        assert!(offset <= BANK_SIZE as usize && src.len() <= BANK_SIZE as usize - offset);
        while !offset.is_multiple_of(5) && !src.is_empty() {
            validate_trit(src[0])?;
            self.set(offset, src[0]);
            offset += 1;
            src = &src[1..];
        }
        let (chunks, tail) = src.as_chunks::<5>();
        for chunk in chunks {
            if !chunk.iter().all(|&t| (-1..=1).contains(&t)) {
                // Individual writes preserve the valid prefix before the panic.
                for (i, &t) in chunk.iter().enumerate() {
                    validate_trit(t)?;
                    self.set(offset + i, t);
                }
            }
            let [a, b, c, d, e] = chunk.map(|t| (t + 1) as u8);
            self.bytes[offset / 5] = a + 3 * b + 9 * c + 27 * d + 81 * e;
            offset += 5;
        }
        for (i, &t) in tail.iter().enumerate() {
            validate_trit(t)?;
            self.set(offset + i, t);
        }
        Ok(())
    }

    pub(super) fn block_range(offset: usize, bytes: usize) -> std::ops::Range<usize> {
        assert!(offset.is_multiple_of(5));
        let start = offset / 5;
        let end = start + bytes;
        assert!(end <= BANK_SIZE as usize / 5);
        start..end
    }

    pub(super) fn zero_range(&mut self, mut offset: usize, mut len: usize) {
        assert!(offset <= BANK_SIZE as usize && len <= BANK_SIZE as usize - offset);
        while !offset.is_multiple_of(5) && len > 0 {
            self.set(offset, 0);
            offset += 1;
            len -= 1;
        }
        let max_full = (BANK_SIZE as usize / 5) * 5;
        let aligned_end = (offset + len).min(max_full);
        let full_bytes = aligned_end.saturating_sub(offset) / 5;
        if full_bytes > 0 {
            let range = Self::block_range(offset, full_bytes);
            self.bytes[range].fill(ZERO_PACKED_BYTE);
            offset += full_bytes * 5;
            len -= full_bytes * 5;
        }
        while len > 0 {
            self.set(offset, 0);
            offset += 1;
            len -= 1;
        }
    }
}

pub(super) const BANK_SHARDS: usize = 64;

#[derive(Default)]
pub(super) struct BankIdHasher(u64);

impl std::hash::Hasher for BankIdHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h = (h ^ u64::from(b)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
        self.0 = h;
    }

    #[inline]
    fn write_i64(&mut self, i: i64) {
        let mut x = (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        x ^= x >> 32;
        self.0 = x;
    }
}

pub(super) type BankMap =
    HashMap<i64, RwLock<PackedBank>, std::hash::BuildHasherDefault<BankIdHasher>>;

#[repr(align(64))]
#[derive(Default)]
pub(super) struct BankShard {
    pub(super) banks: RwLock<BankMap>,
}
