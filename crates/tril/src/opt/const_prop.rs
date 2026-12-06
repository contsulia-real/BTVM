use std::cmp::Ordering;
use std::collections::{HashMap, VecDeque};

use btvm::core::{add_mod, div_trunc, mul_mod, neg_val, rem_trunc, sub_mod, trit_not};

use crate::ast::{BinaryOp, UnaryOp};
use crate::mir::*;
use crate::types::Type;

use super::{locals_overlap, term_succs, trackable, visit_stmt_places, visit_term_places};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ConstVal {
    Int(i64, Type),
    Bool(bool),
    Trit(i8),
}

impl ConstVal {
    pub(super) fn ty(self) -> Type {
        match self {
            Self::Int(_, ty) => ty,
            Self::Bool(_) => Type::Bool,
            Self::Trit(_) => Type::Trit,
        }
    }

    pub(super) fn to_stmt(self, dst: Place) -> MirStmt {
        match self {
            Self::Int(value, _) => MirStmt::ConstInt { dst, value },
            Self::Bool(value) => MirStmt::ConstBool { dst, value },
            Self::Trit(value) => MirStmt::ConstTrit { dst, value },
        }
    }
}

fn mark_place(place: Place, out: &mut [bool]) {
    if let PlaceRoot::Local(id) = place.root {
        out[id.0] = true;
    }
}

pub(super) fn collect_addr_taken(func: &MirFunc, ranges: &[(i64, i64)]) -> Vec<bool> {
    let mut out = vec![false; func.locals.len()];
    for local in &func.locals {
        if local.ty.is_composite() {
            out[local.id.0] = true;
        }
    }
    for bb in &func.blocks {
        for stmt in &bb.stmts {
            match stmt {
                MirStmt::AddrOf { src, .. } => mark_place(*src, &mut out),
                MirStmt::IndexAddr { base, .. } => mark_place(*base, &mut out),
                MirStmt::DynamicIndexAddr { data_addr, .. } => mark_place(*data_addr, &mut out),
                MirStmt::PtrOffset { ptr, .. } => mark_place(*ptr, &mut out),
                MirStmt::SysMemMap {
                    sys_buf,
                    dst_addr,
                    dst_status,
                    ..
                } => {
                    mark_place(*sys_buf, &mut out);
                    mark_place(*dst_addr, &mut out);
                    mark_place(*dst_status, &mut out);
                }
                MirStmt::SysMemUnmap { sys_buf, .. }
                | MirStmt::StderrWriteAndTrap { sys_buf, .. } => mark_place(*sys_buf, &mut out),
                MirStmt::AsmBlock {
                    parts,
                    touched_places,
                } => {
                    for part in parts {
                        if let MirAsmPart::PlaceAddr(p) | MirAsmPart::IndirectPtrPlace(p) = part {
                            mark_place(*p, &mut out);
                        }
                    }
                    for &p in touched_places {
                        mark_place(p, &mut out);
                    }
                }
                MirStmt::IfaceCall { receiver, args, .. }
                | MirStmt::ClosureCall {
                    callee: receiver,
                    args,
                    ..
                } => {
                    mark_place(*receiver, &mut out);
                    for arg in args {
                        if let CallArg::ByAddr(p) = arg {
                            mark_place(*p, &mut out);
                        }
                    }
                }
                MirStmt::Call { args, .. } => {
                    for arg in args {
                        if let CallArg::ByAddr(p) = arg {
                            mark_place(*p, &mut out);
                        }
                    }
                }
                MirStmt::VecFillConstInt { .. }
                | MirStmt::VecFillConstTrit { .. }
                | MirStmt::VecFillConstBool { .. }
                | MirStmt::VecRepeatCopy { .. }
                | MirStmt::VecUnary { .. }
                | MirStmt::VecBinary { .. }
                | MirStmt::VecSum { .. }
                | MirStmt::VecDot { .. }
                | MirStmt::VecTDot { .. }
                | MirStmt::VecSelect3 { .. }
                | MirStmt::CopyDynamic { .. }
                | MirStmt::ZeroRange { .. } => {
                    visit_stmt_places(stmt, |p, _| {
                        if p.ty.is_composite() {
                            mark_place(p, &mut out);
                        }
                    });
                }
                _ => {}
            }
            visit_stmt_places(stmt, |p, _| {
                if let PlaceRoot::Local(id) = p.root
                    && (p.offset_trits != 0 || p.ty != func.locals[id.0].ty)
                {
                    out[id.0] = true;
                }
            });
        }
        visit_term_places(&bb.term, |p| {
            if let PlaceRoot::Local(id) = p.root
                && (p.offset_trits != 0 || p.ty != func.locals[id.0].ty)
            {
                out[id.0] = true;
            }
        });
    }
    // Expand address-taken set across any MirLocals that share physical stack storage in O(L log L).
    let mut raw: Vec<(i64, i64)> = out
        .iter()
        .enumerate()
        .filter_map(|(idx, &taken)| {
            if !taken {
                return None;
            }
            let (s, e) = ranges[idx];
            (s < e).then_some((s, e))
        })
        .collect();
    if !raw.is_empty() {
        raw.sort_unstable();
        let mut merged: Vec<(i64, i64)> = Vec::with_capacity(raw.len());
        for (s, e) in raw {
            if let Some(last) = merged.last_mut()
                && s <= last.1
            {
                last.1 = last.1.max(e);
            } else {
                merged.push((s, e));
            }
        }
        for (idx, taken) in out.iter_mut().enumerate() {
            if !*taken {
                let (s, e) = ranges[idx];
                if s < e {
                    let pos = merged.partition_point(|&(_, me)| me <= s);
                    if pos < merged.len() && merged[pos].0 < e {
                        *taken = true;
                    }
                }
            }
        }
    }
    out
}

