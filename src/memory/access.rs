use std::ops::RangeInclusive;

use crate::core::{
    BANK_SIZE, CoreError, H, M, N, Trit, Width, ZERO_PACKED_BYTE, encode_balanced_into,
    encode_int_unchecked, mul_mod, validate_trit,
};
use crate::isa::Opcode;

use super::bank::alloc_bank;
use super::{AccessKind, BANK_SHARDS, BankShard, Memory, MemoryError, PackedBank};

#[inline]
fn compute_w27_op(op: Opcode, a: i64, b: i64) -> i64 {
    match op {
        Opcode::ADD => {
            let mut sum = a + b;
            if sum > H {
                sum -= M;
            } else if sum < -H {
                sum += M;
            }
            sum
        }
        Opcode::SUB => {
            let mut diff = a - b;
            if diff > H {
                diff -= M;
            } else if diff < -H {
                diff += M;
            }
            diff
        }
        Opcode::MUL => mul_mod(a, b, 27),
        _ => unreachable!("compute_w27_op only supports ADD/SUB/MUL"),
    }
}

impl Memory {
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

    pub(super) fn shard(&self, id: i64) -> &BankShard {
        &self.banks[(id as usize) & (BANK_SHARDS - 1)]
    }

    pub(super) fn shard_mut(&mut self, id: i64) -> &mut BankShard {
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
        let bank = map.entry(id).or_insert_with(alloc_bank);
        bank.mark_host_write();
        Some(write(bank.get_mut().unwrap()))
    }

    fn exclusive_bank(&mut self, id: i64, create: bool) -> Option<&mut PackedBank> {
        let banks = self.shard_mut(id).banks.get_mut().unwrap();
        let bank = if create {
            banks.entry(id).or_insert_with(alloc_bank)
        } else {
            banks.get_mut(&id)?
        };
        if create {
            bank.mark_host_write();
        }
        Some(bank.get_mut().unwrap())
    }

    fn exclusive_bank_write(&mut self, id: i64, create: bool) -> Option<&mut PackedBank> {
        let banks = self.shard_mut(id).banks.get_mut().unwrap();
        let bank = if create {
            banks.entry(id).or_insert_with(alloc_bank)
        } else {
            banks.get_mut(&id)?
        };
        bank.mark_host_write();
        Some(bank.get_mut().unwrap())
    }

    pub fn bank_residency(&self, bank_id: i64) -> super::BankResidency {
        self.shard(bank_id)
            .banks
            .read()
            .unwrap()
            .get(&bank_id)
            .map_or(super::BankResidency::HostOnly, |slot| slot.residency())
    }

    pub fn set_bank_residency(&self, bank_id: i64, state: super::BankResidency) {
        if let Some(slot) = self.shard(bank_id).banks.read().unwrap().get(&bank_id) {
            slot.set_residency(state);
        }
    }

    #[cfg(feature = "gpu")]
    pub(crate) fn set_range_residency(&self, start: i64, len: i64, state: super::BankResidency) {
        if len <= 0 {
            return;
        }
        let (first, _) = Self::bank_location(start);
        let (last, _) = Self::bank_location(start + len - 1);
        for id in first..=last {
            self.set_bank_residency(id, state);
        }
    }

