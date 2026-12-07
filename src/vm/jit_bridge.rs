//! Safe bridge connecting `Vm` / `BlockCache` to `btvm_jit::JitEngine`.

mod region;

use btvm_jit::JitEngine;
use btvm_jit::ir::{JitExitKind, JitFloatOpCode, JitHost, JitTier};
use btvm_jit::is_supported;

use crate::btf::{self, FloatFormat};
use crate::core::{Trit, Width};
use crate::memory::Memory;
use crate::tcim::BlockCache;

use super::fast::FastExit;
use super::region_cache::{RegionCache, disjoint_or_same, ranges_overlap, read_float, write_float};
use super::{Controller, ExecState};
use region::build_jit_region;

const HIT_TABLE_SIZE: usize = 256;
const JIT_STEP_BUDGET: u64 = 1_000_000;
const MAX_JIT_CHAIN: usize = 64;

#[inline]
fn hit_index(pc: i64) -> usize {
    ((pc.cast_unsigned()).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 56) as usize
}

#[derive(Clone, Copy, Default)]
struct HitSlot {
    pc: i64,
    epoch: u64,
    count: u32,
    failed: bool,
    from_call: bool,
}

pub(super) struct VmJitState {
    enabled: bool,
    any_hot: bool,
    threshold: u32,
    max_regions: usize,
    engine: Option<JitEngine>,
    hits: [HitSlot; HIT_TABLE_SIZE],
}

impl VmJitState {
    pub(super) fn new(enabled: bool, threshold: u32, max_regions: usize) -> Self {
        Self {
            enabled: enabled && is_supported(),
            any_hot: false,
            threshold: threshold.max(1),
            max_regions: max_regions.max(1),
            engine: None,
            hits: [HitSlot::default(); HIT_TABLE_SIZE],
        }
    }

    #[inline]
    pub(super) fn tier1_threshold(&self) -> u32 {
        self.threshold.max(1)
    }

    #[inline]
    pub(super) fn tier2_threshold(&self) -> u32 {
        self.threshold.saturating_mul(4).max(1)
    }

    pub(super) fn reconfigure(&mut self, enabled: bool, threshold: u32, max_regions: usize) {
        self.enabled = enabled && is_supported();
        self.threshold = threshold.max(1);
        let max_regions = max_regions.max(1);
        if self.max_regions != max_regions {
            self.max_regions = max_regions;
            self.engine = None;
        }
        let tier1 = self.tier1_threshold();
        self.any_hot =
            self.engine.is_some() || self.hits.iter().any(|s| !s.failed && s.count >= tier1);
    }

    #[inline]
    pub(super) fn record_hot_target(&mut self, pc: i64, epoch: u64, delta: u32, from_call: bool) {
        let idx = hit_index(pc);
        let slot = &mut self.hits[idx];
        if slot.pc != pc || slot.epoch != epoch {
            *slot = HitSlot {
                pc,
                epoch,
                count: delta,
                failed: false,
                from_call,
            };
        } else {
            slot.count = slot.count.saturating_add(delta);
            slot.from_call |= from_call;
        }
        if !slot.failed && slot.count >= self.tier1_threshold() {
            self.any_hot = true;
        }
    }

    #[inline]
    pub(super) fn record_loop_backedge(&mut self, pc: i64, epoch: u64, delta: u32) {
        self.record_hot_target(pc, epoch, delta, false);
    }

    #[inline]
    pub(super) fn mark_failed(&mut self, pc: i64, epoch: u64) {
        let idx = hit_index(pc);
        self.hits[idx] = HitSlot {
            pc,
            epoch,
            count: 0,
            failed: true,
            from_call: false,
        };
    }
}

struct VmJitHost<'a> {
    mem: &'a mut Memory,
    cache: &'a mut RegionCache,
}

fn to_width(w: u8) -> Width {
    match w {
        1 => Width::W1,
        3 => Width::W3,
        9 => Width::W9,
        _ => Width::W27,
    }
}

fn to_fmt(f: u8) -> FloatFormat {
    if f == 0 {
        FloatFormat::Float27
    } else {
        FloatFormat::Float54
    }
}