pub(super) fn int_width(ty: Type) -> Option<u32> {
    match ty {
        Type::I3 => Some(3),
        Type::I9 => Some(9),
        Type::I27 => Some(27),
        _ => None,
    }
}

fn invalidate_local(
    id: LocalId,
    consts: &mut HashMap<LocalId, ConstVal>,
    copies: &mut HashMap<LocalId, Place>,
    ranges: &[(i64, i64)],
) {
    consts.retain(|&k, _| !locals_overlap(k, id, ranges));
    copies.retain(|&k, src| {
        !locals_overlap(k, id, ranges)
            && !matches!(src.root, PlaceRoot::Local(sid) if locals_overlap(sid, id, ranges))
    });
}

fn invalidate_written_places(
    stmt: &MirStmt,
    consts: &mut HashMap<LocalId, ConstVal>,
    copies: &mut HashMap<LocalId, Place>,
    ranges: &[(i64, i64)],
) {
    visit_stmt_places(stmt, |p, is_write| {
        if is_write && let PlaceRoot::Local(id) = p.root {
            invalidate_local(id, consts, copies, ranges);
        }
    });
}

fn resolve_place(place: Place, copies: &HashMap<LocalId, Place>, addr_taken: &[bool]) -> Place {
    if let Some(id) = trackable(place, addr_taken)
        && let Some(&alias) = copies.get(&id)
        && alias.ty == place.ty
    {
        return alias;
    }
    place
}

fn eval_unary(op: UnaryOp, val: ConstVal) -> Option<ConstVal> {
    match (op, val) {
        (UnaryOp::Neg, ConstVal::Int(v, ty)) => {
            let _ = int_width(ty)?;
            Some(ConstVal::Int(neg_val(v), ty))
        }
        (UnaryOp::NotBool, ConstVal::Bool(b)) => Some(ConstVal::Bool(!b)),
        (UnaryOp::NotTrit, ConstVal::Trit(t)) => Some(ConstVal::Trit(trit_not(t))),
        _ => None,
    }
}

