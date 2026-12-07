//! Stack/direct `W27` slot promotion & alias analysis for `JitRegion`.

use std::collections::{BTreeMap, BTreeSet};

use crate::ir::{JitAddr, JitOpKind, JitRegion, JitWidth};

pub(crate) const MAX_PROMOTED_SLOTS: usize = 12;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AliasCheck {
    None,
    CheckAbs,
    CheckFp,
    CheckBoth,
    Always,
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) enum SlotKey {
    Abs(i64),
    Fp(i64),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PromotedSlot {
    pub key: SlotKey,
    pub written: bool,
    pub _read: bool,
}

#[derive(Debug, Default)]
pub(crate) struct SlotPlan {
    pub slots: Vec<PromotedSlot>,
    pub index: BTreeMap<SlotKey, usize>,
    pub abs_bounds: Option<(i64, i64)>, // (min_start, span_len)
    pub fp_bounds: Option<(i64, i64)>,  // (min_off, span_len)
    pub abs_needs_write: bool,
    pub fp_needs_write: bool,
    pub has_indirect_mem: bool,
}

impl SlotPlan {
    pub fn analyze(region: &JitRegion) -> Self {
        let mut plan = Self::default();
        let block_entries: BTreeSet<i64> = region.blocks.iter().map(|b| b.entry_pc).collect();
        let has_in_region_set_fp = region.blocks.iter().any(|bb| {
            bb.ops.iter().enumerate().any(|(idx, op)| {
                matches!(op.kind, JitOpKind::SetFp { .. })
                    && (idx + 1 < bb.ops.len() || block_entries.contains(&op.next_pc))
            })
        });
        let mut accesses: Vec<(SlotKey, i64, bool, bool)> = Vec::new();
        let mut count_uses: BTreeMap<SlotKey, usize> = BTreeMap::new();

        let mut note = |addr: JitAddr, width: i64, is_read: bool, is_write: bool| match addr {
            JitAddr::Abs(a) => {
                let key = SlotKey::Abs(a);
                accesses.push((key, width, is_read, is_write));
                *count_uses.entry(key).or_default() += 1;
            }
            JitAddr::Fp(off) => {
                let key = SlotKey::Fp(off);
                accesses.push((key, width, is_read, is_write));
                *count_uses.entry(key).or_default() += 1;
            }
            JitAddr::IndAbs(a) => {
                plan.has_indirect_mem = true;
                let key = SlotKey::Abs(a);
                accesses.push((key, 27, true, false));
                *count_uses.entry(key).or_default() += 1;
            }
            JitAddr::IndFp(off) => {
                plan.has_indirect_mem = true;
                let key = SlotKey::Fp(off);
                accesses.push((key, 27, true, false));
                *count_uses.entry(key).or_default() += 1;
            }
        };

        for bb in &region.blocks {
            for op in &bb.ops {
                match op.kind {
                    JitOpKind::IntBin1 {
                        width, dst, a, b, ..
                    }
                    | JitOpKind::Rel1 {
                        width, dst, a, b, ..
                    } => {
                        let wt = width.trits();
                        note(a, wt, true, false);
                        note(b, wt, true, false);
                        let dw = if matches!(op.kind, JitOpKind::Rel1 { .. }) {
                            1
                        } else {
                            wt
                        };
                        note(dst, dw, false, true);
                    }
                    JitOpKind::IntUn1 { width, dst, a, .. } => {
                        let wt = width.trits();
                        note(a, wt, true, false);
                        let dw = if matches!(
                            op.kind,
                            JitOpKind::IntUn1 {
                                op: crate::ir::JitUnOp::Sign,
                                ..
                            }
                        ) {
                            1
                        } else {
                            wt
                        };
                        note(dst, dw, false, true);
                    }
                    JitOpKind::Fill1 { width, dst, .. } => {
                        note(dst, width.trits(), false, true);
                    }
                    JitOpKind::CopySmall { dst, src, len } => {
                        let w = i64::from(len);
                        note(src, w, true, false);
                        note(dst, w, false, true);
                    }
                    JitOpKind::Not1 { dst, src } => {
                        note(src, 1, true, false);
                        note(dst, 1, false, true);
                    }
                    JitOpKind::TritBin1 { dst, a, b, .. } => {
                        note(a, 1, true, false);
                        note(b, 1, true, false);
                        note(dst, 1, false, true);
                    }
                    JitOpKind::FloatOp {
                        op: fop,
                        fmt_a,
                        fmt_b,
                        dst,
                        a,
                        b,
                    } => {
                        let w_trits = |f: u8| if f == 0 { 27 } else { 54 };
                        use crate::ir::JitFloatOpCode::*;
                        let aw = if fop == Itof { 27 } else { w_trits(fmt_a) };
                        let dw = match fop {
                            Ftoi => 27,
                            Fclass => 3,
                            Fcvt => w_trits(fmt_b),
                            _ => w_trits(fmt_a),
                        };
                        note(a, aw, true, false);
                        if let Some(ba) = b {
                            note(ba, w_trits(fmt_a), true, false);
                        }
                        note(dst, dw, false, true);
                    }
                    JitOpKind::Fcmp1 {
                        fmt,
                        rel,
                        ord,
                        a,
                        b,
                    } => {
                        let w = if fmt == 0 { 27 } else { 54 };
                        note(a, w, true, false);
                        note(b, w, true, false);
                        note(rel, 1, false, true);
                        note(ord, 1, false, true);
                    }
                    JitOpKind::GetFp { dst } => {
                        note(dst, 27, false, true);
                    }
                    JitOpKind::SetFp { frame } => {
                        if matches!(frame, JitAddr::IndAbs(_) | JitAddr::IndFp(_)) {
                            note(frame, 27, true, false);
                        }
                    }
                    JitOpKind::Jmp { target } => {
                        if matches!(target, JitAddr::IndAbs(_) | JitAddr::IndFp(_)) {
                            note(target, 27, true, false);
                        }
                    }
                    JitOpKind::Jal { dst, target } => {
                        note(dst, 27, false, true);
                        if matches!(target, JitAddr::IndAbs(_) | JitAddr::IndFp(_)) {
                            note(target, 27, true, false);
                        }
                    }
                    JitOpKind::Br3 { cond, targets } => {
                        note(cond, 1, true, false);
                        for t in targets {
                            if matches!(t, JitAddr::IndAbs(_) | JitAddr::IndFp(_)) {
                                note(t, 27, true, false);
                            }
                        }
                    }
                    JitOpKind::Brs {
                        width,
                        cond,
                        targets,
                    } => {
                        note(cond, width.trits(), true, false);
                        for t in targets {
                            if matches!(t, JitAddr::IndAbs(_) | JitAddr::IndFp(_)) {
                                note(t, 27, true, false);
                            }
                        }
                    }
                    JitOpKind::BrCmp {
                        width,
                        a,
                        b,
                        targets,
                    } => {
                        note(a, width.trits(), true, false);
                        note(b, width.trits(), true, false);
                        for t in targets {
                            if matches!(t, JitAddr::IndAbs(_) | JitAddr::IndFp(_)) {
                                note(t, 27, true, false);
                            }
                        }
                    }
                    JitOpKind::Nop | JitOpKind::Halt | JitOpKind::Fallback => {}
                }
            }
        }

        // Poison any slot involved in non-W27 accesses, partial overlap, or `Fp` slots when an in-region `SetFp` exists.
        let mut poisoned: BTreeSet<SlotKey> = BTreeSet::new();
        for (i, &(ki, wi, _, _)) in accesses.iter().enumerate() {
            if wi != JitWidth::W27.trits() || (has_in_region_set_fp && matches!(ki, SlotKey::Fp(_)))
            {
                poisoned.insert(ki);
            }
            for &(kj, wj, _, _) in accesses.iter().skip(i + 1) {
                match (ki, kj) {
                    (SlotKey::Abs(a), SlotKey::Abs(b)) if a != b && a < b + wj && b < a + wi => {
                        poisoned.insert(ki);
                        poisoned.insert(kj);
                    }
                    (SlotKey::Fp(a), SlotKey::Fp(b)) if a != b && a < b + wj && b < a + wi => {
                        poisoned.insert(ki);
                        poisoned.insert(kj);
                    }
                    (SlotKey::Abs(a), SlotKey::Abs(b)) if a == b && wi != wj => {
                        poisoned.insert(ki);
                    }
                    (SlotKey::Fp(a), SlotKey::Fp(b)) if a == b && wi != wj => {
                        poisoned.insert(ki);
                    }
                    _ => {}
                }
            }
        }

        let mut candidates: BTreeMap<SlotKey, (usize, bool, bool)> = BTreeMap::new();
        for &(key, width, is_read, is_write) in &accesses {
            if width != 27 || poisoned.contains(&key) {
                continue;
            }
            let entry = candidates
                .entry(key)
                .or_insert((count_uses[&key], false, false));
            entry.1 |= is_read;
            entry.2 |= is_write;
        }

        // Sort candidates by frequency descending so the hottest slots fit in MAX_PROMOTED_SLOTS.
        let mut ranked: Vec<(SlotKey, usize, bool, bool)> = candidates
            .into_iter()
            .map(|(k, (cnt, r, w))| (k, cnt, r, w))
            .collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        ranked.truncate(MAX_PROMOTED_SLOTS);

        let mut abs_min = i64::MAX;
        let mut abs_max = i64::MIN;
        let mut fp_min = i64::MAX;
        let mut fp_max = i64::MIN;

        for (key, _cnt, r, w) in ranked {
            let idx = plan.slots.len();
            plan.slots.push(PromotedSlot {
                key,
                written: w,
                _read: r,
            });
            plan.index.insert(key, idx);
            match key {
                SlotKey::Abs(a) => {
                    abs_min = abs_min.min(a);
                    abs_max = abs_max.max(a + 27);
                    plan.abs_needs_write |= w;
                }
                SlotKey::Fp(off) => {
                    fp_min = fp_min.min(off);
                    fp_max = fp_max.max(off + 27);
                    plan.fp_needs_write |= w;
                }
            }
        }
        if abs_min < abs_max {
            plan.abs_bounds = Some((abs_min, abs_max - abs_min));
        }
        if fp_min < fp_max {
            plan.fp_bounds = Some((fp_min, fp_max - fp_min));
        }
        plan
    }

    #[inline]
    pub fn get(&self, addr: JitAddr) -> Option<usize> {
        match addr {
            JitAddr::Abs(a) => self.index.get(&SlotKey::Abs(a)).copied(),
            JitAddr::Fp(off) => self.index.get(&SlotKey::Fp(off)).copied(),
            _ => None,
        }
    }

    #[inline]
    pub fn has_written_slots(&self) -> bool {
        self.slots.iter().any(|s| s.written)
    }

    pub fn alias_check_kind(&self, addr: JitAddr, len: i64, is_write: bool) -> AliasCheck {
        if self.slots.is_empty() || (!is_write && !self.has_written_slots()) {
            return AliasCheck::None;
        }
        match addr {
            JitAddr::Abs(a) => {
                let hits_abs = self.slots.iter().any(|s| {
                    if !is_write && !s.written {
                        return false;
                    }
                    matches!(s.key, SlotKey::Abs(sa) if a < sa + 27 && sa < a + len)
                });
                if hits_abs {
                    AliasCheck::Always
                } else if self.fp_bounds.is_some() && (is_write || self.fp_needs_write) {
                    AliasCheck::CheckFp
                } else {
                    AliasCheck::None
                }
            }
            JitAddr::Fp(off) => {
                let hits_fp = self.slots.iter().any(|s| {
                    if !is_write && !s.written {
                        return false;
                    }
                    matches!(s.key, SlotKey::Fp(so) if off < so + 27 && so < off + len)
                });
                if hits_fp {
                    AliasCheck::Always
                } else if self.abs_bounds.is_some() && (is_write || self.abs_needs_write) {
                    AliasCheck::CheckAbs
                } else {
                    AliasCheck::None
                }
            }
            JitAddr::IndAbs(_) | JitAddr::IndFp(_) => {
                let need_abs = self.abs_bounds.is_some() && (is_write || self.abs_needs_write);
                let need_fp = self.fp_bounds.is_some() && (is_write || self.fp_needs_write);
                match (need_abs, need_fp) {
                    (true, true) => AliasCheck::CheckBoth,
                    (true, false) => AliasCheck::CheckAbs,
                    (false, true) => AliasCheck::CheckFp,
                    (false, false) => AliasCheck::None,
                }
            }
        }
    }
}
