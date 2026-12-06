//! Single-controller fast execution loop backed by `BlockCache` and `RegionCache`.

use std::sync::Arc;

use crate::btf::{self, DecodedFloat, FloatFormat};
use crate::core::{self, H, Trit, Width};
use crate::isa::Opcode;
use crate::memory::{AccessKind, Memory};
use crate::tcim::{BlockCache, FastAddr, FastOpKind};

use super::{Controller, ExecState, ExecutionProfile, TraceBuffer, Vm};

pub(super) enum FastExit {
    Done,
    StepLimit,
    Fallback,
}

#[derive(Clone, Copy, Default)]
struct CachedRegion {
    start: i64,
    end: i64,
    read: bool,
    write: bool,
}

#[derive(Default)]
struct RegionCache {
    rw: [CachedRegion; 2],
    ro: CachedRegion,
}

impl RegionCache {
    #[inline(always)]
    fn check_read(&mut self, memory: &Memory, start: i64, len: i64) -> bool {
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
    fn check_write(&mut self, memory: &Memory, start: i64, len: i64) -> bool {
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

enum OpOutcome {
    Fallthrough,
    Branch(i64),
    Halt,
    Fallback,
}

#[inline(always)]
fn resolve_fast_addr(
    fp: i64,
    memory: &mut Memory,
    cache: &mut RegionCache,
    addr: FastAddr,
) -> Option<i64> {
    match addr {
        FastAddr::Abs(a) => Some(a),
        FastAddr::Fp(off) => {
            let ptr = fp + off;
            (-H..=H).contains(&ptr).then_some(ptr)
        }
        FastAddr::IndAbs(ptr) => {
            if !cache.check_read(memory, ptr, 27) {
                return None;
            }
            Some(memory.read_int_exclusive_unchecked(ptr, Width::W27))
        }
        FastAddr::IndFp(off) => {
            let ptr = fp + off;
            if !(-H..=H).contains(&ptr) || !cache.check_read(memory, ptr, 27) {
                return None;
            }
            Some(memory.read_int_exclusive_unchecked(ptr, Width::W27))
        }
    }
}

#[inline(always)]
fn disjoint_or_same(a: i64, b: i64, w: i64) -> bool {
    a == b || (a - b).abs() >= w
}

#[inline(always)]
fn ranges_overlap(a: i64, aw: i64, b: i64, bw: i64) -> bool {
    a < b + bw && b < a + aw
}

#[inline]
fn read_float(memory: &mut Memory, addr: i64, fmt: FloatFormat) -> DecodedFloat {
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
fn write_float(memory: &mut Memory, addr: i64, fmt: FloatFormat, value: DecodedFloat) {
    match fmt {
        FloatFormat::Float27 => memory.write_trits_valid_unchecked(addr, &btf::encode27(value)),
        FloatFormat::Float54 => memory.write_trits_valid_unchecked(addr, &btf::encode54(value)),
    }
}

#[inline]
fn read_int_pair(memory: &mut Memory, a: i64, b: i64, width: Width) -> (i64, i64) {
    if width == Width::W27 {
        memory.read_pair_w27_exclusive(a, b)
    } else {
        (
            memory.read_int_exclusive_unchecked(a, width),
            memory.read_int_exclusive_unchecked(b, width),
        )
    }
}

#[inline(always)]
fn execute_fast_op(
    memory: &mut Memory,
    cache: &mut RegionCache,
    fp: &mut i64,
    next_pc: i64,
    kind: FastOpKind,
) -> OpOutcome {
    match kind {
        FastOpKind::IntBin1 {
            op,
            width,
            dst,
            a,
            b,
        } => {
            let w = i64::from(width.trits());
            let Some(d) = resolve_fast_addr(*fp, memory, cache, dst) else {
                return OpOutcome::Fallback;
            };
            let Some(pa) = resolve_fast_addr(*fp, memory, cache, a) else {
                return OpOutcome::Fallback;
            };
            let Some(pb) = resolve_fast_addr(*fp, memory, cache, b) else {
                return OpOutcome::Fallback;
            };
            if !cache.check_write(memory, d, w)
                || !cache.check_read(memory, pa, w)
                || !cache.check_read(memory, pb, w)
                || !disjoint_or_same(d, pa, w)
                || !disjoint_or_same(d, pb, w)
            {
                return OpOutcome::Fallback;
            }
            if width == Width::W27 && matches!(op, Opcode::ADD | Opcode::SUB | Opcode::MUL) {
                memory.exec_add_sub_mul_w27_exclusive(op, d, pa, pb);
                return OpOutcome::Fallthrough;
            }
            let (va, vb) = read_int_pair(memory, pa, pb, width);
            let wt = width.trits();
            let res = match op {
                Opcode::ADD => core::add_mod(va, vb, wt),
                Opcode::SUB => core::sub_mod(va, vb, wt),
                Opcode::MUL => core::mul_mod(va, vb, wt),
                Opcode::DIV => {
                    if vb == 0 {
                        return OpOutcome::Fallback;
                    }
                    va / vb
                }
                Opcode::REM => {
                    if vb == 0 {
                        return OpOutcome::Fallback;
                    }
                    va % vb
                }
                _ => unreachable!(),
            };
            memory.write_int_valid_unchecked(d, width, res);
            OpOutcome::Fallthrough
        }
        FastOpKind::IntUn1 { op, width, dst, a } => {
            let src_w = i64::from(width.trits());
            let dst_w = if op == Opcode::SIGN { 1 } else { src_w };
            let Some(d) = resolve_fast_addr(*fp, memory, cache, dst) else {
                return OpOutcome::Fallback;
            };
            let Some(pa) = resolve_fast_addr(*fp, memory, cache, a) else {
                return OpOutcome::Fallback;
            };
            if !cache.check_write(memory, d, dst_w) || !cache.check_read(memory, pa, src_w) {
                return OpOutcome::Fallback;
            }
            if dst_w == src_w {
                if !disjoint_or_same(d, pa, src_w) {
                    return OpOutcome::Fallback;
                }
            } else if ranges_overlap(d, dst_w, pa, src_w) {
                return OpOutcome::Fallback;
            }
            let va = memory.read_int_exclusive_unchecked(pa, width);
            match op {
                Opcode::NEG => memory.write_int_valid_unchecked(d, width, -va),
                Opcode::ABS => memory.write_int_valid_unchecked(d, width, va.abs()),
                Opcode::SIGN => memory.write_trit_unchecked(d, core::sign_trit(va)),
                _ => unreachable!(),
            }
            OpOutcome::Fallthrough
        }
        FastOpKind::Rel1 {
            op,
            width,
            dst,
            a,
            b,
        } => {
            let w = i64::from(width.trits());
            let Some(d) = resolve_fast_addr(*fp, memory, cache, dst) else {
                return OpOutcome::Fallback;
            };
            let Some(pa) = resolve_fast_addr(*fp, memory, cache, a) else {
                return OpOutcome::Fallback;
            };
            let Some(pb) = resolve_fast_addr(*fp, memory, cache, b) else {
                return OpOutcome::Fallback;
            };
            if !cache.check_write(memory, d, 1)
                || !cache.check_read(memory, pa, w)
                || !cache.check_read(memory, pb, w)
            {
                return OpOutcome::Fallback;
            }
            if w > 1 && (ranges_overlap(d, 1, pa, w) || ranges_overlap(d, 1, pb, w)) {
                return OpOutcome::Fallback;
            }
            let (va, vb) = read_int_pair(memory, pa, pb, width);
            let out: Trit = if op == Opcode::CMP {
                va.cmp(&vb) as Trit
            } else if va == vb {
                1
            } else {
                -1
            };
            memory.write_trit_unchecked(d, out);
            OpOutcome::Fallthrough
        }
        FastOpKind::Fill1 { width, dst, imm } => {
            let w = i64::from(width.trits());
            let Some(d) = resolve_fast_addr(*fp, memory, cache, dst) else {
                return OpOutcome::Fallback;
            };
            if !cache.check_write(memory, d, w) {
                return OpOutcome::Fallback;
            }
            memory.write_int_valid_unchecked(d, width, imm);
            OpOutcome::Fallthrough
        }
        FastOpKind::CopySmall { dst, src, len } => {
            let w = i64::from(len);
            let Some(d) = resolve_fast_addr(*fp, memory, cache, dst) else {
                return OpOutcome::Fallback;
            };
            let Some(s) = resolve_fast_addr(*fp, memory, cache, src) else {
                return OpOutcome::Fallback;
            };
            if !cache.check_write(memory, d, w) || !cache.check_read(memory, s, w) {
                return OpOutcome::Fallback;
            }
            if len == 27 {
                memory.copy_w27_exclusive(d, s);
            } else if len == 1 {
                let t = memory.read_trit_exclusive_unchecked(s);
                memory.write_trit_unchecked(d, t);
            } else {
                let mut buf = [0; 255];
                let slice = &mut buf[..usize::from(len)];
                memory.read_trits_into_exclusive_unchecked(s, slice);
                memory.write_trits_valid_unchecked(d, slice);
            }
            OpOutcome::Fallthrough
        }
        FastOpKind::Not1 { dst, src } => {
            let Some(d) = resolve_fast_addr(*fp, memory, cache, dst) else {
                return OpOutcome::Fallback;
            };
            let Some(s) = resolve_fast_addr(*fp, memory, cache, src) else {
                return OpOutcome::Fallback;
            };
            if !cache.check_write(memory, d, 1) || !cache.check_read(memory, s, 1) {
                return OpOutcome::Fallback;
            }
            let t = memory.read_trit_exclusive_unchecked(s);
            memory.write_trit_unchecked(d, -t);
            OpOutcome::Fallthrough
        }
        FastOpKind::TritBin1 { op, dst, a, b } => {
            let Some(d) = resolve_fast_addr(*fp, memory, cache, dst) else {
                return OpOutcome::Fallback;
            };
            let Some(pa) = resolve_fast_addr(*fp, memory, cache, a) else {
                return OpOutcome::Fallback;
            };
            let Some(pb) = resolve_fast_addr(*fp, memory, cache, b) else {
                return OpOutcome::Fallback;
            };
            if !cache.check_write(memory, d, 1)
                || !cache.check_read(memory, pa, 1)
                || !cache.check_read(memory, pb, 1)
            {
                return OpOutcome::Fallback;
            }
            let ta = memory.read_trit_exclusive_unchecked(pa);
            let tb = memory.read_trit_exclusive_unchecked(pb);
            let out = match op {
                Opcode::AND => core::trit_and(ta, tb),
                Opcode::OR => core::trit_or(ta, tb),
                Opcode::XOR => core::trit_xor(ta, tb),
                _ => unreachable!(),
            };
            memory.write_trit_unchecked(d, out);
            OpOutcome::Fallthrough
        }
        FastOpKind::FloatBin1 { op, fmt, dst, a, b } => {
            let w = fmt.total() as i64;
            let Some(d) = resolve_fast_addr(*fp, memory, cache, dst) else {
                return OpOutcome::Fallback;
            };
            let Some(pa) = resolve_fast_addr(*fp, memory, cache, a) else {
                return OpOutcome::Fallback;
            };
            let Some(pb) = resolve_fast_addr(*fp, memory, cache, b) else {
                return OpOutcome::Fallback;
            };
            if !cache.check_write(memory, d, w)
                || !cache.check_read(memory, pa, w)
                || !cache.check_read(memory, pb, w)
                || !disjoint_or_same(d, pa, w)
                || !disjoint_or_same(d, pb, w)
            {
                return OpOutcome::Fallback;
            }
            let fa = read_float(memory, pa, fmt);
            let fb = read_float(memory, pb, fmt);
            let res = match op {
                Opcode::FADD => btf::fadd(fa, fb, fmt),
                Opcode::FSUB => btf::fsub(fa, fb, fmt),
                Opcode::FMUL => btf::fmul(fa, fb, fmt),
                Opcode::FDIV => btf::fdiv(fa, fb, fmt),
                _ => unreachable!(),
            };
            write_float(memory, d, fmt, res);
            OpOutcome::Fallthrough
        }
        FastOpKind::FloatUn1 { op, fmt, dst, a } => {
            let w = fmt.total() as i64;
            let Some(d) = resolve_fast_addr(*fp, memory, cache, dst) else {
                return OpOutcome::Fallback;
            };
            let Some(pa) = resolve_fast_addr(*fp, memory, cache, a) else {
                return OpOutcome::Fallback;
            };
            if !cache.check_write(memory, d, w)
                || !cache.check_read(memory, pa, w)
                || !disjoint_or_same(d, pa, w)
            {
                return OpOutcome::Fallback;
            }
            let fa = read_float(memory, pa, fmt);
            let res = match op {
                Opcode::FNEG => btf::fneg(fa),
                Opcode::FABS => btf::fabs(fa),
                Opcode::FSQRT => btf::fsqrt(fa, fmt),
                _ => unreachable!(),
            };
            write_float(memory, d, fmt, res);
            OpOutcome::Fallthrough
        }
        FastOpKind::Fcmp1 {
            fmt,
            rel,
            ord,
            a,
            b,
        } => {
            let w = fmt.total() as i64;
            let Some(d_rel) = resolve_fast_addr(*fp, memory, cache, rel) else {
                return OpOutcome::Fallback;
            };
            let Some(d_ord) = resolve_fast_addr(*fp, memory, cache, ord) else {
                return OpOutcome::Fallback;
            };
            let Some(pa) = resolve_fast_addr(*fp, memory, cache, a) else {
                return OpOutcome::Fallback;
            };
            let Some(pb) = resolve_fast_addr(*fp, memory, cache, b) else {
                return OpOutcome::Fallback;
            };
            if !cache.check_write(memory, d_rel, 1)
                || !cache.check_write(memory, d_ord, 1)
                || !cache.check_read(memory, pa, w)
                || !cache.check_read(memory, pb, w)
                || d_rel == d_ord
                || ranges_overlap(d_rel, 1, pa, w)
                || ranges_overlap(d_rel, 1, pb, w)
                || ranges_overlap(d_ord, 1, pa, w)
                || ranges_overlap(d_ord, 1, pb, w)
            {
                return OpOutcome::Fallback;
            }
            let fa = read_float(memory, pa, fmt);
            let fb = read_float(memory, pb, fmt);
            let (r, o) = btf::fcmp(fa, fb);
            memory.write_trit_unchecked(d_rel, r);
            memory.write_trit_unchecked(d_ord, o);
            OpOutcome::Fallthrough
        }
        FastOpKind::Itof1 { fmt, dst, src } => {
            let dw = fmt.total() as i64;
            let Some(d) = resolve_fast_addr(*fp, memory, cache, dst) else {
                return OpOutcome::Fallback;
            };
            let Some(s) = resolve_fast_addr(*fp, memory, cache, src) else {
                return OpOutcome::Fallback;
            };
            if !cache.check_write(memory, d, dw) || !cache.check_read(memory, s, 27) {
                return OpOutcome::Fallback;
            }
            let overlap_bad = if dw == 27 {
                !disjoint_or_same(d, s, 27)
            } else {
                ranges_overlap(d, dw, s, 27)
            };
            if overlap_bad {
                return OpOutcome::Fallback;
            }
            let v = memory.read_int_exclusive_unchecked(s, Width::W27);
            write_float(memory, d, fmt, btf::itof(v, fmt));
            OpOutcome::Fallthrough
        }
        FastOpKind::Ftoi1 { fmt, dst, src } => {
            let sw = fmt.total() as i64;
            let Some(d) = resolve_fast_addr(*fp, memory, cache, dst) else {
                return OpOutcome::Fallback;
            };
            let Some(s) = resolve_fast_addr(*fp, memory, cache, src) else {
                return OpOutcome::Fallback;
            };
            if !cache.check_write(memory, d, 27) || !cache.check_read(memory, s, sw) {
                return OpOutcome::Fallback;
            }
            let overlap_bad = if sw == 27 {
                !disjoint_or_same(d, s, 27)
            } else {
                ranges_overlap(d, 27, s, sw)
            };
            if overlap_bad {
                return OpOutcome::Fallback;
            }
            let Ok(v) = btf::ftoi(read_float(memory, s, fmt)) else {
                return OpOutcome::Fallback;
            };
            memory.write_int_valid_unchecked(d, Width::W27, v);
            OpOutcome::Fallthrough
        }
        FastOpKind::Fcvt1 { from, to, dst, src } => {
            let dw = to.total() as i64;
            let sw = from.total() as i64;
            let Some(d) = resolve_fast_addr(*fp, memory, cache, dst) else {
                return OpOutcome::Fallback;
            };
            let Some(s) = resolve_fast_addr(*fp, memory, cache, src) else {
                return OpOutcome::Fallback;
            };
            if !cache.check_write(memory, d, dw)
                || !cache.check_read(memory, s, sw)
                || ranges_overlap(d, dw, s, sw)
            {
                return OpOutcome::Fallback;
            }
            let fa = read_float(memory, s, from);
            write_float(memory, d, to, btf::fcvt(fa, from, to));
            OpOutcome::Fallthrough
        }
        FastOpKind::Fclass1 { fmt, dst, src } => {
            let sw = fmt.total() as i64;
            let Some(d) = resolve_fast_addr(*fp, memory, cache, dst) else {
                return OpOutcome::Fallback;
            };
            let Some(s) = resolve_fast_addr(*fp, memory, cache, src) else {
                return OpOutcome::Fallback;
            };
            if !cache.check_write(memory, d, 3)
                || !cache.check_read(memory, s, sw)
                || ranges_overlap(d, 3, s, sw)
            {
                return OpOutcome::Fallback;
            }
            let cls = btf::fclass(read_float(memory, s, fmt));
            memory.write_int_valid_unchecked(d, Width::W3, i64::from(cls));
            OpOutcome::Fallthrough
        }
        FastOpKind::GetFp { dst } => {
            let Some(d) = resolve_fast_addr(*fp, memory, cache, dst) else {
                return OpOutcome::Fallback;
            };
            if !cache.check_write(memory, d, 27) {
                return OpOutcome::Fallback;
            }
            memory.write_int_valid_unchecked(d, Width::W27, *fp);
            OpOutcome::Fallthrough
        }
        FastOpKind::SetFp { frame } => {
            let Some(new_fp) = resolve_fast_addr(*fp, memory, cache, frame) else {
                return OpOutcome::Fallback;
            };
            *fp = new_fp;
            OpOutcome::Fallthrough
        }
        FastOpKind::Jmp { target } => {
            let Some(t) = resolve_fast_addr(*fp, memory, cache, target) else {
                return OpOutcome::Fallback;
            };
            OpOutcome::Branch(t)
        }
        FastOpKind::Jal { dst, target } => {
            let Some(t) = resolve_fast_addr(*fp, memory, cache, target) else {
                return OpOutcome::Fallback;
            };
            let Some(d) = resolve_fast_addr(*fp, memory, cache, dst) else {
                return OpOutcome::Fallback;
            };
            if !cache.check_write(memory, d, 27) {
                return OpOutcome::Fallback;
            }
            memory.write_int_valid_unchecked(d, Width::W27, next_pc);
            OpOutcome::Branch(t)
        }
        FastOpKind::Br3 { cond, targets } => {
            let Some(c) = resolve_fast_addr(*fp, memory, cache, cond) else {
                return OpOutcome::Fallback;
            };
            if !cache.check_read(memory, c, 1) {
                return OpOutcome::Fallback;
            }
            let dir = memory.read_trit_exclusive_unchecked(c);
            let Some(t) = resolve_fast_addr(*fp, memory, cache, targets[(dir + 1) as usize]) else {
                return OpOutcome::Fallback;
            };
            OpOutcome::Branch(t)
        }
        FastOpKind::Brs {
            width,
            cond,
            targets,
        } => {
            let w = i64::from(width.trits());
            let Some(c) = resolve_fast_addr(*fp, memory, cache, cond) else {
                return OpOutcome::Fallback;
            };
            if !cache.check_read(memory, c, w) {
                return OpOutcome::Fallback;
            }
            let val = memory.read_int_exclusive_unchecked(c, width);
            let dir = core::sign_trit(val);
            let Some(t) = resolve_fast_addr(*fp, memory, cache, targets[(dir + 1) as usize]) else {
                return OpOutcome::Fallback;
            };
            OpOutcome::Branch(t)
        }
        FastOpKind::BrCmp {
            width,
            a,
            b,
            targets,
        } => {
            let w = i64::from(width.trits());
            let Some(pa) = resolve_fast_addr(*fp, memory, cache, a) else {
                return OpOutcome::Fallback;
            };
            let Some(pb) = resolve_fast_addr(*fp, memory, cache, b) else {
                return OpOutcome::Fallback;
            };
            if !cache.check_read(memory, pa, w) || !cache.check_read(memory, pb, w) {
                return OpOutcome::Fallback;
            }
            let (va, vb) = read_int_pair(memory, pa, pb, width);
            let dir = va.cmp(&vb) as Trit;
            let Some(t) = resolve_fast_addr(*fp, memory, cache, targets[(dir + 1) as usize]) else {
                return OpOutcome::Fallback;
            };
            OpOutcome::Branch(t)
        }
        FastOpKind::Nop => OpOutcome::Fallthrough,
        FastOpKind::Halt => OpOutcome::Halt,
        FastOpKind::Fallback => OpOutcome::Fallback,
    }
}

#[allow(clippy::too_many_arguments)]
fn run_fast_inner<const INSTRUMENTED: bool>(
    memory: &mut Arc<Memory>,
    block_cache: &mut BlockCache,
    controllers: &mut [Controller],
    executed_steps: &mut u64,
    max_steps: Option<u64>,
    step_limit_reached: &mut bool,
    mut profile: Option<&mut ExecutionProfile>,
    mut trace: Option<&mut TraceBuffer>,
) -> FastExit {
    let mem = Arc::get_mut(memory).expect("no active workers outside execution");
    let mut reg_cache = RegionCache::default();
    let mut pc = controllers[0].pc;
    let mut fp = controllers[0].fp;
    let mut steps = *executed_steps;

    loop {
        let Some(block) = block_cache.get_or_compile(pc, mem) else {
            controllers[0].pc = pc;
            controllers[0].fp = fp;
            *executed_steps = steps;
            return FastExit::Fallback;
        };
        let ops = &block.ops;
        let entry_pc = block.entry_pc;

        'block_loop: loop {
            for op in ops {
                if INSTRUMENTED
                    && let Some(limit) = max_steps
                    && steps >= limit
                {
                    *step_limit_reached = true;
                    controllers[0].pc = pc;
                    controllers[0].fp = fp;
                    *executed_steps = steps;
                    return FastExit::StepLimit;
                }
                match execute_fast_op(mem, &mut reg_cache, &mut fp, op.next_pc, op.kind) {
                    OpOutcome::Fallthrough => {
                        steps += 1;
                        if INSTRUMENTED {
                            if let Some(ref mut p) = profile {
                                p.record(op.pc, op.opcode);
                            }
                            if let Some(ref mut t) = trace {
                                t.record(steps, 0, op.pc, op.opcode);
                            }
                        }
                        pc = op.next_pc;
                    }
                    OpOutcome::Branch(target) => {
                        steps += 1;
                        if INSTRUMENTED {
                            if let Some(ref mut p) = profile {
                                p.record(op.pc, op.opcode);
                            }
                            if let Some(ref mut t) = trace {
                                t.record(steps, 0, op.pc, op.opcode);
                            }
                        }
                        pc = target;
                        if pc == entry_pc {
                            continue 'block_loop;
                        }
                        break 'block_loop;
                    }
                    OpOutcome::Halt => {
                        steps += 1;
                        if INSTRUMENTED {
                            if let Some(ref mut p) = profile {
                                p.record(op.pc, op.opcode);
                            }
                            if let Some(ref mut t) = trace {
                                t.record(steps, 0, op.pc, op.opcode);
                            }
                        }
                        controllers[0].pc = op.pc;
                        controllers[0].fp = fp;
                        controllers[0].exec = ExecState::Halted;
                        *executed_steps = steps;
                        return FastExit::Done;
                    }
                    OpOutcome::Fallback => {
                        controllers[0].pc = op.pc;
                        controllers[0].fp = fp;
                        *executed_steps = steps;
                        return FastExit::Fallback;
                    }
                }
            }
            break 'block_loop;
        }
    }
}

impl Vm {
    pub(super) fn run_fast_loop(&mut self) -> FastExit {
        let instrumented =
            self.profile.is_some() || self.trace.is_some() || self.max_steps.is_some();
        if instrumented {
            run_fast_inner::<true>(
                &mut self.memory,
                &mut self.block_cache,
                &mut self.controllers,
                &mut self.executed_steps,
                self.max_steps,
                &mut self.step_limit_reached,
                self.profile.as_mut(),
                self.trace.as_mut(),
            )
        } else {
            run_fast_inner::<false>(
                &mut self.memory,
                &mut self.block_cache,
                &mut self.controllers,
                &mut self.executed_steps,
                None,
                &mut self.step_limit_reached,
                None,
                None,
            )
        }
    }
}
