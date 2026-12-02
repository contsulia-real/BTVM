//! Trit-addressed memory with independent protection and sparse storage.

use std::collections::HashMap;
use std::fmt;
use std::ops::RangeInclusive;
use std::sync::RwLock;

use crate::core::{
    encode_balanced_into, validate_trit, CoreError, Trit, Width, BANK_SIZE, H, N,
    PACKED_BANK_BYTES, UNPACK_5TRITS, ZERO_PACKED_BYTE,
};
use crate::host::SysError;

/// Preferred starting address (`+3^18`) for `SYS_MEM_MAP(MAP_ANY)`.
pub const DYNAMIC_MAP_BASE: i64 = 387_420_489;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Permissions {
    pub read: bool,
    pub write: bool,
    pub exec: bool,
}

impl TryFrom<[Trit; 3]> for Permissions {
    type Error = MemoryError;

    fn try_from(trits: [Trit; 3]) -> Result<Self, Self::Error> {
        let [read, write, exec] = trits;
        for trit in trits {
            if !matches!(trit, 0 | 1) {
                return Err(MemoryError::InvalidPermissionTrit(trit));
            }
        }
        Ok(Self {
            read: read == 1,
            write: write == 1,
            exec: exec == 1,
        })
    }
}

impl Permissions {
    pub fn allows(self, access: AccessKind) -> bool {
        match access {
            AccessKind::Read => self.read,
            AccessKind::Write => self.write,
            AccessKind::Exec => self.exec,
        }
    }