fn eval_binary(op: BinaryOp, lhs: ConstVal, rhs: ConstVal) -> Option<ConstVal> {
    match (lhs, rhs) {
        (ConstVal::Int(a, ty), ConstVal::Int(b, rty)) if ty == rty => {
            let w = int_width(ty)?;
            Some(match op {
                BinaryOp::Add => ConstVal::Int(add_mod(a, b, w), ty),
                BinaryOp::Sub => ConstVal::Int(sub_mod(a, b, w), ty),
                BinaryOp::Mul => ConstVal::Int(mul_mod(a, b, w), ty),
                BinaryOp::Div => ConstVal::Int(div_trunc(a, b).ok()?, ty),
                BinaryOp::Mod => ConstVal::Int(rem_trunc(a, b).ok()?, ty),
                BinaryOp::Lt => ConstVal::Bool(a < b),
                BinaryOp::Le => ConstVal::Bool(a <= b),
                BinaryOp::Gt => ConstVal::Bool(a > b),
                BinaryOp::Ge => ConstVal::Bool(a >= b),
                BinaryOp::Eq => ConstVal::Bool(a == b),
                BinaryOp::Ne => ConstVal::Bool(a != b),
                _ => return None,
            })
        }
        (ConstVal::Bool(a), ConstVal::Bool(b)) => Some(match op {
            BinaryOp::Eq => ConstVal::Bool(a == b),
            BinaryOp::Ne => ConstVal::Bool(a != b),
            BinaryOp::BoolAnd => ConstVal::Bool(a && b),
            BinaryOp::BoolOr => ConstVal::Bool(a || b),
            _ => return None,
        }),
        (ConstVal::Trit(a), ConstVal::Trit(b)) => Some(match op {
            BinaryOp::TritAnd => ConstVal::Trit(a.min(b)),
            BinaryOp::TritOr => ConstVal::Trit(a.max(b)),
            BinaryOp::TritXor => ConstVal::Trit(add_mod(i64::from(a), i64::from(b), 1) as i8),
            BinaryOp::Eq => ConstVal::Bool(a == b),
            BinaryOp::Ne => ConstVal::Bool(a != b),
            _ => return None,
        }),
        _ => None,
    }
}

fn get_const(
    place: Place,
    consts: &HashMap<LocalId, ConstVal>,
    addr_taken: &[bool],
) -> Option<ConstVal> {
    trackable(place, addr_taken).and_then(|id| consts.get(&id).copied())
}

fn update_const_copy_state(
    stmt: &MirStmt,
    consts: &mut HashMap<LocalId, ConstVal>,
    copies: &mut HashMap<LocalId, Place>,
    addr_taken: &[bool],
    ranges: &[(i64, i64)],
) {
    match stmt {
        MirStmt::AsmBlock { .. } => {
            consts.clear();
            copies.clear();
            return;
        }
        MirStmt::LifetimeStart(id) => {
            invalidate_local(*id, consts, copies, ranges);
            return;
        }
        MirStmt::SourceLine(_) => return,
        _ => {}
    }
    invalidate_written_places(stmt, consts, copies, ranges);
    match stmt {
        MirStmt::ConstInt { dst, value } => {
            if let Some(id) = trackable(*dst, addr_taken) {
                consts.insert(id, ConstVal::Int(*value, dst.ty));
            }
        }
        MirStmt::ConstBool { dst, value } => {
            if let Some(id) = trackable(*dst, addr_taken) {
                consts.insert(id, ConstVal::Bool(*value));
            }
        }
        MirStmt::ConstTrit { dst, value } => {
            if let Some(id) = trackable(*dst, addr_taken) {
                consts.insert(id, ConstVal::Trit(*value));
            }
        }
        MirStmt::Copy { dst, src } => {
            if let (Some(dst_id), Some(_src_id)) =
                (trackable(*dst, addr_taken), trackable(*src, addr_taken))
                && dst.ty == src.ty
            {
                copies.insert(dst_id, *src);
            }
        }
        _ => {}
    }
}

