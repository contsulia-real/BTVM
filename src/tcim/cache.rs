use crate::isa::DecodedInstruction;

const DECODE_CACHE_SIZE: usize = 4096;

#[derive(Clone, Copy)]
struct DecodeCacheEntry {
    pc: i64,
    epoch: u64,
    instr: DecodedInstruction,
}

impl DecodeCacheEntry {
    const EMPTY: Self = Self {
        pc: 0,
        epoch: 0,
        instr: DecodedInstruction::DUMMY,
    };
}

pub(crate) struct DecodeCache {
    entries: Box<[DecodeCacheEntry; DECODE_CACHE_SIZE]>,
}

impl Default for DecodeCache {
    fn default() -> Self {
        Self::new()
    }
}

impl DecodeCache {
    pub(crate) fn new() -> Self {
        let boxed = vec![DecodeCacheEntry::EMPTY; DECODE_CACHE_SIZE]
            .into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| unreachable!("fixed cache capacity"));
        Self { entries: boxed }
    }

    #[inline(always)]
    fn slot_index(pc: i64) -> usize {
        ((pc as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 52) as usize
    }

    #[inline(always)]
    pub(super) fn get(&self, pc: i64, epoch: u64) -> Option<&DecodedInstruction> {
        let entry = &self.entries[Self::slot_index(pc)];
        (entry.epoch == epoch && entry.pc == pc).then_some(&entry.instr)
    }

    #[inline(always)]
    pub(super) fn insert(&mut self, pc: i64, epoch: u64, instr: DecodedInstruction) {
        self.entries[Self::slot_index(pc)] = DecodeCacheEntry { pc, epoch, instr };
    }
}
