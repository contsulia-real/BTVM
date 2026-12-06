//! Trit-addressed memory with independent protection and sparse storage.

use std::fmt;

use crate::core::{BANK_SIZE, CoreError, H, Trit, validate_trit};
use crate::host::SysError;

mod access;
mod bank;
mod coherence;
#[cfg(test)]
mod tests;

pub use bank::PackedBank;
use bank::{BANK_SHARDS, BankShard};
pub use coherence::BankResidency;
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
        if let Some(next) = self.regions.get(index)
            && next.start < end
        {
            return Err(MemoryError::OverlappingRegion(next.start));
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

    pub(crate) fn find_any_gap(&self, len: i64) -> Result<i64, SysError> {
        if len < 1 || i128::from(len) > i128::from(H) * 2 {
            return Err(SysError::Enomem);
        }
        self.find_gap(DYNAMIC_MAP_BASE, H + 1, len)
            .or_else(|| self.find_gap(-H + 1, H + 1, len))
            .ok_or(SysError::Enomem)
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
        if perms.exec {
            self.refresh_exec_metadata();
        }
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
        let touched_exec = self.intersects_exec_region(addr, len);
        self.regions = updated;
        if touched_exec {
            self.refresh_exec_metadata();
        }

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
                bank.mark_host_write();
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
        let touched_exec = perms.exec || self.intersects_exec_region(addr, len);
        self.regions = updated;
        if touched_exec {
            self.refresh_exec_metadata();
        }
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

    /// Returns the single mapped region covering `[start, start + len)`, if one exists.
    pub(crate) fn region_containing(&self, start: i64, len: i64) -> Option<MemoryRegion> {
        if !(-H..=H).contains(&start) || len < 1 || len > H - start + 1 {
            return None;
        }
        let end = start + len;
        let idx = if self.regions.len() <= 8 {
            self.regions
                .iter()
                .position(|region| region.end() > start)?
        } else {
            self.regions.partition_point(|region| region.end() <= start)
        };
        self.regions
            .get(idx)
            .copied()
            .filter(|region| region.start <= start && end <= region.end())
    }

    /// Checks a nonempty `i64` range whose bounds fit `i64` arithmetic without `i128` widening.
    pub(crate) fn check_range_i64(
        &self,
        start: i64,
        len: i64,
        access: AccessKind,
    ) -> Result<(), MemoryError> {
        if !(-H..=H).contains(&start) {
            return Err(MemoryError::AddressOverflow(i128::from(start)));
        }
        if len < 1 {
            return Err(MemoryError::InvalidLength(i128::from(len)));
        }
        if len > H - start + 1 {
            return Err(MemoryError::AddressOverflow(i128::from(H) + 1));
        }
        self.check_range_bounded(start, start + len, access)
    }

    fn check_range_bounded(
        &self,
        mut cursor: i64,
        end: i64,
        access: AccessKind,
    ) -> Result<(), MemoryError> {
        let index = if self.regions.len() <= 8 {
            let mut found = self.regions.len();
            for (i, region) in self.regions.iter().enumerate() {
                if region.end() > cursor {
                    if region.start <= cursor && end <= region.end() {
                        return if region.perms.allows(access) {
                            Ok(())
                        } else {
                            Err(MemoryError::AccessViolation(cursor))
                        };
                    }
                    found = i;
                    break;
                }
            }
            found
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

    /// Checks a nonempty range in increasing address order after validating both endpoints.
    pub fn check_range(
        &self,
        start: i128,
        len: i128,
        access: AccessKind,
    ) -> Result<(), MemoryError> {
        let (cursor, end) = Self::range_bounds(start, len)?;
        self.check_range_bounded(cursor, end, access)
    }
}
