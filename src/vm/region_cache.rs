//! Cached permission regions and shared scalar memory/BTF helpers for fast & JIT loops.

use crate::btf::{self, DecodedFloat, FloatFormat};
use crate::memory::{AccessKind, Memory};

#[derive(Clone, Copy, Default)]
struct CachedRegion {
    start: i64,
    end: i64,
    read: bool,
    write: bool,
}

#[derive(Default)]
pub(super) struct RegionCache {
    rw: [CachedRegion; 2],
    ro: CachedRegion,
}

impl RegionCache {
    #[inline(always)]
    pub(super) fn check_read(&mut self, memory: &Memory, start: i64, len: i64) -> bool {
        let end = start + len;
        if self.rw[0].read && self.rw[0].start <= start && end <= self.rw[0].end {
            return true;
        }
        if self.rw[1].read && self.rw[1].start <= start && end <= self.rw[1].end {
            self.rw.swap(0, 1);
            return true;
        }
        if self.ro.read && self.ro.start <= start && end <= self.ro.end {
            return true;
        }
        self.miss(memory, start, len, AccessKind::Read)
    }

    #[inline(always)]
    pub(super) fn check_write(&mut self, memory: &Memory, start: i64, len: i64) -> bool {
        let end = start + len;
        if self.rw[0].write && self.rw[0].start <= start && end <= self.rw[0].end {
            return true;
        }
        if self.rw[1].write && self.rw[1].start <= start && end <= self.rw[1].end {
            self.rw.swap(0, 1);
            return true;
        }
        self.miss(memory, start, len, AccessKind::Write)
    }

    #[cold]
    #[inline(never)]
    fn miss(&mut self, memory: &Memory, start: i64, len: i64, access: AccessKind) -> bool {
        if let Some(region) = memory.region_containing(start, len) {
            let ok = region.perms.allows(access);
            let cached = CachedRegion {
                start: region.start,
                end: region.start + region.len,
                read: region.perms.read,
                write: region.perms.write,
            };
            if region.perms.write {
                self.rw[1] = self.rw[0];
                self.rw[0] = cached;
            } else if region.perms.read {
                self.ro = cached;
            }
            return ok;
        }
        memory.check_range_i64(start, len, access).is_ok()
    }
}

#[inline(always)]
pub(super) fn disjoint_or_same(a: i64, b: i64, w: i64) -> bool {
    a == b || (a - b).abs() >= w
}

#[inline(always)]
pub(super) fn ranges_overlap(a: i64, aw: i64, b: i64, bw: i64) -> bool {
    a < b + bw && b < a + aw
}

#[inline]
pub(super) fn read_float(memory: &mut Memory, addr: i64, fmt: FloatFormat) -> DecodedFloat {
    match fmt {
        FloatFormat::Float27 => {
            let mut buf = [0; 27];
            memory.read_trits_into_exclusive_unchecked(addr, &mut buf);
            btf::decode27_unchecked(&buf)
        }
        FloatFormat::Float54 => {
            let mut buf = [0; 54];
            memory.read_trits_into_exclusive_unchecked(addr, &mut buf);
            btf::decode54_unchecked(&buf)
        }
    }
}

#[inline]
pub(super) fn write_float(memory: &mut Memory, addr: i64, fmt: FloatFormat, value: DecodedFloat) {
    match fmt {
        FloatFormat::Float27 => memory.write_trits_valid_unchecked(addr, &btf::encode27(value)),
        FloatFormat::Float54 => memory.write_trits_valid_unchecked(addr, &btf::encode54(value)),
    }
}