    /// Decodes the P2 3-trit syscall permission word `r + 3*w + 9*x` (`r,w,x in {0,1}`).
    pub fn from_syscall_word(mut word: i64) -> Option<Self> {
        if word < 0 {
            return None;
        }
        let mut bits = [false; 3];
        for slot in &mut bits {
            let digit = word % 3;
            if digit > 1 {
                return None;
            }
            *slot = digit == 1;
            word /= 3;
        }
        if word != 0 {
            return None;
        }
        Some(Self {
            read: bits[0],
            write: bits[1],
            exec: bits[2],
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AccessKind {
    Read,
    Write,
    Exec,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryRegion {
    pub start: i64,
    pub len: i64,
    pub perms: Permissions,
}

impl MemoryRegion {
    /// Exclusive end of a region already validated by Memory.
    fn end(self) -> i64 {
        self.start + self.len
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MemoryError {
    AddressOverflow(i128),
    UnmappedMemory(i64),
    AccessViolation(i64),
    InvalidLength(i128),
    OverlappingRegion(i64),
    InitialDataTooLong,
    InvalidPermissionTrit(Trit),
    InvalidValue(CoreError),
}

impl From<CoreError> for MemoryError {
    fn from(error: CoreError) -> Self {
        Self::InvalidValue(error)
    }
}

impl fmt::Display for MemoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AddressOverflow(addr) => write!(f, "address out of range: {addr}"),
            Self::UnmappedMemory(addr) => write!(f, "unmapped address: {addr}"),
            Self::AccessViolation(addr) => write!(f, "access denied at address {addr}"),
            Self::InvalidLength(len) => write!(f, "invalid memory range length {len}"),
            Self::OverlappingRegion(addr) => write!(f, "region overlaps address {addr}"),
            Self::InitialDataTooLong => f.write_str("initial data exceeds region length"),
            Self::InvalidPermissionTrit(trit) => write!(f, "invalid permission trit {trit}"),
            Self::InvalidValue(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for MemoryError {}

pub struct PackedBank {
    bytes: [u8; PACKED_BANK_BYTES],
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
    fn try_write_slice(&mut self, mut offset: usize, mut src: &[Trit]) -> Result<(), CoreError> {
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

    fn block_range(offset: usize, bytes: usize) -> std::ops::Range<usize> {
        assert!(offset.is_multiple_of(5));
        let start = offset / 5;
        let end = start + bytes;
        assert!(end <= BANK_SIZE as usize / 5);
        start..end
    }

    fn zero_range(&mut self, mut offset: usize, mut len: usize) {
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

const BANK_SHARDS: usize = 64;

#[derive(Default)]
struct BankIdHasher(u64);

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

type BankMap = HashMap<i64, RwLock<PackedBank>, std::hash::BuildHasherDefault<BankIdHasher>>;

#[repr(align(64))]
#[derive(Default)]
struct BankShard {
    banks: RwLock<BankMap>,
}

pub struct Memory {
    regions: Vec<MemoryRegion>,
    banks: Box<[BankShard; BANK_SHARDS]>,
    code_epoch: u64,
    has_writable_exec: bool,
}

impl Default for Memory {
    fn default() -> Self {
        let shards: Box<[BankShard]> = std::iter::repeat_with(BankShard::default)
            .take(BANK_SHARDS)
            .collect();
        Self {
            regions: Vec::new(),
            banks: shards
                .try_into()
                .unwrap_or_else(|_| unreachable!("fixed shard count")),
            code_epoch: 1,
            has_writable_exec: false,
        }
    }
}

impl Memory {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn code_epoch(&self) -> u64 {
        self.code_epoch
    }

    pub(crate) fn has_writable_exec(&self) -> bool {
        self.has_writable_exec
    }

    pub(crate) fn bump_code_epoch(&mut self) {
        self.code_epoch = self.code_epoch.wrapping_add(1).max(1);
    }

    fn refresh_exec_metadata(&mut self) {
        self.has_writable_exec = self
            .regions
            .iter()
            .any(|region| region.perms.exec && region.perms.write);
        self.bump_code_epoch();
    }

    pub fn regions(&self) -> &[MemoryRegion] {
        &self.regions
    }

    pub fn add_region(&mut self, region: MemoryRegion) -> Result<(), MemoryError> {
        let (_, end) = Self::range_bounds(i128::from(region.start), i128::from(region.len))?;
        let index = self
            .regions
            .partition_point(|other| other.start < region.start);
        if index > 0 && self.regions[index - 1].end() > region.start {
            return Err(MemoryError::OverlappingRegion(region.start));
        }
        if let Some(next) = self.regions.get(index) {
            if next.start < end {
                return Err(MemoryError::OverlappingRegion(next.start));
            }
        }
        self.regions.insert(index, region);
        self.refresh_exec_metadata();
        Ok(())
    }

    fn valid_syscall_range(addr: i64, len: i64) -> bool {
        if len < 1 {
            return false;
        }
        let start = i128::from(addr);
        let end = start + i128::from(len);
        start >= -i128::from(H) && end <= i128::from(H) + 1
    }

    fn is_fully_mapped(&self, start: i64, len: i64) -> bool {
        let end = start + len;
        let index = self.regions.partition_point(|region| region.end() <= start);
        let mut cursor = start;
        for region in &self.regions[index..] {
            if region.start > cursor {
                return false;
            }
            cursor = region.end();
            if cursor >= end {
                return true;
            }
        }
        false
    }

    fn find_gap(&self, window_start: i64, window_end: i64, len: i64) -> Option<i64> {
        if window_end - window_start < len {
            return None;
        }
        let mut cursor = window_start;
        let index = self
            .regions
            .partition_point(|region| region.end() <= cursor);
        for region in &self.regions[index..] {
            if region.start >= window_end {
                break;
            }
            if region.start > cursor && region.start - cursor >= len {
                return Some(cursor);
            }
            cursor = cursor.max(region.end());
            if cursor >= window_end {
                return None;
            }
        }
        (window_end - cursor >= len).then_some(cursor)
    }

    fn coalesce_regions(&mut self) {
        let mut write = 0;
        for read in 0..self.regions.len() {
            let region = self.regions[read];
            if write > 0 {
                let prev = &mut self.regions[write - 1];
                if prev.end() == region.start && prev.perms == region.perms {
                    prev.len += region.len;
                    continue;
                }
            }
            self.regions[write] = region;
            write += 1;
        }
        self.regions.truncate(write);
    }

    /// Dynamically maps a new zero-initialized sparse region (`SYS_MEM_MAP`).
    pub fn map_region(
        &mut self,
        hint: i64,
        len: i64,
        perms: Permissions,
        fixed: bool,
    ) -> Result<i64, SysError> {
        if len < 1 {
            return Err(SysError::Einval);
        }
        let start = if fixed {
            if !Self::valid_syscall_range(hint, len) {
                return Err(SysError::Einval);
            }
            let end = hint + len;
            let index = self.regions.partition_point(|region| region.end() <= hint);
            if self
                .regions
                .get(index)
                .is_some_and(|region| region.start < end)
            {
                return Err(SysError::Eacces);
            }
            hint
        } else {
            // MAP_ANY never includes ATI NULL (-H).
            if i128::from(len) > i128::from(H) * 2 {
                return Err(SysError::Enomem);
            }
            self.find_gap(DYNAMIC_MAP_BASE, H + 1, len)
                .or_else(|| self.find_gap(-H + 1, H + 1, len))
                .ok_or(SysError::Enomem)?
        };
        let index = self.regions.partition_point(|region| region.start < start);
        self.regions.try_reserve(1).map_err(|_| SysError::Enomem)?;
        self.regions
            .insert(index, MemoryRegion { start, len, perms });
        self.refresh_exec_metadata();
        Ok(start)
    }

    /// Dynamically unmaps an exact mapped subrange and clears/reclaims underlying Banks (`SYS_MEM_UNMAP`).
    pub fn unmap_region(&mut self, addr: i64, len: i64) -> Result<(), SysError> {
        if !Self::valid_syscall_range(addr, len) || !self.is_fully_mapped(addr, len) {
            return Err(SysError::Einval);
        }
        let end = addr + len;
        let mut updated = Vec::new();
        updated
            .try_reserve(self.regions.len() + 1)
            .map_err(|_| SysError::Enomem)?;
        for &region in &self.regions {
            if region.end() <= addr || region.start >= end {
                updated.push(region);
                continue;
            }
            if region.start < addr {
                updated.push(MemoryRegion {
                    start: region.start,
                    len: addr - region.start,
                    perms: region.perms,
                });
            }
            if region.end() > end {
                updated.push(MemoryRegion {
                    start: end,
                    len: region.end() - end,
                    perms: region.perms,
                });
            }
        }
        self.regions = updated;
        self.refresh_exec_metadata();

        // Visit only physically allocated Banks across the 64 shards: O(allocated_banks),
        // never O(virtual_len / BANK_SIZE), so huge sparse unmaps complete immediately.
        let bank_range = Self::bank_range(addr, len);
        let (first_bank, last_bank) = (*bank_range.start(), *bank_range.end());
        let regions = &self.regions;
        for shard in self.banks.iter_mut() {
            let map = shard.banks.get_mut().unwrap();
            map.retain(|&bank_id, bank| {
                if bank_id < first_bank || bank_id > last_bank {
                    return true;
                }
                let bank_start = -H + bank_id * BANK_SIZE;
                let bank_end = bank_start + BANK_SIZE;
                let idx = regions.partition_point(|region| region.end() <= bank_start);
                let still_mapped = regions
                    .get(idx)
                    .is_some_and(|region| region.start < bank_end);
                if !still_mapped {
                    return false;
                }
                let clear_start = addr.max(bank_start);
                let clear_end = end.min(bank_end);
                bank.get_mut().unwrap().zero_range(
                    (clear_start - bank_start) as usize,
                    (clear_end - clear_start) as usize,
                );
                true
            });
        }
        Ok(())
    }

    /// Validates that all `count` 9T trytes starting at `start` lie in `0..=255`,
    /// visiting only physically allocated Banks with zero heap allocation.
    pub(crate) fn validate_byte_trytes_exclusive(
        &self,
        start: i64,
        count: i64,
    ) -> Result<(), SysError> {
        if count <= 0 {
            return Ok(());
        }
        let end = start + count * 9;
        let bank_range = Self::bank_range(start, count * 9);
        let (first_bank, last_bank) = (*bank_range.start(), *bank_range.end());
        let mut trits = [0_i8; 9];
        for shard in self.banks.iter() {
            let map = shard.banks.read().unwrap();
            for (&bank_id, bank_lock) in map.iter() {
                if bank_id < first_bank || bank_id > last_bank {
                    continue;
                }
                let bank = bank_lock.read().unwrap();
                let bank_start = -H + bank_id * BANK_SIZE;
                let bank_end = bank_start + BANK_SIZE;
                let lo = start.max(bank_start);
                let hi = end.min(bank_end);
                let first_idx = (lo - start) / 9;
                let last_idx = (hi - 1 - start) / 9;
                for i in first_idx..=last_idx {
                    let tryte_start = start + i * 9;
                    if tryte_start >= bank_start && tryte_start + 9 <= bank_end {
                        bank.read_slice((tryte_start - bank_start) as usize, &mut trits);
                    } else if tryte_start < bank_start {
                        // Left part lies in bank_id - 1 (guaranteed distinct shard).
                        let left_len = (bank_start - tryte_start) as usize;
                        let prev_id = bank_id - 1;
                        if let Some(prev) = self.shard(prev_id).banks.read().unwrap().get(&prev_id)
                        {
                            prev.read()
                                .unwrap()
                                .read_slice(BANK_SIZE as usize - left_len, &mut trits[..left_len]);
                        } else {
                            trits[..left_len].fill(0);
                        }
                        bank.read_slice(0, &mut trits[left_len..]);
                    } else {
                        // Right part lies in bank_id + 1 (guaranteed distinct shard).
                        let left_len = (bank_end - tryte_start) as usize;
                        bank.read_slice(
                            (tryte_start - bank_start) as usize,
                            &mut trits[..left_len],
                        );
                        let next_id = bank_id + 1;
                        if let Some(next) = self.shard(next_id).banks.read().unwrap().get(&next_id)
                        {
                            next.read().unwrap().read_slice(0, &mut trits[left_len..]);
                        } else {
                            trits[left_len..].fill(0);
                        }
                    }
                    let val = crate::core::decode_int_unchecked(&trits);
                    if !(0..=255).contains(&val) {
                        return Err(SysError::Einval);
                    }
                }
            }
        }
        Ok(())
    }

    /// Dynamically updates permissions for an exact mapped subrange (`SYS_MEM_PROTECT`).
    pub fn protect_region(
        &mut self,
        addr: i64,
        len: i64,
        perms: Permissions,
    ) -> Result<(), SysError> {
        if !Self::valid_syscall_range(addr, len) || !self.is_fully_mapped(addr, len) {
            return Err(SysError::Einval);
        }
        let end = addr + len;
        let mut updated = Vec::new();
        updated
            .try_reserve(self.regions.len() + 2)
            .map_err(|_| SysError::Enomem)?;
        let mut inserted = false;
        for &region in &self.regions {
            if region.end() <= addr {
                updated.push(region);
                continue;
            }
            if region.start >= end {
                if !inserted {
                    updated.push(MemoryRegion {
                        start: addr,
                        len,
                        perms,
                    });
                    inserted = true;
                }
                updated.push(region);
                continue;
            }
            if region.start < addr {
                updated.push(MemoryRegion {
                    start: region.start,
                    len: addr - region.start,
                    perms: region.perms,
                });
            }
            if !inserted {
                updated.push(MemoryRegion {
                    start: addr,
                    len,
                    perms,
                });
                inserted = true;
            }
            if region.end() > end {
                updated.push(MemoryRegion {
                    start: end,
                    len: region.end() - end,
                    perms: region.perms,
                });
            }
        }
        if !inserted {
            updated.push(MemoryRegion {
                start: addr,
                len,
                perms,
            });
        }
        self.regions = updated;
        self.refresh_exec_metadata();
        self.coalesce_regions();
        Ok(())
    }

    /// Maps a new region and initializes it, regardless of its runtime permissions.
    pub fn load_region(&mut self, region: MemoryRegion, data: &[Trit]) -> Result<(), MemoryError> {
        if data.len() as i128 > i128::from(region.len.max(0)) {
            return Err(MemoryError::InitialDataTooLong);
        }
        for &trit in data {
            validate_trit(trit)?;
        }
        self.add_region(region)?;
        for (offset, &trit) in data.iter().enumerate() {
            if trit != 0 {
                self.write_trit_unchecked(region.start + offset as i64, trit);
            }
        }
        Ok(())
    }

    /// Validates the mathematical range and returns host addresses with an exclusive end.
    fn range_bounds(start: i128, len: i128) -> Result<(i64, i64), MemoryError> {
        let limit = i128::from(H);
        if !(-limit..=limit).contains(&start) {
            return Err(MemoryError::AddressOverflow(start));
        }
        if len < 1 {
            return Err(MemoryError::InvalidLength(len));
        }
        if len > limit - start + 1 {
            return Err(MemoryError::AddressOverflow(limit + 1));
        }
        Ok((start as i64, (start + len) as i64))
    }

    /// Checks a nonempty range in increasing address order after validating both endpoints.
    pub fn check_range(
        &self,
        start: i128,
        len: i128,
        access: AccessKind,
    ) -> Result<(), MemoryError> {
        let (mut cursor, end) = Self::range_bounds(start, len)?;
        let index = if self.regions.len() <= 8 {
            self.regions
                .iter()
                .position(|region| region.end() > cursor)
                .unwrap_or(self.regions.len())
        } else {
            self.regions
                .partition_point(|region| region.end() <= cursor)
        };
        for region in &self.regions[index..] {
            if region.start > cursor {
                break;
            }
            if !region.perms.allows(access) {
                return Err(MemoryError::AccessViolation(cursor));
            }
            cursor = region.end();
            if cursor >= end {
                return Ok(());
            }
        }
        Err(MemoryError::UnmappedMemory(cursor))
    }

    pub(crate) fn bank_location(address: i64) -> (i64, usize) {
        assert!((-H..=H).contains(&address));
        let index = address + H;
        (index / BANK_SIZE, (index % BANK_SIZE) as usize)
    }

    pub fn allocated_bank_count(&self) -> usize {
        self.banks
            .iter()
            .map(|shard| shard.banks.read().unwrap().len())
            .sum()
    }

    fn shard(&self, id: i64) -> &BankShard {
        &self.banks[(id as usize) & (BANK_SHARDS - 1)]
    }

    fn shard_mut(&mut self, id: i64) -> &mut BankShard {
        &mut self.banks[(id as usize) & (BANK_SHARDS - 1)]
    }

    // The shard guard pins the map entry. Access one Bank at a time, shard first.
    fn with_shared_write_bank<R>(
        &self,
        id: i64,
        create: bool,
        write: impl FnOnce(&mut PackedBank) -> R,
    ) -> Option<R> {
        let shard = self.shard(id);
        {
            let map = shard.banks.read().unwrap();
            if let Some(bank) = map.get(&id) {
                return Some(write(&mut bank.write().unwrap()));
            }
        }
        if !create {
            return None;
        }
        let mut map = shard.banks.write().unwrap();
        let bank = map.entry(id).or_default();
        Some(write(bank.get_mut().unwrap()))
    }

    fn exclusive_bank(&mut self, id: i64, create: bool) -> Option<&mut PackedBank> {
        let banks = self.shard_mut(id).banks.get_mut().unwrap();
        let bank = if create {
            banks.entry(id).or_default()
        } else {
            banks.get_mut(&id)?
        };
        Some(bank.get_mut().unwrap())
    }

    pub(crate) fn read_blocks(&self, address: i64, dst: &mut [u8]) {
        let (id, offset) = Self::bank_location(address);
        let range = PackedBank::block_range(offset, dst.len());
        if let Some(bank) = self.shard(id).banks.read().unwrap().get(&id) {
            dst.copy_from_slice(&bank.read().unwrap().bytes[range]);
        } else {
            dst.fill(ZERO_PACKED_BYTE);
        }
    }

    pub(crate) fn read_blocks_exclusive(&mut self, address: i64, dst: &mut [u8]) {
        let (id, offset) = Self::bank_location(address);
        let range = PackedBank::block_range(offset, dst.len());
        if let Some(bank) = self.exclusive_bank(id, false) {
            dst.copy_from_slice(&bank.bytes[range]);
        } else {
            dst.fill(ZERO_PACKED_BYTE);
        }
    }

    pub(crate) fn write_blocks(
        &mut self,
        address: i64,
        n: usize,
        zero: bool,
        write: impl FnOnce(&mut [u8]),
    ) {
        let (id, offset) = Self::bank_location(address);
        let range = PackedBank::block_range(offset, n);
        if let Some(bank) = self.exclusive_bank(id, !zero) {
            write(&mut bank.bytes[range]);
        }
    }

    pub(crate) fn write_blocks_shared(
        &self,
        address: i64,
        n: usize,
        zero: bool,
        write: impl FnOnce(&mut [u8]),
    ) {
        let (id, offset) = Self::bank_location(address);
        let range = PackedBank::block_range(offset, n);
        self.with_shared_write_bank(id, !zero, |bank| write(&mut bank.bytes[range]));
    }

    pub(crate) fn has_bank(&self, address: i64) -> bool {
        let (id, _) = Self::bank_location(address);
        self.shard(id).banks.read().unwrap().contains_key(&id)
    }

    pub(crate) fn has_bank_exclusive(&mut self, address: i64) -> bool {
        let (id, _) = Self::bank_location(address);
        self.shard_mut(id)
            .banks
            .get_mut()
            .unwrap()
            .contains_key(&id)
    }

    /// Returns the physical Banks covered by a previously validated, nonempty range.
    pub fn bank_range(start: i64, len: i64) -> RangeInclusive<i64> {
        let (first, _) = Self::bank_location(start);
        let (last, _) = Self::bank_location(start + len - 1);
        first..=last
    }

    /// Checks whether a previously validated, nonempty range intersects executable memory.
    pub fn intersects_exec_region(&self, start: i64, len: i64) -> bool {
        let end = start + len;
        let index = self.regions.partition_point(|region| region.end() <= start);
        self.regions[index..]
            .iter()
            .take_while(|region| region.start < end)
            .any(|region| region.perms.exec)
    }

    /// Unchecked accessors require a previously validated range and skip permission checks.
    pub fn read_trit_unchecked(&self, address: i64) -> Trit {
        let (bank, offset) = Self::bank_location(address);
        self.shard(bank)
            .banks
            .read()
            .unwrap()
            .get(&bank)
            .map_or(0, |bank| bank.read().unwrap().get(offset))
    }

    pub fn write_trit_unchecked(&mut self, address: i64, trit: Trit) {
        let (bank, offset) = Self::bank_location(address);
        assert!(validate_trit(trit).is_ok());
        if let Some(bank) = self.exclusive_bank(bank, trit != 0) {
            bank.set(offset, trit);
        }
    }

    /// Reads a validated address through a shared reference.
    pub fn read_trit_shared_unchecked(&self, address: i64) -> Trit {
        self.read_trit_unchecked(address)
    }

    /// Writes a validated address through a shared reference.
    pub fn write_trit_shared_unchecked(&self, address: i64, trit: Trit) {
        let (bank, offset) = Self::bank_location(address);
        assert!(validate_trit(trit).is_ok());
        self.with_shared_write_bank(bank, trit != 0, |bank| bank.set(offset, trit));
    }

    pub fn read_trits_unchecked(&self, start: i64, len: usize) -> Vec<Trit> {
        let mut data = vec![0; len];
        self.read_trits_into_unchecked(start, &mut data);
        data
    }

    pub fn read_trits_into_unchecked(&self, start: i64, dst: &mut [Trit]) {
        Self::read_trits_by(start, dst, |bank, offset, chunk| {
            if let Some(bank) = self.shard(bank).banks.read().unwrap().get(&bank) {
                bank.read().unwrap().read_slice(offset, chunk);
            } else {
                chunk.fill(0);
            }
        });
    }

    pub(crate) fn read_trits_into_exclusive_unchecked(&mut self, start: i64, dst: &mut [Trit]) {
        Self::read_trits_by(start, dst, |bank, offset, chunk| {
            if let Some(bank) = self.exclusive_bank(bank, false) {
                bank.read_slice(offset, chunk);
            } else {
                chunk.fill(0);
            }
        });
    }

    fn read_trits_by(
        mut start: i64,
        mut dst: &mut [Trit],
        mut read: impl FnMut(i64, usize, &mut [Trit]),
    ) {
        while !dst.is_empty() {
            let (bank, offset) = Self::bank_location(start);
            let len = dst.len().min(BANK_SIZE as usize - offset);
            let (chunk, rest) = dst.split_at_mut(len);
            read(bank, offset, chunk);
            start += len as i64;
            dst = rest;
        }
    }

    /// Writes valid trits within a previously validated range.
    pub fn write_trits_unchecked(&mut self, mut start: i64, mut src: &[Trit]) {
        while !src.is_empty() {
            let (bank, offset) = Self::bank_location(start);
            let len = src.len().min(BANK_SIZE as usize - offset);
            let (chunk, rest) = src.split_at(len);
            let first_nonzero = chunk.iter().copied().find(|&trit| trit != 0);
            if let Some(bank) = self.exclusive_bank(bank, matches!(first_nonzero, Some(-1 | 1))) {
                bank.write_slice(offset, chunk);
            } else {
                assert!(first_nonzero.is_none(), "invalid trit in slice");
            }
            start += len as i64;
            src = rest;
        }
    }

    /// Writes each Bank separately. Invalid trits preserve prior writes without poisoning the Bank.
    pub fn write_trits_shared_unchecked(&self, mut start: i64, mut src: &[Trit]) {
        while !src.is_empty() {
            let (bank, offset) = Self::bank_location(start);
            let len = src.len().min(BANK_SIZE as usize - offset);
            let (chunk, rest) = src.split_at(len);
            let first = chunk.iter().copied().find(|&trit| trit != 0);
            let result = self.with_shared_write_bank(bank, matches!(first, Some(-1 | 1)), |bank| {
                bank.try_write_slice(offset, chunk)
            });
            if let Some(result) = result {
                result.expect("invalid trit in slice");
            } else {
                assert!(first.is_none(), "invalid trit in slice");
            }
            start += len as i64;
            src = rest;
        }
    }

    pub fn read_trits_array_unchecked<const K: usize>(&self, start: i64) -> [Trit; K] {
        let mut data = [0; K];
        self.read_trits_into_unchecked(start, &mut data);
        data
    }

    pub fn write_trits_array_unchecked<const K: usize>(&mut self, start: i64, data: &[Trit; K]) {
        self.write_trits_unchecked(start, data);
    }

    pub fn write_trits_array_shared_unchecked<const K: usize>(&self, start: i64, data: &[Trit; K]) {
        self.write_trits_shared_unchecked(start, data);
    }

    pub fn read_int_unchecked(&self, start: i64, width: Width) -> i64 {
        Self::read_int_by(width, |trits| self.read_trits_into_unchecked(start, trits))
    }

    pub(crate) fn read_int_exclusive_unchecked(&mut self, start: i64, width: Width) -> i64 {
        Self::read_int_by(width, |trits| {
            self.read_trits_into_exclusive_unchecked(start, trits);
        })
    }

    fn read_int_by(width: Width, read: impl FnOnce(&mut [Trit])) -> i64 {
        let mut data = [0; N as usize];
        let data = &mut data[..width.trits() as usize];
        read(data);
        crate::core::decode_int_unchecked(data)
    }

    pub fn write_int_unchecked(
        &mut self,
        start: i64,
        width: Width,
        value: i64,
    ) -> Result<(), CoreError> {
        let mut data = [0; N as usize];
        let data = &mut data[..width.trits() as usize];
        encode_balanced_into(i128::from(value), data)?;
        self.write_trits_unchecked(start, data);
        Ok(())
    }

    pub fn write_int_shared_unchecked(
        &self,
        start: i64,
        width: Width,
        value: i64,
    ) -> Result<(), CoreError> {
        let mut data = [0; N as usize];
        let data = &mut data[..width.trits() as usize];
        encode_balanced_into(i128::from(value), data)?;
        self.write_trits_shared_unchecked(start, data);
        Ok(())
    }

    pub fn read_trit(&self, address: i128) -> Result<Trit, MemoryError> {
        self.check_range(address, 1, AccessKind::Read)?;
        Ok(self.read_trit_unchecked(address as i64))
    }

    pub fn write_trit(&mut self, address: i128, trit: Trit) -> Result<(), MemoryError> {
        self.check_range(address, 1, AccessKind::Write)?;
        validate_trit(trit)?;
        self.write_trit_unchecked(address as i64, trit);
        Ok(())
    }

    pub fn read_trits(&self, start: i128, len: usize) -> Result<Vec<Trit>, MemoryError> {
        self.check_range(start, len as i128, AccessKind::Read)?;
        Ok(self.read_trits_unchecked(start as i64, len))
    }

    pub fn read_trits_into(&self, start: i128, dst: &mut [Trit]) -> Result<(), MemoryError> {
        self.check_range(start, dst.len() as i128, AccessKind::Read)?;
        self.read_trits_into_unchecked(start as i64, dst);
        Ok(())
    }

    pub fn read_trits_array<const K: usize>(&self, start: i128) -> Result<[Trit; K], MemoryError> {
        self.check_range(start, K as i128, AccessKind::Read)?;
        Ok(self.read_trits_array_unchecked(start as i64))
    }

    pub fn write_trits_array<const K: usize>(
        &mut self,
        start: i128,
        data: &[Trit; K],
    ) -> Result<(), MemoryError> {
        self.write_trits(start, data)
    }

    pub fn fetch_trits(&self, start: i128, len: usize) -> Result<Vec<Trit>, MemoryError> {
        self.check_range(start, len as i128, AccessKind::Exec)?;
        Ok(self.read_trits_unchecked(start as i64, len))
    }

    pub fn write_trits(&mut self, start: i128, data: &[Trit]) -> Result<(), MemoryError> {
        self.check_range(start, data.len() as i128, AccessKind::Write)?;
        for &trit in data {
            validate_trit(trit)?;
        }
        self.write_trits_unchecked(start as i64, data);
        Ok(())
    }

    pub fn read_int(&self, start: i128, width: Width) -> Result<i64, MemoryError> {
        self.check_range(start, i128::from(width.trits()), AccessKind::Read)?;
        Ok(self.read_int_unchecked(start as i64, width))
    }

    pub fn write_int(&mut self, start: i128, width: Width, value: i64) -> Result<(), MemoryError> {
        self.check_range(start, i128::from(width.trits()), AccessKind::Write)?;
        self.write_int_unchecked(start as i64, width, value)
            .map_err(MemoryError::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{unpack_5trits, M};

    const R: Permissions = Permissions {
        read: true,
        write: false,
        exec: false,
    };
    const RW: Permissions = Permissions {
        read: true,
        write: true,
        exec: false,
    };
    const X: Permissions = Permissions {
        read: false,
        write: false,
        exec: true,
    };

    fn region(start: i64, len: i64, perms: Permissions) -> MemoryRegion {
        MemoryRegion { start, len, perms }
    }

    #[test]
    fn bank_ranges_cover_boundaries_and_zero() {
        let last = M / BANK_SIZE - 1;
        let middle = last / 2;
        let boundary = -H + BANK_SIZE;
        assert_eq!(Memory::bank_range(-H, 1), 0..=0);
        assert_eq!(Memory::bank_range(H, 1), last..=last);
        assert_eq!(Memory::bank_range(-H, M), 0..=last);
        assert_eq!(Memory::bank_range(-H, BANK_SIZE), 0..=0);
        assert_eq!(Memory::bank_range(boundary - 1, 2), 0..=1);
        assert_eq!(Memory::bank_range(-1, 3), middle..=middle);
        assert_eq!(
            Memory::bank_range(-BANK_SIZE, 2 * BANK_SIZE + 1),
            middle - 1..=middle + 1
        );
    }

    #[test]
    fn executable_region_intersections_respect_gaps_and_exclusive_ends() {
        let mut memory = Memory::new();
        assert!(!memory.intersects_exec_region(-H, M));
        for segment in [
            region(-8, 5, RW),
            region(-3, 3, X),
            region(1, 4, R),
            region(6, 2, Permissions { exec: true, ..RW }),
            region(8, 2, RW),
        ] {
            memory.add_region(segment).unwrap();
        }
        for (start, len) in [(-8, 5), (0, 6), (5, 1), (8, 3), (-H, 1), (H, 1)] {
            assert!(!memory.intersects_exec_region(start, len), "{start}, {len}");
        }
        for (start, len) in [(-3, 1), (-4, 2), (-1, 1), (-1, 2), (3, 4), (-8, 18)] {
            assert!(memory.intersects_exec_region(start, len), "{start}, {len}");
        }
    }

    #[test]
    fn shared_writes_keep_unallocated_zero_chunks_sparse() {
        let memory = Memory::new();
        let start = -H + BANK_SIZE;
        let clear = || {
            memory.write_trit_shared_unchecked(start, 0);
            memory.write_trits_shared_unchecked(start + 1, &[0; 4]);
            memory.write_blocks_shared(start + 5, 1, true, |out| out.fill(ZERO_PACKED_BYTE));
            memory
                .write_int_shared_unchecked(start + 10, Width::W27, 0)
                .unwrap();
        };
        clear();
        assert_eq!(memory.allocated_bank_count(), 0);
        memory.write_trits_shared_unchecked(start - 1, &[0, 1]);
        memory.write_trits_shared_unchecked(start + 1, &[1; 36]);
        clear();
        assert_eq!(memory.allocated_bank_count(), 1);
        assert_eq!(memory.read_trits_array_unchecked(start), [0; 37]);
        assert_eq!(
            memory.write_int_shared_unchecked(start, Width::W1, 2),
            Err(CoreError::IntegerOutOfRange)
        );
    }

    #[test]
    fn batched_zero_fill_clears_existing_banks_without_allocating_missing_banks() {
        use crate::tef::TefProgram;
        use crate::vm::{ExecState, ScheduleMode, Vm};

        let root = 3 * BANK_SIZE - BANK_SIZE / 2 - 1;
        let child = 5 * BANK_SIZE - BANK_SIZE / 2 - 1;
        let len = 27 * 45;
        let bytes = tasm::assemble_to_bytes(&format!(
            ".entry 0
             .segment code, 0, x
             SPAWN [1000], worker, [0]
             FILL.27 [{root}], 0, 45
             JOIN [1027], [1000]
             HALT
             worker: FILL.27 [{child}], 0, 45
             HALT
             .segment control, 1000, rw
             .reserve 28
             .segment root, {}, rw
             .reserve {}
             .segment child, {child}, rw
             .reserve {len}",
            root - 1,
            len + 1,
        ))
        .unwrap();
        let program = TefProgram::from_bytes(&bytes).unwrap();
        for mode in [ScheduleMode::RoundRobin, ScheduleMode::BankParallel] {
            let mut vm = Vm::load(&program).unwrap();
            vm.set_schedule_mode(mode);
            vm.memory_mut()
                .write_trits((root - 1).into(), &[1, -1])
                .unwrap();
            let initial_banks = vm.memory().allocated_bank_count();
            assert_eq!(vm.run(), ExecState::Halted);
            assert!(!vm.any_faulted());
            if mode == ScheduleMode::BankParallel {
                assert_eq!(vm.max_parallel_batch_size(), 2);
            }
            assert_eq!(vm.memory().allocated_bank_count(), initial_banks);
            assert_eq!(vm.memory().read_trit((root - 1).into()), Ok(1));
            for start in [root, child] {
                assert!(vm
                    .inspect_memory(start.into(), len as usize)
                    .unwrap()
                    .iter()
                    .all(|&t| t == 0));
            }
        }
    }

    #[test]
    fn scoped_workers_write_independent_banks_and_share_cross_bank_reads() {
        fn assert_sync<T: Sync>() {}
        assert_sync::<Memory>();

        let mut memory = Memory::new();
        let cross_write = -H + BANK_SIZE - 2;
        let single_write = -H + 2 * BANK_SIZE;
        let cross_read = -H + 4 * BANK_SIZE - 2;
        let read_data = [-1, 1, 1, -1];
        memory.write_trits_array_unchecked(cross_read, &read_data);
        let memory = &memory;
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                memory.write_trits_array_shared_unchecked(cross_write, &[1, -1, 0, 1]);
                memory
                    .write_int_shared_unchecked(cross_write + 4, Width::W27, -42)
                    .unwrap();
            });
            scope.spawn(|| {
                barrier.wait();
                memory.write_trit_shared_unchecked(single_write, 1);
                assert_eq!(memory.read_trit_shared_unchecked(single_write), 1);
            });
            for _ in 0..2 {
                scope.spawn(|| {
                    barrier.wait();
                    assert_eq!(memory.read_trits_array_unchecked(cross_read), read_data);
                });
            }
        });
        assert_eq!(
            memory.read_trits_array_unchecked(cross_write),
            [1, -1, 0, 1]
        );
        assert_eq!(memory.read_int_unchecked(cross_write + 4, Width::W27), -42);
        assert_eq!(memory.read_trit_unchecked(single_write), 1);
    }

    #[test]
    fn shared_writes_preserve_adjacent_trits_in_the_same_packed_byte() {
        let memory = Memory::new();
        let barrier = std::sync::Barrier::new(3);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                memory.write_trit_shared_unchecked(-H, 1);
            });
            scope.spawn(|| {
                barrier.wait();
                memory.write_trits_array_shared_unchecked(-H + 1, &[-1]);
            });
            scope.spawn(|| {
                barrier.wait();
                memory.write_blocks_shared(-H + 5, 1, false, |bytes| bytes.fill(242));
            });
        });
        assert_eq!(memory.allocated_bank_count(), 1);
        assert_eq!(
            memory.read_trits_array_unchecked(-H),
            [1, -1, 0, 0, 0, 1, 1, 1, 1, 1]
        );
    }

    #[test]
    fn invalid_shared_slice_preserves_only_its_valid_prefix() {
        let memory = Memory::new();
        let start = -H + BANK_SIZE - 1;
        for (data, expected, count) in [
            ([0, 0, 2, 1], [0, 0, 0, 0], 0),
            ([1, 1, 2, 1], [1, 1, 0, 0], 2),
            ([0, 0, 2, 1], [0, 0, 0, 0], 2),
        ] {
            assert!(
                std::panic::catch_unwind(|| memory.write_trits_shared_unchecked(start, &data))
                    .is_err()
            );
            assert_eq!(memory.read_trits_array_unchecked(start), expected);
            assert_eq!(memory.allocated_bank_count(), count);
        }
    }

    #[test]
    fn permissions_decode_in_read_write_exec_order() {
        for read in 0..=1 {
            for write in 0..=1 {
                for exec in 0..=1 {
                    let perms = Permissions::try_from([read, write, exec]).unwrap();
                    assert_eq!(perms.allows(AccessKind::Read), read == 1);
                    assert_eq!(perms.allows(AccessKind::Write), write == 1);
                    assert_eq!(perms.allows(AccessKind::Exec), exec == 1);
                }
            }
        }
        for i in 0..3 {
            let mut bits = [0; 3];
            bits[i] = -1;
            assert_eq!(
                Permissions::try_from(bits),
                Err(MemoryError::InvalidPermissionTrit(-1))
            );
        }
    }

    #[test]
    fn packed_bank_preserves_adjacent_digits_and_tail_padding() {
        let mut bank = PackedBank::default();
        assert_eq!(std::mem::size_of::<PackedBank>(), PACKED_BANK_BYTES);
        assert!(bank.bytes.iter().all(|&byte| byte == ZERO_PACKED_BYTE));
        for offset in [0, 1, 4, 5, BANK_SIZE as usize - 1] {
            for trit in [-1, 0, 1] {
                bank.set(offset, trit);
                assert_eq!(bank.get(offset), trit);
            }
        }
        assert_eq!(unpack_5trits(bank.bytes[0]), Ok([1, 1, 0, 0, 1]));
        assert_eq!(
            unpack_5trits(bank.bytes[PACKED_BANK_BYTES - 1]),
            Ok([0, 0, 1, 0, 0])
        );
        bank.write_slice(BANK_SIZE as usize - 3, &[-1, 1, -1]);
        let mut tail = [0; 3];
        bank.read_slice(BANK_SIZE as usize - 3, &mut tail);
        assert_eq!(tail, [-1, 1, -1]);
        assert_eq!(
            unpack_5trits(bank.bytes[PACKED_BANK_BYTES - 1]),
            Ok([-1, 1, -1, 0, 0])
        );
    }

    #[test]
    fn unpack_table_matches_all_external_encodings_at_every_phase() {
        for byte in 0..243_u8 {
            let digits = unpack_5trits(byte).unwrap();
            assert_eq!(UNPACK_5TRITS[byte as usize], digits);
            let mut bank = PackedBank::default();
            bank.write_slice(0, &digits.repeat(3));
            assert_eq!(&bank.bytes[..3], &[byte; 3]);
            for phase in 0..5 {
                let mut actual = [0; 11];
                bank.read_slice(phase, &mut actual);
                assert_eq!(actual, std::array::from_fn(|i| digits[(i + phase) % 5]));
            }
        }
    }

    #[test]
    fn sharded_zero_vectors_keep_missing_banks_sparse_and_padding_zero() {
        use crate::tef::TefProgram;
        use crate::vm::{ExecState, ScheduleMode, Vm};
        let len = 3 * BANK_SIZE;
        let dst = -H + 2 * BANK_SIZE + 2;
        let src = dst + 8 * BANK_SIZE;
        for instruction in [
            format!("COPY [{dst}], [{src}], {len}"),
            format!("FILL.1 [{dst}], 0, {len}"),
            format!("NOT [{dst}], [{src}], {len}"),
            format!("AND [{dst}], [{src}], [{src}], {len}"),
            format!("OR [{dst}], [{src}], [{src}], {len}"),
            format!("XOR [{dst}], [{src}], [{src}], {len}"),
        ] {
            let bytes = tasm::assemble_to_bytes(&format!(
                ".entry 0
.segment code, 0, x
{instruction}
HALT
.segment dst, {dst}, rw
.reserve {len}
.segment src, {src}, r
.reserve {len}"
            ))
            .unwrap();
            let program = TefProgram::from_bytes(&bytes).unwrap();
            for mode in [ScheduleMode::RoundRobin, ScheduleMode::BankParallel] {
                let mut vm = Vm::load(&program).unwrap();
                vm.set_schedule_mode(mode);
                vm.memory_mut()
                    .write_trits_unchecked(dst + BANK_SIZE - 5, &[1; 3]);
                let banks = vm.memory().allocated_bank_count();
                assert_eq!(vm.run(), ExecState::Halted);
                assert_eq!(vm.memory().allocated_bank_count(), banks);
                assert!(vm
                    .inspect_memory(dst.into(), len as usize)
                    .unwrap()
                    .iter()
                    .all(|&t| t == 0));
                for bank in vm
                    .memory_mut()
                    .banks
                    .iter_mut()
                    .flat_map(|shard| shard.banks.get_mut().unwrap().values_mut())
                {
                    let byte = bank.get_mut().unwrap().bytes[PACKED_BANK_BYTES - 1];
                    assert_eq!(&unpack_5trits(byte).unwrap()[3..], &[0, 0]);
                }
            }
        }
    }

    fn check_batch<const K: usize>() {
        let boundary = -H + BANK_SIZE;
        for start in [
            boundary - K as i64,
            boundary - 1,
            boundary,
            -2,
            H - K as i64 + 1,
        ] {
            let mut batched = Memory::new();
            let mut single = Memory::new();
            batched.add_region(region(-H, M, RW)).unwrap();
            let first = start - 1;
            let last = (start + K as i64).min(H);
            for addr in first..=last {
                batched.write_trit_unchecked(addr, 1);
                single.write_trit_unchecked(addr, 1);
            }
            let addr = i128::from(start);
            let data: [Trit; K] = std::array::from_fn(|i| (i % 3) as Trit - 1);
            batched.write_trits_array(addr, &data).unwrap();
            for (i, &trit) in data.iter().enumerate() {
                single.write_trit_unchecked(start + i as i64, trit);
            }
            for addr in first..=last {
                assert_eq!(
                    batched.read_trit_unchecked(addr),
                    single.read_trit_unchecked(addr)
                );
            }
            assert_eq!(batched.read_trits_array::<K>(addr), Ok(data));
            assert_eq!(batched.read_trits_array_unchecked::<K>(start), data);
            assert_eq!(batched.read_trits_unchecked(start, K), data);
            let mut dst = [2; K];
            batched.read_trits_into(addr, &mut dst).unwrap();
            assert_eq!(dst, data);
            batched.write_trits_array_unchecked(start, &[0; K]);
            assert_eq!(batched.read_trits_array::<K>(addr), Ok([0; K]));
        }
    }

    #[test]
    fn batch_access_matches_single_trits_at_every_element_width() {
        check_batch::<1>();
        check_batch::<3>();
        check_batch::<9>();
        check_batch::<27>();
        check_batch::<54>();
    }

    #[test]
    fn batch_writes_skip_unallocated_zero_chunks() {
        let mut memory = Memory::new();
        let start = -H + BANK_SIZE - 1;
        memory.write_trits_array_unchecked(start, &[0; 54]);
        memory.write_int_unchecked(start, Width::W27, 0).unwrap();
        assert!(memory
            .banks
            .iter()
            .all(|shard| shard.banks.read().unwrap().capacity() == 0));

        let mut data = vec![0; BANK_SIZE as usize + 2];
        data[0] = 1;
        *data.last_mut().unwrap() = -1;
        memory.write_trits_unchecked(start, &data);
        assert_eq!(memory.allocated_bank_count(), 2);
        assert!(!memory.has_bank(-H + BANK_SIZE));
        let mut dst = vec![1; data.len()];
        memory.read_trits_into_unchecked(start, &mut dst);
        assert_eq!(dst, data);
        data.fill(0);
        memory.write_trits_unchecked(start, &data);
        assert_eq!(memory.allocated_bank_count(), 2);
        assert_eq!(memory.read_trits_unchecked(start, data.len()), data);
    }

    #[test]
    fn checked_batch_access_validates_before_touching_a_buffer() {
        let mut memory = Memory::new();
        memory.load_region(region(0, 53, RW), &[1; 53]).unwrap();
        let mut dst = [-1; 54];
        assert_eq!(
            memory.read_trits_into(0, &mut dst),
            Err(MemoryError::UnmappedMemory(53))
        );
        assert_eq!(dst, [-1; 54]);
        assert_eq!(
            memory.write_trits_array(0, &dst),
            Err(MemoryError::UnmappedMemory(53))
        );
        assert_eq!(
            memory.write_trits_array(0, &[0, 2, -1]),
            Err(MemoryError::InvalidValue(CoreError::InvalidTrit(2)))
        );
        assert_eq!(memory.read_trits_array::<53>(0), Ok([1; 53]));
        assert_eq!(
            memory.read_trits_array::<0>(0),
            Err(MemoryError::InvalidLength(0))
        );
    }

    #[test]
    fn unchecked_batch_retains_the_prefix_before_an_invalid_trit() {
        use std::panic::{catch_unwind, AssertUnwindSafe};

        let mut memory = Memory::new();
        let start = -H;
        assert!(catch_unwind(AssertUnwindSafe(|| {
            memory.write_trits_unchecked(start, &[0, 2, 1]);
        }))
        .is_err());
        assert_eq!(memory.allocated_bank_count(), 0);

        memory.write_trits_unchecked(start, &[1; 6]);
        assert!(catch_unwind(AssertUnwindSafe(|| {
            memory.write_trits_unchecked(start, &[-1, 0, 2, -1, -1, -1]);
        }))
        .is_err());
        assert_eq!(
            memory.read_trits_array_unchecked::<6>(start),
            [-1, 0, 1, 1, 1, 1]
        );
    }

    #[test]
    fn mappings_are_sorted_validated_and_nonoverlapping() {
        let mut memory = Memory::new();
        for start in [4, -4, 0] {
            memory.add_region(region(start, 4, R)).unwrap();
        }
        assert_eq!(
            memory.regions(),
            &[region(-4, 4, R), region(0, 4, R), region(4, 4, R)]
        );
        assert_eq!(
            memory.add_region(region(-5, 2, R)),
            Err(MemoryError::OverlappingRegion(-4))
        );
        assert_eq!(
            memory.add_region(region(5, 1, R)),
            Err(MemoryError::OverlappingRegion(5))
        );
        assert_eq!(
            memory.add_region(region(0, 1, R)),
            Err(MemoryError::OverlappingRegion(0))
        );
        assert_eq!(
            memory.add_region(region(8, 0, R)),
            Err(MemoryError::InvalidLength(0))
        );
        assert_eq!(
            memory.add_region(region(H, 2, R)),
            Err(MemoryError::AddressOverflow(i128::from(H) + 1))
        );
        assert_eq!(
            memory.add_region(region(-H - 1, 1, R)),
            Err(MemoryError::AddressOverflow(-i128::from(H) - 1))
        );
        assert_eq!(memory.regions().len(), 3);
    }

    #[test]
    fn range_checks_find_the_first_fault_after_checking_both_endpoints() {
        let mut memory = Memory::new();
        memory.add_region(region(-2, 2, RW)).unwrap();
        memory.add_region(region(0, 2, R)).unwrap();
        memory.add_region(region(3, 1, R)).unwrap();
        for (start, len, access, expected) in [
            (
                -2,
                6,
                AccessKind::Write,
                Err(MemoryError::AccessViolation(0)),
            ),
            (-2, 6, AccessKind::Read, Err(MemoryError::UnmappedMemory(2))),
            (2, 2, AccessKind::Write, Err(MemoryError::UnmappedMemory(2))),
            (
                1,
                3,
                AccessKind::Write,
                Err(MemoryError::AccessViolation(1)),
            ),
            (3, 2, AccessKind::Read, Err(MemoryError::UnmappedMemory(4))),
            (-2, 4, AccessKind::Read, Ok(())),
            (-2, 2, AccessKind::Write, Ok(())),
        ] {
            assert_eq!(memory.check_range(start, len, access), expected);
        }
        let h = i128::from(H);
        for start in [i128::MIN, -h - 1, h + 8, i128::MAX] {
            assert_eq!(
                memory.check_range(start, i128::MAX, AccessKind::Write),
                Err(MemoryError::AddressOverflow(start))
            );
        }
        for start in [-h, -2, 0, h] {
            assert_eq!(
                memory.check_range(start, i128::MAX, AccessKind::Write),
                Err(MemoryError::AddressOverflow(h + 1))
            );
        }
        assert_eq!(
            memory.check_range(0, -1, AccessKind::Read),
            Err(MemoryError::InvalidLength(-1))
        );
    }

    #[test]
    fn integer_and_slice_access_cross_zero_banks_and_adjacent_regions() {
        let mut memory = Memory::new();
        let boundary = -H + BANK_SIZE;
        for start in [boundary, 0] {
            memory.add_region(region(start - 2, 2, RW)).unwrap();
            memory.add_region(region(start, 25, RW)).unwrap();
        }
        for start in [boundary - 2, -2] {
            let addr = i128::from(start);
            assert_eq!(memory.read_int(addr, Width::W27), Ok(0));
            memory.write_int(addr, Width::W27, -H).unwrap();
            assert_eq!(memory.read_int(addr, Width::W27), Ok(-H));
            assert_eq!(memory.read_trits(addr, 27), Ok(vec![-1; 27]));
            memory.write_trits(addr, &[-1, 1, 0]).unwrap();
            assert_eq!(memory.read_int(addr, Width::W3), Ok(2));
            assert_eq!(memory.read_trit(addr + 1), Ok(1));
        }
        assert!(memory.has_bank(-H));
        assert!(memory.has_bank(-H + BANK_SIZE));
    }

    #[test]
    fn full_address_space_stays_sparse_and_includes_both_endpoints() {
        let mut memory = Memory::new();
        memory.load_region(region(-H, M, RW), &[0; 6]).unwrap();
        assert!(memory
            .check_range(-i128::from(H), i128::from(M), AccessKind::Read)
            .is_ok());
        for addr in [-H, 0, H] {
            assert_eq!(memory.read_trit(i128::from(addr)), Ok(0));
            memory.write_trit(i128::from(addr), 0).unwrap();
        }
        assert_eq!(memory.allocated_bank_count(), 0);
        memory.write_trit(i128::from(-H), -1).unwrap();
        memory.write_trit(i128::from(H), 1).unwrap();
        assert_eq!(memory.allocated_bank_count(), 2);
        assert_eq!(memory.read_trit(i128::from(-H)), Ok(-1));
        assert_eq!(memory.read_trit(i128::from(H)), Ok(1));
    }

    #[test]
    fn initialization_and_failed_writes_keep_memory_consistent() {
        let mut memory = Memory::new();
        assert_eq!(
            memory.load_region(region(0, 1, R), &[0, 1]),
            Err(MemoryError::InitialDataTooLong)
        );
        assert_eq!(
            memory.load_region(region(0, 2, X), &[1, 2]),
            Err(MemoryError::InvalidValue(CoreError::InvalidTrit(2)))
        );
        assert!(memory.regions().is_empty());
        assert_eq!(memory.allocated_bank_count(), 0);

        memory.load_region(region(0, 2, RW), &[1, 0]).unwrap();
        memory.load_region(region(2, 3, X), &[-1]).unwrap();
        assert_eq!(memory.read_trit(2), Err(MemoryError::AccessViolation(2)));
        assert_eq!(memory.fetch_trits(2, 3), Ok(vec![-1, 0, 0]));
        assert_eq!(
            memory.fetch_trits(1, 2),
            Err(MemoryError::AccessViolation(1))
        );
        assert_eq!(
            memory.write_trits(0, &[0, 0, 0]),
            Err(MemoryError::AccessViolation(2))
        );
        assert_eq!(
            memory.write_trits(0, &[0, 2]),
            Err(MemoryError::InvalidValue(CoreError::InvalidTrit(2)))
        );
        assert_eq!(
            memory.write_int(0, Width::W3, 2),
            Err(MemoryError::AccessViolation(2))
        );
        assert_eq!(
            memory.write_int(0, Width::W1, 2),
            Err(MemoryError::InvalidValue(CoreError::IntegerOutOfRange))
        );
        assert_eq!(memory.read_trits(0, 2), Ok(vec![1, 0]));
    }
}