fn try_fold_stmt(
    stmt: &MirStmt,
    consts: &HashMap<LocalId, ConstVal>,
    addr_taken: &[bool],
) -> Option<MirStmt> {
    match stmt {
        MirStmt::Copy { dst, src } => get_const(*src, consts, addr_taken)
            .filter(|_| dst.ty == src.ty)
            .map(|c| c.to_stmt(*dst)),
        MirStmt::Unary { dst, op, src } => get_const(*src, consts, addr_taken)
            .and_then(|v| eval_unary(*op, v))
            .filter(|c| match c {
                ConstVal::Int(_, ty) => *ty == dst.ty,
                ConstVal::Bool(_) => dst.ty == Type::Bool,
                ConstVal::Trit(_) => dst.ty == Type::Trit,
            })
            .map(|c| c.to_stmt(*dst)),
        MirStmt::Binary { dst, op, lhs, rhs } => {
            let lc = get_const(*lhs, consts, addr_taken);
            let rc = get_const(*rhs, consts, addr_taken);
            if let (Some(l), Some(r)) = (lc, rc) {
                eval_binary(*op, l, r)
                    .filter(|c| match c {
                        ConstVal::Int(_, ty) => *ty == dst.ty,
                        ConstVal::Bool(_) => dst.ty == Type::Bool,
                        ConstVal::Trit(_) => dst.ty == Type::Trit,
                    })
                    .map(|c| c.to_stmt(*dst))
            } else if int_width(lhs.ty).is_some() && lhs.ty == dst.ty && rhs.ty == dst.ty {
                match (op, lc, rc) {
                    (BinaryOp::Add, _, Some(ConstVal::Int(0, _)))
                    | (BinaryOp::Sub, _, Some(ConstVal::Int(0, _)))
                    | (BinaryOp::Mul, _, Some(ConstVal::Int(1, _))) => Some(MirStmt::Copy {
                        dst: *dst,
                        src: *lhs,
                    }),
                    (BinaryOp::Add, Some(ConstVal::Int(0, _)), _)
                    | (BinaryOp::Mul, Some(ConstVal::Int(1, _)), _) => Some(MirStmt::Copy {
                        dst: *dst,
                        src: *rhs,
                    }),
                    (BinaryOp::Mul, Some(ConstVal::Int(0, _)), _)
                    | (BinaryOp::Mul, _, Some(ConstVal::Int(0, _))) => Some(MirStmt::ConstInt {
                        dst: *dst,
                        value: 0,
                    }),
                    _ => None,
                }
            } else {
                None
            }
        }
        MirStmt::WidenInt { dst, src } => {
            if let Some(ConstVal::Int(v, _)) = get_const(*src, consts, addr_taken) {
                int_width(dst.ty).map(|_| MirStmt::ConstInt {
                    dst: *dst,
                    value: v,
                })
            } else {
                None
            }
        }
        MirStmt::BoolToTrit { dst, src } => {
            if let Some(ConstVal::Bool(b)) = get_const(*src, consts, addr_taken) {
                if dst.ty == Type::Trit {
                    Some(MirStmt::ConstTrit {
                        dst: *dst,
                        value: if b { 1 } else { -1 },
                    })
                } else {
                    None
                }
            } else {
                None
            }
        }
        MirStmt::Cmp3 { dst, lhs, rhs } => {
            if dst.ty == Type::Trit {
                match (
                    get_const(*lhs, consts, addr_taken),
                    get_const(*rhs, consts, addr_taken),
                ) {
                    (Some(ConstVal::Int(a, ty)), Some(ConstVal::Int(b, rty)))
                        if ty == rty && int_width(ty).is_some() =>
                    {
                        Some(MirStmt::ConstTrit {
                            dst: *dst,
                            value: a.cmp(&b) as i8,
                        })
                    }
                    _ => None,
                }
            } else {
                None
            }
        }
        _ => None,
    }
}

fn simulate_block_consts(
    bb: &BasicBlock,
    in_consts: &HashMap<LocalId, ConstVal>,
    addr_taken: &[bool],
    ranges: &[(i64, i64)],
) -> HashMap<LocalId, ConstVal> {
    let mut consts = in_consts.clone();
    let mut copies = HashMap::new();
    for stmt in &bb.stmts {
        if let Some(folded) = try_fold_stmt(stmt, &consts, addr_taken) {
            update_const_copy_state(&folded, &mut consts, &mut copies, addr_taken, ranges);
        } else {
            update_const_copy_state(stmt, &mut consts, &mut copies, addr_taken, ranges);
        }
    }
    consts
}

pub(super) fn compute_block_entry_consts(
    func: &MirFunc,
    addr_taken: &[bool],
    ranges: &[(i64, i64)],
) -> Vec<Option<HashMap<LocalId, ConstVal>>> {
    let n = func.blocks.len();
    if n == 0 {
        return Vec::new();
    }
    let mut preds = vec![Vec::new(); n];
    for (idx, bb) in func.blocks.iter().enumerate() {
        for s in term_succs(&bb.term) {
            preds[s].push(idx);
        }
    }
    let mut entry: Vec<Option<HashMap<LocalId, ConstVal>>> = vec![None; n];
    let mut exit: Vec<Option<HashMap<LocalId, ConstVal>>> = vec![None; n];
    entry[0] = Some(HashMap::new());
    let mut queue = VecDeque::new();
    let mut in_queue = vec![false; n];
    queue.push_back(0);
    in_queue[0] = true;

    while let Some(idx) = queue.pop_front() {
        in_queue[idx] = false;
        let in_map = if idx == 0 {
            HashMap::new()
        } else {
            let mut reach_preds = preds[idx].iter().filter_map(|&p| exit[p].as_ref());
            let Some(first) = reach_preds.next() else {
                continue;
            };
            let mut meet = first.clone();
            for other in reach_preds {
                meet.retain(|k, v| other.get(k) == Some(v));
            }
            meet
        };
        if idx != 0 && entry[idx].as_ref() == Some(&in_map) {
            continue;
        }
        let new_out = simulate_block_consts(&func.blocks[idx], &in_map, addr_taken, ranges);
        entry[idx] = Some(in_map);
        if exit[idx].as_ref() != Some(&new_out) {
            exit[idx] = Some(new_out);
            for s in term_succs(&func.blocks[idx].term) {
                if !in_queue[s] {
                    in_queue[s] = true;
                    queue.push_back(s);
                }
            }
        }
    }
    entry
}