impl JitHost for VmJitHost<'_> {
    fn check_region_rw(&mut self, start: i64, len: i64, write: bool) -> bool {
        if write {
            self.cache.check_write(self.mem, start, len)
        } else {
            self.cache.check_read(self.mem, start, len)
        }
    }

    fn read_checked(&mut self, addr: i64, width: u8, ok: &mut bool) -> i64 {
        let w = to_width(width);
        if !self.cache.check_read(self.mem, addr, i64::from(w.trits())) {
            *ok = false;
            return 0;
        }
        *ok = true;
        self.mem.read_int_exclusive_unchecked(addr, w)
    }

    fn write_checked(&mut self, addr: i64, width: u8, val: i64) -> bool {
        let w = to_width(width);
        if !self.cache.check_write(self.mem, addr, i64::from(w.trits())) {
            return false;
        }
        self.mem.write_int_valid_unchecked(addr, w, val);
        true
    }

    fn read_unchecked(&mut self, addr: i64, width: u8) -> i64 {
        self.mem.read_int_exclusive_unchecked(addr, to_width(width))
    }

    fn write_unchecked(&mut self, addr: i64, width: u8, val: i64) {
        self.mem
            .write_int_valid_unchecked(addr, to_width(width), val);
    }

    fn copy_small_checked(&mut self, dst: i64, src: i64, len: u8) -> bool {
        let l = i64::from(len);
        if !self.cache.check_write(self.mem, dst, l) || !self.cache.check_read(self.mem, src, l) {
            return false;
        }
        if l == 27 {
            self.mem.copy_w27_exclusive(dst, src);
            return true;
        }
        let mut buf = [0 as Trit; 255];
        let slice = &mut buf[..len as usize];
        self.mem.read_trits_into_exclusive_unchecked(src, slice);
        self.mem.write_trits_valid_unchecked(dst, slice);
        true
    }

    fn float_op(
        &mut self,
        op: u8,
        fmt_a: u8,
        fmt_b: u8,
        dst: i64,
        a: i64,
        b: i64,
        has_b: bool,
    ) -> bool {
        let fa_fmt = to_fmt(fmt_a);
        let fb_fmt = to_fmt(fmt_b);
        let fw = fa_fmt.total() as i64;
        if op == JitFloatOpCode::Itof as u8 {
            if !self.cache.check_write(self.mem, dst, fw) || !self.cache.check_read(self.mem, a, 27)
            {
                return false;
            }
            let bad = if fw == 27 {
                !disjoint_or_same(dst, a, 27)
            } else {
                ranges_overlap(dst, fw, a, 27)
            };
            if bad {
                return false;
            }
            let v = self.mem.read_int_exclusive_unchecked(a, Width::W27);
            write_float(self.mem, dst, fa_fmt, btf::itof(v, fa_fmt));
            return true;
        }
        if op == JitFloatOpCode::Ftoi as u8 {
            if !self.cache.check_write(self.mem, dst, 27) || !self.cache.check_read(self.mem, a, fw)
            {
                return false;
            }
            let bad = if fw == 27 {
                !disjoint_or_same(dst, a, 27)
            } else {
                ranges_overlap(dst, 27, a, fw)
            };
            if bad {
                return false;
            }
            let Ok(v) = btf::ftoi(read_float(self.mem, a, fa_fmt)) else {
                return false;
            };
            self.mem.write_int_valid_unchecked(dst, Width::W27, v);
            return true;
        }
        if op == JitFloatOpCode::Fcvt as u8 {
            let dw = fb_fmt.total() as i64;
            if !self.cache.check_write(self.mem, dst, dw)
                || !self.cache.check_read(self.mem, a, fw)
                || ranges_overlap(dst, dw, a, fw)
            {
                return false;
            }
            let va = read_float(self.mem, a, fa_fmt);
            write_float(self.mem, dst, fb_fmt, btf::fcvt(va, fa_fmt, fb_fmt));
            return true;
        }
        if op == JitFloatOpCode::Fclass as u8 {
            if !self.cache.check_write(self.mem, dst, 3)
                || !self.cache.check_read(self.mem, a, fw)
                || ranges_overlap(dst, 3, a, fw)
            {
                return false;
            }
            let cls = btf::fclass(read_float(self.mem, a, fa_fmt));
            self.mem
                .write_int_valid_unchecked(dst, Width::W3, i64::from(cls));
            return true;
        }
        if has_b {
            if !self.cache.check_write(self.mem, dst, fw)
                || !self.cache.check_read(self.mem, a, fw)
                || !self.cache.check_read(self.mem, b, fw)
                || !disjoint_or_same(dst, a, fw)
                || !disjoint_or_same(dst, b, fw)
            {
                return false;
            }
            let va = read_float(self.mem, a, fa_fmt);
            let vb = read_float(self.mem, b, fa_fmt);
            let res = match op {
                0 => btf::fadd(va, vb, fa_fmt),
                1 => btf::fsub(va, vb, fa_fmt),
                2 => btf::fmul(va, vb, fa_fmt),
                3 => btf::fdiv(va, vb, fa_fmt),
                _ => return false,
            };
            write_float(self.mem, dst, fa_fmt, res);
            true
        } else {
            if !self.cache.check_write(self.mem, dst, fw)
                || !self.cache.check_read(self.mem, a, fw)
                || !disjoint_or_same(dst, a, fw)
            {
                return false;
            }
            let va = read_float(self.mem, a, fa_fmt);
            let res = match op {
                4 => btf::fneg(va),
                5 => btf::fabs(va),
                6 => btf::fsqrt(va, fa_fmt),
                _ => return false,
            };
            write_float(self.mem, dst, fa_fmt, res);
            true
        }
    }

    fn fcmp_op(&mut self, fmt: u8, rel: i64, ord: i64, a: i64, b: i64) -> bool {
        let f = to_fmt(fmt);
        let w = f.total() as i64;
        if !self.cache.check_write(self.mem, rel, 1)
            || !self.cache.check_write(self.mem, ord, 1)
            || !self.cache.check_read(self.mem, a, w)
            || !self.cache.check_read(self.mem, b, w)
            || rel == ord
            || ranges_overlap(rel, 1, a, w)
            || ranges_overlap(rel, 1, b, w)
            || ranges_overlap(ord, 1, a, w)
            || ranges_overlap(ord, 1, b, w)
        {
            return false;
        }
        let fa = read_float(self.mem, a, f);
        let fb = read_float(self.mem, b, f);
        let (r, o) = btf::fcmp(fa, fb);
        self.mem.write_trit_unchecked(rel, r);
        self.mem.write_trit_unchecked(ord, o);
        true
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
pub(super) fn try_run_jit(
    jit_state: &mut VmJitState,
    mem: &mut Memory,
    block_cache: &mut BlockCache,
    reg_cache: &mut RegionCache,
    pc: &mut i64,
    fp: &mut i64,
    steps: &mut u64,
    controllers: &mut [Controller],
    executed_steps: &mut u64,
) -> Option<FastExit> {
    if !jit_state.enabled || !jit_state.any_hot || mem.has_writable_exec() {
        return None;
    }
    let epoch = mem.code_epoch();
    let tier1_threshold = jit_state.tier1_threshold();
    let tier2_threshold = jit_state.tier2_threshold();

    for chain_iter in 0..MAX_JIT_CHAIN {
        let entry_pc = *pc;
        let idx = hit_index(entry_pc);
        let slot = jit_state.hits[idx];
        if slot.pc == entry_pc && slot.epoch == epoch && slot.failed {
            return None;
        }
        let tier = jit_state
            .engine
            .as_ref()
            .and_then(|e| e.compiled_tier(entry_pc, epoch));
        let needs_compile = match tier {
            Some(JitTier::Optimized) => None,
            Some(JitTier::Baseline) => {
                (slot.pc == entry_pc && slot.epoch == epoch && slot.count >= tier2_threshold)
                    .then_some(JitTier::Optimized)
            }
            None => {
                if chain_iter > 0
                    || slot.pc != entry_pc
                    || slot.epoch != epoch
                    || slot.count < tier1_threshold
                {
                    return None;
                }
                Some(if slot.count >= tier2_threshold {
                    JitTier::Optimized
                } else {
                    JitTier::Baseline
                })
            }
        };
        if let Some(target_tier) = needs_compile {
            if jit_state.engine.is_none() {
                match JitEngine::try_new_with_limit(jit_state.max_regions) {
                    Ok(eng) => jit_state.engine = Some(eng),
                    Err(_) => {
                        jit_state.enabled = false;
                        return None;
                    }
                }
            }
            let allow_acyclic = slot.pc == entry_pc
                && slot.epoch == epoch
                && slot.from_call
                && slot.count >= tier2_threshold;
            if let Some(region) = build_jit_region(entry_pc, mem, block_cache, allow_acyclic) {
                if jit_state
                    .engine
                    .as_mut()
                    .unwrap()
                    .compile_with_tier(&region, target_tier)
                    .is_err()
                    && tier.is_none()
                {
                    jit_state.mark_failed(entry_pc, epoch);
                    return None;
                }
            } else if tier.is_none() {
                jit_state.mark_failed(entry_pc, epoch);
                return None;
            }
        }

        let mut host = VmJitHost {
            mem,
            cache: reg_cache,
        };
        let engine = jit_state.engine.as_ref().unwrap();
        let active_tier = engine
            .compiled_tier(entry_pc, epoch)
            .unwrap_or(JitTier::Baseline);
        let step_budget = if active_tier == JitTier::Baseline {
            u64::from(tier2_threshold).clamp(64, 32_768)
        } else {
            JIT_STEP_BUDGET
        };
        let res = engine.execute(entry_pc, epoch, *fp, step_budget, &mut host)?;
        if res.kind == JitExitKind::Fallback && res.steps == 0 && res.exit_pc == entry_pc {
            jit_state.mark_failed(entry_pc, epoch);
            return None;
        }
        if active_tier == JitTier::Baseline && res.steps > 0 {
            let hit = &mut jit_state.hits[idx];
            if hit.pc == entry_pc && hit.epoch == epoch {
                hit.count = hit
                    .count
                    .saturating_add(res.steps.min(u32::MAX as u64) as u32);
            }
        }
        *steps += res.steps;
        *fp = res.fp;
        *pc = res.exit_pc;
        match res.kind {
            JitExitKind::Halt => {
                controllers[0].pc = res.exit_pc;
                controllers[0].fp = res.fp;
                controllers[0].exec = ExecState::Halted;
                *executed_steps = *steps;
                return Some(FastExit::Done);
            }
            JitExitKind::Branch => {
                if jit_state
                    .engine
                    .as_ref()
                    .is_some_and(|e| e.has_compiled(*pc, epoch))
                {
                    continue;
                }
                return None;
            }
            JitExitKind::Fallback | JitExitKind::StepBudget => return None,
        }
    }
    None
}