    #[cfg(feature = "gpu")]
    pub(crate) fn range_any_host_dirty(&self, start: i64, len: i64) -> bool {
        if len <= 0 {
            return false;
        }
        let (first, _) = Self::bank_location(start);
        let (last, _) = Self::bank_location(start + len - 1);
        for id in first..=last {
            if self.bank_residency(id) == super::BankResidency::HostDirty {
                return true;
            }
        }
        false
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
        if let Some(bank) = self.exclusive_bank_write(id, !zero) {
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
        self.with_shared_write_bank(id, !zero, |bank| {
            write(&mut bank.bytes[range]);
        });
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
        if let Some(bank) = self.exclusive_bank_write(bank, trit != 0) {
            bank.set(offset, trit);
        }
    }

    pub(crate) fn read_trit_exclusive_unchecked(&mut self, address: i64) -> Trit {
        let (bank, offset) = Self::bank_location(address);
        self.exclusive_bank(bank, false)
            .map_or(0, |bank| bank.get(offset))
    }

    pub(crate) fn write_trit_valid_shared_unchecked(&self, address: i64, trit: Trit) {
        let (bank, offset) = Self::bank_location(address);
        debug_assert!(validate_trit(trit).is_ok());
        self.with_shared_write_bank(bank, trit != 0, |bank| bank.set(offset, trit));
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
            if let Some(bank) =
                self.exclusive_bank_write(bank, matches!(first_nonzero, Some(-1 | 1)))
            {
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

    pub(crate) fn write_trits_valid_unchecked(&mut self, mut start: i64, mut src: &[Trit]) {
        while !src.is_empty() {
            let (bank, offset) = Self::bank_location(start);
            let len = src.len().min(BANK_SIZE as usize - offset);
            let (chunk, rest) = src.split_at(len);
            let has_nonzero = chunk.iter().any(|&trit| trit != 0);
            if let Some(bank) = self.exclusive_bank_write(bank, has_nonzero) {
                bank.write_slice_valid(offset, chunk);
            }
            start += len as i64;
            src = rest;
        }
    }

    pub(crate) fn write_trits_valid_shared_unchecked(&self, mut start: i64, mut src: &[Trit]) {
        while !src.is_empty() {
            let (bank, offset) = Self::bank_location(start);
            let len = src.len().min(BANK_SIZE as usize - offset);
            let (chunk, rest) = src.split_at(len);
            let has_nonzero = chunk.iter().any(|&trit| trit != 0);
            self.with_shared_write_bank(bank, has_nonzero, |bank| {
                bank.write_slice_valid(offset, chunk);
            });
            start += len as i64;
            src = rest;
        }
    }

    pub(crate) fn write_int_valid_unchecked(&mut self, start: i64, width: Width, value: i64) {
        if width == Width::W1 {
            self.write_trit_unchecked(start, value as Trit);
            return;
        }
        let (bank, offset) = Self::bank_location(start);
        let wt = width.trits() as usize;
        if offset + wt <= BANK_SIZE as usize {
            if let Some(bank) = self.exclusive_bank_write(bank, value != 0) {
                match width {
                    Width::W27 => bank.write_w27(offset, value),
                    Width::W9 => bank.write_w9(offset, value),
                    Width::W3 => bank.write_w3(offset, value),
                    Width::W1 => unreachable!(),
                }
            }
            return;
        }
        let mut data = [0; N as usize];
        let data = &mut data[..wt];
        encode_int_unchecked(value, data);
        self.write_trits_valid_unchecked(start, data);
    }

    pub(crate) fn write_int_valid_shared_unchecked(&self, start: i64, width: Width, value: i64) {
        if width == Width::W1 {
            self.write_trit_valid_shared_unchecked(start, value as Trit);
            return;
        }
        let (bank, offset) = Self::bank_location(start);
        let wt = width.trits() as usize;
        if offset + wt <= BANK_SIZE as usize {
            self.with_shared_write_bank(bank, value != 0, |bank| match width {
                Width::W27 => bank.write_w27(offset, value),
                Width::W9 => bank.write_w9(offset, value),
                Width::W3 => bank.write_w3(offset, value),
                Width::W1 => unreachable!(),
            });
            return;
        }
        let mut data = [0; N as usize];
        let data = &mut data[..wt];
        encode_int_unchecked(value, data);
        self.write_trits_valid_shared_unchecked(start, data);
    }

    #[inline]
    pub(crate) fn read_pair_w27_exclusive(&mut self, a: i64, b: i64) -> (i64, i64) {
        let (bank_a, off_a) = Self::bank_location(a);
        let (bank_b, off_b) = Self::bank_location(b);
        if bank_a == bank_b && off_a + 27 <= BANK_SIZE as usize && off_b + 27 <= BANK_SIZE as usize
        {
            return match self.exclusive_bank(bank_a, false) {
                Some(bank) => (bank.read_w27(off_a), bank.read_w27(off_b)),
                None => (0, 0),
            };
        }
        (
            self.read_int_exclusive_unchecked(a, Width::W27),
            self.read_int_exclusive_unchecked(b, Width::W27),
        )
    }

    #[inline]
    pub(crate) fn copy_w27_exclusive(&mut self, dst: i64, src: i64) {
        let (bank_d, off_d) = Self::bank_location(dst);
        let (bank_s, off_s) = Self::bank_location(src);
        if bank_d == bank_s && off_d + 27 <= BANK_SIZE as usize && off_s + 27 <= BANK_SIZE as usize
        {
            if let Some(bank) = self.exclusive_bank_write(bank_d, false) {
                let value = bank.read_w27(off_s);
                bank.write_w27(off_d, value);
            }
            return;
        }
        let value = self.read_int_exclusive_unchecked(src, Width::W27);
        self.write_int_valid_unchecked(dst, Width::W27, value);
    }

    #[inline]
    pub(crate) fn exec_add_sub_mul_w27_exclusive(&mut self, op: Opcode, dst: i64, a: i64, b: i64) {
        let (bank_d, off_d) = Self::bank_location(dst);
        let (bank_a, off_a) = Self::bank_location(a);
        let (bank_b, off_b) = Self::bank_location(b);
        if bank_d == bank_a
            && bank_d == bank_b
            && off_d + 27 <= BANK_SIZE as usize
            && off_a + 27 <= BANK_SIZE as usize
            && off_b + 27 <= BANK_SIZE as usize
        {
            if let Some(bank) = self.exclusive_bank_write(bank_d, false) {
                let va = bank.read_w27(off_a);
                let vb = bank.read_w27(off_b);
                let res = compute_w27_op(op, va, vb);
                bank.write_w27(off_d, res);
            }
            return;
        }
        let (va, vb) = self.read_pair_w27_exclusive(a, b);
        let res = compute_w27_op(op, va, vb);
        self.write_int_valid_unchecked(dst, Width::W27, res);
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
        if width == Width::W1 {
            return i64::from(self.read_trit_unchecked(start));
        }
        let (bank, offset) = Self::bank_location(start);
        let wt = width.trits() as usize;
        if offset + wt <= BANK_SIZE as usize {
            return self
                .shard(bank)
                .banks
                .read()
                .unwrap()
                .get(&bank)
                .map_or(0, |bank| {
                    let b = bank.read().unwrap();
                    match width {
                        Width::W27 => b.read_w27(offset),
                        Width::W9 => b.read_w9(offset),
                        Width::W3 => b.read_w3(offset),
                        Width::W1 => unreachable!(),
                    }
                });
        }
        Self::read_int_by(width, |trits| self.read_trits_into_unchecked(start, trits))
    }

    pub(crate) fn read_int_exclusive_unchecked(&mut self, start: i64, width: Width) -> i64 {
        if width == Width::W1 {
            return i64::from(self.read_trit_exclusive_unchecked(start));
        }
        let (bank, offset) = Self::bank_location(start);
        let wt = width.trits() as usize;
        if offset + wt <= BANK_SIZE as usize {
            return self
                .exclusive_bank(bank, false)
                .map_or(0, |bank| match width {
                    Width::W27 => bank.read_w27(offset),
                    Width::W9 => bank.read_w9(offset),
                    Width::W3 => bank.read_w3(offset),
                    Width::W1 => unreachable!(),
                });
        }
        Self::read_int_by(width, |trits| {
            self.read_trits_into_exclusive_unchecked(start, trits);
        })
    }

    pub(crate) fn read_w27_batch(&self, start: i64, dst: &mut [i64]) {
        let mut cursor = 0;
        let len = dst.len();
        while cursor < len {
            let addr = start + (cursor as i64) * 27;
            let (bank_id, offset) = Self::bank_location(addr);
            let count = ((BANK_SIZE as usize - offset) / 27).min(len - cursor);
            if count > 0 {
                if let Some(bank) = self.shard(bank_id).banks.read().unwrap().get(&bank_id) {
                    let guard = bank.read().unwrap();
                    guard.read_w27_batch(offset, &mut dst[cursor..cursor + count]);
                } else {
                    dst[cursor..cursor + count].fill(0);
                }
                cursor += count;
            } else {
                dst[cursor] = self.read_int_unchecked(addr, Width::W27);
                cursor += 1;
            }
        }
    }

    pub(crate) fn read_w27_batch_exclusive(&mut self, start: i64, dst: &mut [i64]) {
        let mut cursor = 0;
        let len = dst.len();
        while cursor < len {
            let addr = start + (cursor as i64) * 27;
            let (bank_id, offset) = Self::bank_location(addr);
            let count = ((BANK_SIZE as usize - offset) / 27).min(len - cursor);
            if count > 0 {
                if let Some(bank) = self.exclusive_bank(bank_id, false) {
                    bank.read_w27_batch(offset, &mut dst[cursor..cursor + count]);
                } else {
                    dst[cursor..cursor + count].fill(0);
                }
                cursor += count;
            } else {
                dst[cursor] = self.read_int_exclusive_unchecked(addr, Width::W27);
                cursor += 1;
            }
        }
    }

    pub(crate) fn write_w27_batch(&mut self, start: i64, src: &[i64]) {
        let mut cursor = 0;
        let len = src.len();
        while cursor < len {
            let addr = start + (cursor as i64) * 27;
            let (bank_id, offset) = Self::bank_location(addr);
            let count = ((BANK_SIZE as usize - offset) / 27).min(len - cursor);
            if count > 0 {
                let slice = &src[cursor..cursor + count];
                let all_zero = slice.iter().all(|&v| v == 0);
                if let Some(bank) = self.exclusive_bank_write(bank_id, !all_zero) {
                    bank.write_w27_batch(offset, slice);
                }
                cursor += count;
            } else {
                self.write_int_valid_unchecked(addr, Width::W27, src[cursor]);
                cursor += 1;
            }
        }
    }

    pub(crate) fn write_w27_batch_shared(&self, start: i64, src: &[i64]) {
        let mut cursor = 0;
        let len = src.len();
        while cursor < len {
            let addr = start + (cursor as i64) * 27;
            let (bank_id, offset) = Self::bank_location(addr);
            let count = ((BANK_SIZE as usize - offset) / 27).min(len - cursor);
            if count > 0 {
                let slice = &src[cursor..cursor + count];
                let all_zero = slice.iter().all(|&v| v == 0);
                self.with_shared_write_bank(bank_id, !all_zero, |bank| {
                    bank.write_w27_batch(offset, slice);
                });
                cursor += count;
            } else {
                self.write_int_valid_shared_unchecked(addr, Width::W27, src[cursor]);
                cursor += 1;
            }
        }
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