pub(super) fn optimize_block(
    bb: &mut BasicBlock,
    in_consts: &HashMap<LocalId, ConstVal>,
    addr_taken: &[bool],
    ranges: &[(i64, i64)],
) -> bool {
    let mut changed = false;
    let mut consts: HashMap<LocalId, ConstVal> = in_consts.clone();
    let mut copies: HashMap<LocalId, Place> = HashMap::new();
    let mut out = Vec::with_capacity(bb.stmts.len());

    for mut stmt in std::mem::take(&mut bb.stmts) {
        if matches!(stmt, MirStmt::AsmBlock { .. }) {
            consts.clear();
            copies.clear();
            out.push(stmt);
            continue;
        }
        if matches!(stmt, MirStmt::LifetimeStart(_) | MirStmt::SourceLine(_)) {
            update_const_copy_state(&stmt, &mut consts, &mut copies, addr_taken, ranges);
            out.push(stmt);
            continue;
        }

        // Propagate scalar aliases into read operands.
        match &mut stmt {
            MirStmt::Copy { src, .. }
            | MirStmt::WidenInt { src, .. }
            | MirStmt::NarrowInt { src, .. }
            | MirStmt::IntToFloat { src, .. }
            | MirStmt::FloatToInt { src, .. }
            | MirStmt::FloatCvt { src, .. }
            | MirStmt::BoolToTrit { src, .. }
            | MirStmt::Unary { src, .. }
            | MirStmt::BoundsCheck { index: src, .. }
            | MirStmt::IndexAddr { index: src, .. }
            | MirStmt::DynamicIndexAddr { index: src, .. }
            | MirStmt::PtrOffset { count: src, .. }
            | MirStmt::VecRepeatCopy { elem: src, .. }
            | MirStmt::CopyDynamic { len_trits: src, .. } => {
                let next = resolve_place(*src, &copies, addr_taken);
                if next != *src {
                    *src = next;
                    changed = true;
                }
            }
            MirStmt::Binary { lhs, rhs, .. }
            | MirStmt::Cmp3 { lhs, rhs, .. }
            | MirStmt::StderrWriteAndTrap {
                data_addr: lhs,
                len: rhs,
                ..
            }
            | MirStmt::DynamicBoundsCheck {
                index: lhs,
                len: rhs,
            } => {
                let nl = resolve_place(*lhs, &copies, addr_taken);
                let nr = resolve_place(*rhs, &copies, addr_taken);
                if nl != *lhs || nr != *rhs {
                    *lhs = nl;
                    *rhs = nr;
                    changed = true;
                }
            }
            MirStmt::Call { args, .. } => {
                for arg in args {
                    if let CallArg::ByValue(p) = arg {
                        let np = resolve_place(*p, &copies, addr_taken);
                        if np != *p {
                            *p = np;
                            changed = true;
                        }
                    }
                }
            }
            MirStmt::IfaceCall { args, .. } | MirStmt::ClosureCall { args, .. } => {
                for arg in args {
                    if let CallArg::ByValue(p) = arg {
                        let np = resolve_place(*p, &copies, addr_taken);
                        if np != *p {
                            *p = np;
                            changed = true;
                        }
                    }
                }
            }
            _ => {}
        }

        // Skip self-copies immediately.
        if let MirStmt::Copy { dst, src } = stmt
            && dst == src
        {
            changed = true;
            continue;
        }

        // Fold known constants & algebraic identities cleanly.
        if let Some(folded) = try_fold_stmt(&stmt, &consts, addr_taken) {
            stmt = folded;
            changed = true;
        }
        if let MirStmt::Copy { dst, src } = stmt
            && dst == src
        {
            changed = true;
            continue;
        }

        // Update tracked constants & copies after computing statement effects.
        update_const_copy_state(&stmt, &mut consts, &mut copies, addr_taken, ranges);
        out.push(stmt);
    }

    match &mut bb.term {
        MirTerm::BranchBool {
            cond,
            true_bb,
            false_bb,
        } => {
            let next = resolve_place(*cond, &copies, addr_taken);
            if next != *cond {
                *cond = next;
                changed = true;
            }
            if let Some(ConstVal::Bool(b)) = get_const(*cond, &consts, addr_taken) {
                bb.term = MirTerm::Goto(if b { *true_bb } else { *false_bb });
                changed = true;
            }
        }
        MirTerm::BranchTrit {
            scrutinee,
            neg_bb,
            zero_bb,
            pos_bb,
        } => {
            let next = resolve_place(*scrutinee, &copies, addr_taken);
            if next != *scrutinee {
                *scrutinee = next;
                changed = true;
            }
            if let Some(ConstVal::Trit(t)) = get_const(*scrutinee, &consts, addr_taken) {
                let target = match t {
                    -1 => *neg_bb,
                    0 => *zero_bb,
                    1 => *pos_bb,
                    _ => unreachable!(),
                };
                bb.term = MirTerm::Goto(target);
                changed = true;
            }
        }
        MirTerm::BranchCmp {
            lhs,
            rhs,
            lt_bb,
            eq_bb,
            gt_bb,
        } => {
            let nl = resolve_place(*lhs, &copies, addr_taken);
            let nr = resolve_place(*rhs, &copies, addr_taken);
            if nl != *lhs || nr != *rhs {
                *lhs = nl;
                *rhs = nr;
                changed = true;
            }
            let lc = get_const(*lhs, &consts, addr_taken);
            let rc = get_const(*rhs, &consts, addr_taken);
            let ord = match (lc, rc) {
                (Some(ConstVal::Int(a, l)), Some(ConstVal::Int(b, r))) if l == r => Some(a.cmp(&b)),
                (Some(ConstVal::Bool(a)), Some(ConstVal::Bool(b))) => Some(a.cmp(&b)),
                (Some(ConstVal::Trit(a)), Some(ConstVal::Trit(b))) => Some(a.cmp(&b)),
                _ => None,
            };
            if let Some(ord) = ord {
                let target = match ord {
                    Ordering::Less => *lt_bb,
                    Ordering::Equal => *eq_bb,
                    Ordering::Greater => *gt_bb,
                };
                bb.term = MirTerm::Goto(target);
                changed = true;
            } else if matches!(rc, Some(ConstVal::Int(0, _) | ConstVal::Trit(0))) {
                bb.term = MirTerm::BranchSign {
                    src: *lhs,
                    lt_bb: *lt_bb,
                    eq_bb: *eq_bb,
                    gt_bb: *gt_bb,
                };
                changed = true;
            } else if matches!(lc, Some(ConstVal::Int(0, _) | ConstVal::Trit(0))) {
                bb.term = MirTerm::BranchSign {
                    src: *rhs,
                    lt_bb: *gt_bb,
                    eq_bb: *eq_bb,
                    gt_bb: *lt_bb,
                };
                changed = true;
            }
        }
        MirTerm::BranchSign {
            src,
            lt_bb,
            eq_bb,
            gt_bb,
        } => {
            let next = resolve_place(*src, &copies, addr_taken);
            if next != *src {
                *src = next;
                changed = true;
            }
            let val = match get_const(*src, &consts, addr_taken) {
                Some(ConstVal::Int(v, _)) => Some(v),
                Some(ConstVal::Trit(t)) => Some(i64::from(t)),
                _ => None,
            };
            if let Some(v) = val {
                let target = match v.cmp(&0) {
                    Ordering::Less => *lt_bb,
                    Ordering::Equal => *eq_bb,
                    Ordering::Greater => *gt_bb,
                };
                bb.term = MirTerm::Goto(target);
                changed = true;
            }
        }
        MirTerm::Goto(_) | MirTerm::Return => {}
    }

    bb.stmts = out;
    changed
}
