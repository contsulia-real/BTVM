use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{LockResult, RwLock, RwLockReadGuard, RwLockWriteGuard};

use super::BankResidency;
use crate::core::{
    BANK_SIZE, CoreError, H, PACKED_BANK_BYTES, Trit, UNPACK_5TRITS, ZERO_PACKED_BYTE,
    validate_trit,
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

    #[inline]
    pub fn raw_bytes(&self) -> &[u8; PACKED_BANK_BYTES] {
        &self.bytes
    }

    #[inline]
    pub fn raw_bytes_mut(&mut self) -> &mut [u8; PACKED_BANK_BYTES] {
        &mut self.bytes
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

    /// Writes trits already guaranteed valid (`-1 | 0 | 1`) in packed 5-trit chunks.
    pub(crate) fn write_slice_valid(&mut self, mut offset: usize, mut src: &[Trit]) {
        debug_assert!(offset <= BANK_SIZE as usize && src.len() <= BANK_SIZE as usize - offset);
        let digit = offset % 5;
        if digit != 0 && !src.is_empty() {
            let byte_idx = offset / 5;
            let len = src.len().min(5 - digit);
            let mut trits = UNPACK_5TRITS[self.bytes[byte_idx] as usize];
            for (i, &t) in src[..len].iter().enumerate() {
                debug_assert!((-1..=1).contains(&t));
                trits[digit + i] = t;
            }
            let [a, b, c, d, e] = trits.map(|t| (t + 1) as u8);
            self.bytes[byte_idx] = a + 3 * b + 9 * c + 27 * d + 81 * e;
            offset += len;
            src = &src[len..];
        }
        let (chunks, tail) = src.as_chunks::<5>();
        let mut byte_idx = offset / 5;
        #[cfg(feature = "simd")]
        if chunks.len() >= 8 {
            debug_assert!(src.iter().all(|&t| (-1..=1).contains(&t)));
            let aligned_len = chunks.len() * 5;
            btvm_simd::pack_5trits_batch(
                &src[..aligned_len],
                &mut self.bytes[byte_idx..byte_idx + chunks.len()],
            );
            byte_idx += chunks.len();
        } else {
            for chunk in chunks {
                debug_assert!(chunk.iter().all(|&t| (-1..=1).contains(&t)));
                let [a, b, c, d, e] = chunk.map(|t| (t + 1) as u8);
                self.bytes[byte_idx] = a + 3 * b + 9 * c + 27 * d + 81 * e;
                byte_idx += 1;
            }
        }
        #[cfg(not(feature = "simd"))]
        for chunk in chunks {
            debug_assert!(chunk.iter().all(|&t| (-1..=1).contains(&t)));
            let [a, b, c, d, e] = chunk.map(|t| (t + 1) as u8);
            self.bytes[byte_idx] = a + 3 * b + 9 * c + 27 * d + 81 * e;
            byte_idx += 1;
        }
        if !tail.is_empty() {
            let mut trits = UNPACK_5TRITS[self.bytes[byte_idx] as usize];
            for (i, &t) in tail.iter().enumerate() {
                debug_assert!((-1..=1).contains(&t));
                trits[i] = t;
            }
            let [a, b, c, d, e] = trits.map(|t| (t + 1) as u8);
            self.bytes[byte_idx] = a + 3 * b + 9 * c + 27 * d + 81 * e;
        }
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

    pub(crate) fn read_w27(&self, offset: usize) -> i64 {
        debug_assert!(offset + 27 <= BANK_SIZE as usize);
        const TAIL_MOD: [u8; 4] = [9, 27, 81, 243];
        const TAIL_POW: [u64; 4] = [
            847_288_609_443, // 3^25
            282_429_536_481, // 3^24
            94_143_178_827,  // 3^23
            31_381_059_609,  // 3^22
        ];
        const MID_POW: [u64; 5] = [243, 81, 27, 9, 3];
        const POW3_21: u64 = 10_460_353_203;

        let idx = offset / 5;
        let digit = offset % 5;
        let b = &self.bytes[idx..];
        let head = u64::from(b[0] / Self::POWERS[digit]);
        let mid20 = u64::from(b[1])
            + 243 * (u64::from(b[2]) + 243 * (u64::from(b[3]) + 243 * u64::from(b[4])));
        let tail = if digit < 4 {
            u64::from(b[5] % TAIL_MOD[digit]) * TAIL_POW[digit]
        } else {
            (u64::from(b[5]) + 243 * u64::from(b[6] % 3)) * POW3_21
        };
        let u = head + mid20 * MID_POW[digit] + tail;
        u as i64 - H
    }

    pub(crate) fn read_w27_batch(&self, mut offset: usize, dst: &mut [i64]) {
        let mut cursor = 0;
        let len = dst.len();
        #[cfg(feature = "simd")]
        {
            while cursor < len && !offset.is_multiple_of(5) {
                dst[cursor] = self.read_w27(offset);
                offset += 27;
                cursor += 1;
            }
            let groups = (len - cursor) / 5;
            if groups > 0 {
                let words = groups * 5;
                let byte_start = offset / 5;
                btvm_simd::decode_w27_aligned_5x(
                    &self.bytes[byte_start..byte_start + groups * 27],
                    &mut dst[cursor..cursor + words],
                );
                offset += words * 27;
                cursor += words;
            }
        }
        while cursor < len {
            dst[cursor] = self.read_w27(offset);
            offset += 27;
            cursor += 1;
        }
    }

    pub(crate) fn write_w27_batch(&mut self, mut offset: usize, src: &[i64]) {
        let mut cursor = 0;
        let len = src.len();
        #[cfg(feature = "simd")]
        {
            while cursor < len && !offset.is_multiple_of(5) {
                self.write_w27(offset, src[cursor]);
                offset += 27;
                cursor += 1;
            }
            let groups = (len - cursor) / 5;
            if groups > 0 {
                let words = groups * 5;
                let byte_start = offset / 5;
                btvm_simd::encode_w27_aligned_5x(
                    &src[cursor..cursor + words],
                    &mut self.bytes[byte_start..byte_start + groups * 27],
                );
                offset += words * 27;
                cursor += words;
            }
        }
        while cursor < len {
            self.write_w27(offset, src[cursor]);
            offset += 27;
            cursor += 1;
        }
    }

    pub(crate) fn write_w27(&mut self, offset: usize, value: i64) {
        debug_assert!(offset + 27 <= BANK_SIZE as usize && (-H..=H).contains(&value));
        const POW3_15: u64 = 14_348_907;
        const TAIL_MOD: [u8; 4] = [9, 27, 81, 243];

        let idx = offset / 5;
        let digit = offset % 5;
        let p_head = Self::POWERS[digit];
        let u = (value + H) as u64;
        let b = &mut self.bytes[idx..];
        let combined = u * u64::from(p_head) + u64::from(b[0] % p_head);
        let hi = (combined / POW3_15) as u32;
        let lo = (combined - u64::from(hi) * POW3_15) as u32;

        let lq1 = lo / 243;
        let lq2 = lq1 / 243;
        b[0] = (lo - lq1 * 243) as u8;
        b[1] = (lq1 - lq2 * 243) as u8;
        b[2] = lq2 as u8;

        let hq1 = hi / 243;
        let hq2 = hq1 / 243;
        b[3] = (hi - hq1 * 243) as u8;
        b[4] = (hq1 - hq2 * 243) as u8;

        if digit < 4 {
            let mod_p = TAIL_MOD[digit];
            b[5] = (b[5] / mod_p) * mod_p + hq2 as u8;
        } else {
            let last = hq2 / 243;
            b[5] = (hq2 - last * 243) as u8;
            b[6] = (b[6] / 3) * 3 + last as u8;
        }
    }

    pub(crate) fn read_w9(&self, offset: usize) -> i64 {
        debug_assert!(offset + 9 <= BANK_SIZE as usize);
        const H9: i64 = 9_841;
        const MID_POW: [u32; 5] = [243, 81, 27, 9, 3];
        const TAIL_POW: [u32; 5] = [0, 0, 6_561, 2_187, 729];

        let idx = offset / 5;
        let digit = offset % 5;
        let b = &self.bytes[idx..];
        let head = u32::from(b[0] / Self::POWERS[digit]);
        let u = match digit {
            0 => head + 243 * u32::from(b[1] % 81),
            1 => head + 81 * u32::from(b[1]),
            _ => {
                let tail_mod = Self::POWERS[digit - 1];
                head + MID_POW[digit] * u32::from(b[1])
                    + TAIL_POW[digit] * u32::from(b[2] % tail_mod)
            }
        };
        i64::from(u) - H9
    }

    pub(crate) fn write_w9(&mut self, offset: usize, value: i64) {
        debug_assert!(offset + 9 <= BANK_SIZE as usize && (-9_841..=9_841).contains(&value));
        let idx = offset / 5;
        let digit = offset % 5;
        let p_head = Self::POWERS[digit];
        let u = (value + 9_841) as u32;
        let b = &mut self.bytes[idx..];
        let combined = u * u32::from(p_head) + u32::from(b[0] % p_head);
        let q1 = combined / 243;
        b[0] = (combined - q1 * 243) as u8;
        if digit == 0 {
            b[1] = (b[1] / 81) * 81 + q1 as u8;
        } else {
            let q2 = q1 / 243;
            b[1] = (q1 - q2 * 243) as u8;
            if digit >= 2 {
                let tail_mod = Self::POWERS[digit - 1];
                b[2] = (b[2] / tail_mod) * tail_mod + q2 as u8;
            }
        }
    }

    pub(crate) fn read_w3(&self, offset: usize) -> i64 {
        debug_assert!(offset + 3 <= BANK_SIZE as usize);
        let idx = offset / 5;
        let digit = offset % 5;
        let b = &self.bytes[idx..];
        let u = match digit {
            0..=2 => (b[0] / Self::POWERS[digit]) % 27,
            3 => (b[0] / 27) + 9 * (b[1] % 3),
            _ => (b[0] / 81) + 3 * (b[1] % 9),
        };
        i64::from(u) - 13
    }

    pub(crate) fn write_w3(&mut self, offset: usize, value: i64) {
        debug_assert!(offset + 3 <= BANK_SIZE as usize && (-13..=13).contains(&value));
        let idx = offset / 5;
        let digit = offset % 5;
        let u = (value + 13) as u8;
        let b = &mut self.bytes[idx..];
        match digit {
            0 => b[0] = (b[0] / 27) * 27 + u,
            1 => b[0] = (b[0] % 3) + u * 3 + (b[0] / 81) * 81,
            2 => b[0] = (b[0] % 9) + u * 9,
            3 => {
                let lo = u % 9;
                let hi = u / 9;
                b[0] = (b[0] % 27) + lo * 27;
                b[1] = (b[1] / 3) * 3 + hi;
            }
            _ => {
                let lo = u % 3;
                let hi = u / 3;
                b[0] = (b[0] % 81) + lo * 81;
                b[1] = (b[1] / 9) * 9 + hi;
            }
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

#[derive(Default)]
pub(super) struct BankSlot {
    data: RwLock<PackedBank>,
    residency: AtomicU8,
}

impl BankSlot {
    #[inline]
    pub(super) fn residency(&self) -> BankResidency {
        BankResidency::from_u8(self.residency.load(Ordering::Acquire))
    }

    #[inline]
    pub(super) fn set_residency(&self, state: BankResidency) {
        self.residency.store(state as u8, Ordering::Release);
    }

    #[inline]
    pub(super) fn mark_host_write(&self) {
        let cur = BankResidency::from_u8(self.residency.load(Ordering::Relaxed));
        let next = cur.on_host_write();
        if next != cur {
            self.residency.store(next as u8, Ordering::Release);
        }
    }

    #[inline]
    pub(super) fn read(&self) -> LockResult<RwLockReadGuard<'_, PackedBank>> {
        self.data.read()
    }

    #[inline]
    pub(super) fn write(&self) -> LockResult<RwLockWriteGuard<'_, PackedBank>> {
        self.mark_host_write();
        self.data.write()
    }

    #[inline]
    pub(super) fn get_mut(&mut self) -> LockResult<&mut PackedBank> {
        self.data.get_mut()
    }
}

pub(super) type BankMap = HashMap<i64, Box<BankSlot>, std::hash::BuildHasherDefault<BankIdHasher>>;

#[cold]
#[inline(never)]
pub(super) fn alloc_bank() -> Box<BankSlot> {
    Box::default()
}

#[repr(align(64))]
#[derive(Default)]
pub(super) struct BankShard {
    pub(super) banks: RwLock<BankMap>,
}
