//! Conservative intra-block TCIM-MIR optimization pass.
//!
//! Runs after `lower::lower_program` and before `codegen::emit_tasm` without changing
//! trap behavior, `AsmBlock` barriers, or aliasing semantics.

use std::collections::{HashMap, HashSet, VecDeque};

use btvm::core::{add_mod, div_trunc, mul_mod, neg_val, rem_trunc, sub_mod, trit_not};

use crate::ast::{BinaryOp, UnaryOp};
use crate::mir::*;
use crate::types::{Type, TypeRegistry};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConstVal {
    Int(i64, Type),
    Bool(bool),
    Trit(i8),
}

impl ConstVal {
    fn to_stmt(self, dst: Place) -> MirStmt {
        match self {
            Self::Int(value, _) => MirStmt::ConstInt { dst, value },
            Self::Bool(value) => MirStmt::ConstBool { dst, value },
            Self::Trit(value) => MirStmt::ConstTrit { dst, value },
        }
    }
}

pub fn optimize_program(mir: &mut MirProgram) {
    let types = &mir.types;
    for func in &mut mir.funcs {
        optimize_func(func, types);
    }
}

fn compute_local_ranges(func: &MirFunc, types: &TypeRegistry) -> Vec<(i64, i64)> {
    func.locals
        .iter()
        .map(|local| {
            let start = -local.fp_neg_offset;
            let width = i64::from(types.width_trits(local.ty));
            (start, start + width)
        })
        .collect()
}

fn locals_overlap(a: LocalId, b: LocalId, ranges: &[(i64, i64)]) -> bool {
    if a == b {
        return true;
    }
    let (a_start, a_end) = ranges[a.0];
    let (b_start, b_end) = ranges[b.0];
    a_start < b_end && b_start < a_end
}

fn optimize_func(func: &mut MirFunc, types: &TypeRegistry) {
    let ranges = compute_local_ranges(func, types);
    let addr_taken = collect_addr_taken(func, &ranges);
    for bb in &mut func.blocks {
        optimize_block(bb, &addr_taken, &ranges);
        eliminate_intra_block_dead_writes(bb, &addr_taken, &ranges);
    }
    compact_unreachable_blocks(func);
    if merge_linear_gotos(func) {
        compact_unreachable_blocks(func);
        for bb in &mut func.blocks {
            optimize_block(bb, &addr_taken, &ranges);
            eliminate_intra_block_dead_writes(bb, &addr_taken, &ranges);
        }
    }
}

fn mark_place(place: Place, out: &mut HashSet<LocalId>) {
    if let PlaceRoot::Local(id) = place.root {
        out.insert(id);
    }
}

fn collect_addr_taken(func: &MirFunc, ranges: &[(i64, i64)]) -> HashSet<LocalId> {
    let mut out = HashSet::new();
    for local in &func.locals {
        if local.ty.is_composite() {
            out.insert(local.id);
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
                MirStmt::SysMemUnmap { sys_buf, .. } => mark_place(*sys_buf, &mut out),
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
                MirStmt::IfaceCall { receiver, args, .. } => {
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
                if let PlaceRoot::Local(id) = p.root {
                    if p.offset_trits != 0 || p.ty != func.locals[id.0].ty {
                        out.insert(id);
                    }
                }
            });
        }
    }
    // Expand address-taken set across any MirLocals that share physical stack storage.
    let initial: Vec<LocalId> = out.iter().copied().collect();
    for local in &func.locals {
        if initial
            .iter()
            .any(|&taken| locals_overlap(local.id, taken, ranges))
        {
            out.insert(local.id);
        }
    }
    out
}

fn trackable(place: Place, addr_taken: &HashSet<LocalId>) -> Option<LocalId> {
    match place.root {
        PlaceRoot::Local(id)
            if place.offset_trits == 0
                && !addr_taken.contains(&id)
                && matches!(
                    place.ty,
                    Type::Trit | Type::Bool | Type::I3 | Type::I9 | Type::I27
                ) =>
        {
            Some(id)
        }
        _ => None,
    }
}

fn int_width(ty: Type) -> Option<u32> {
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
        if is_write {
            if let PlaceRoot::Local(id) = p.root {
                invalidate_local(id, consts, copies, ranges);
            }
        }
    });
}

fn resolve_place(
    place: Place,
    copies: &HashMap<LocalId, Place>,
    addr_taken: &HashSet<LocalId>,
) -> Place {
    if let Some(id) = trackable(place, addr_taken) {
        if let Some(&alias) = copies.get(&id) {
            if alias.ty == place.ty {
                return alias;
            }
        }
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
    addr_taken: &HashSet<LocalId>,
) -> Option<ConstVal> {
    trackable(place, addr_taken).and_then(|id| consts.get(&id).copied())
}

fn optimize_block(bb: &mut BasicBlock, addr_taken: &HashSet<LocalId>, ranges: &[(i64, i64)]) {
    let mut consts: HashMap<LocalId, ConstVal> = HashMap::new();
    let mut copies: HashMap<LocalId, Place> = HashMap::new();
    let mut out = Vec::with_capacity(bb.stmts.len());

    for mut stmt in std::mem::take(&mut bb.stmts) {
        if matches!(stmt, MirStmt::AsmBlock { .. }) {
            consts.clear();
            copies.clear();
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
            | MirStmt::BoundsCheck { index: src, .. } => {
                *src = resolve_place(*src, &copies, addr_taken);
            }
            MirStmt::Binary { lhs, rhs, .. } | MirStmt::Cmp3 { lhs, rhs, .. } => {
                *lhs = resolve_place(*lhs, &copies, addr_taken);
                *rhs = resolve_place(*rhs, &copies, addr_taken);
            }
            MirStmt::Call { args, .. } => {
                for arg in args {
                    if let CallArg::ByValue(p) = arg {
                        *p = resolve_place(*p, &copies, addr_taken);
                    }
                }
            }
            MirStmt::IfaceCall { args, .. } => {
                for arg in args {
                    if let CallArg::ByValue(p) = arg {
                        *p = resolve_place(*p, &copies, addr_taken);
                    }
                }
            }
            _ => {}
        }

        // Fold known constants & algebraic identities cleanly.
        let replacement = match &stmt {
            MirStmt::Copy { dst, src } => {
                if dst == src {
                    continue;
                }
                get_const(*src, &consts, addr_taken)
                    .filter(|_| trackable(*dst, addr_taken).is_some())
                    .map(|c| c.to_stmt(*dst))
            }
            MirStmt::Unary { dst, op, src } => get_const(*src, &consts, addr_taken)
                .and_then(|v| eval_unary(*op, v))
                .filter(|c| match c {
                    ConstVal::Int(_, ty) => *ty == dst.ty,
                    ConstVal::Bool(_) => dst.ty == Type::Bool,
                    ConstVal::Trit(_) => dst.ty == Type::Trit,
                })
                .map(|c| c.to_stmt(*dst)),
            MirStmt::Binary { dst, op, lhs, rhs } => {
                let lc = get_const(*lhs, &consts, addr_taken);
                let rc = get_const(*rhs, &consts, addr_taken);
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
                        | (BinaryOp::Mul, _, Some(ConstVal::Int(0, _))) => {
                            Some(MirStmt::ConstInt {
                                dst: *dst,
                                value: 0,
                            })
                        }
                        _ => None,
                    }
                } else {
                    None
                }
            }
            MirStmt::WidenInt { dst, src } => {
                if let Some(ConstVal::Int(v, _)) = get_const(*src, &consts, addr_taken) {
                    int_width(dst.ty).map(|_| MirStmt::ConstInt {
                        dst: *dst,
                        value: v,
                    })
                } else {
                    None
                }
            }
            MirStmt::BoolToTrit { dst, src } => {
                if let Some(ConstVal::Bool(b)) = get_const(*src, &consts, addr_taken) {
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
                        get_const(*lhs, &consts, addr_taken),
                        get_const(*rhs, &consts, addr_taken),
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
        };
        if let Some(folded) = replacement {
            stmt = folded;
        }
        if let MirStmt::Copy { dst, src } = stmt {
            if dst == src {
                continue;
            }
        }

        // Update tracked constants & copies after computing statement effects.
        invalidate_written_places(&stmt, &mut consts, &mut copies, ranges);
        match &stmt {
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
                {
                    if dst.ty == src.ty {
                        copies.insert(dst_id, *src);
                    }
                }
            }
            _ => {}
        }

        out.push(stmt);
    }

    match &mut bb.term {
        MirTerm::BranchBool {
            cond,
            true_bb,
            false_bb,
        } => {
            *cond = resolve_place(*cond, &copies, addr_taken);
            if let Some(ConstVal::Bool(b)) = get_const(*cond, &consts, addr_taken) {
                bb.term = MirTerm::Goto(if b { *true_bb } else { *false_bb });
            }
        }
        MirTerm::BranchTrit {
            scrutinee,
            neg_bb,
            zero_bb,
            pos_bb,
        } => {
            *scrutinee = resolve_place(*scrutinee, &copies, addr_taken);
            if let Some(ConstVal::Trit(t)) = get_const(*scrutinee, &consts, addr_taken) {
                let target = match t {
                    -1 => *neg_bb,
                    0 => *zero_bb,
                    1 => *pos_bb,
                    _ => unreachable!(),
                };
                bb.term = MirTerm::Goto(target);
            }
        }
        MirTerm::Goto(_) | MirTerm::Return => {}
    }

    bb.stmts = out;
}

fn is_pure_removable_write(stmt: &MirStmt) -> Option<Place> {
    match stmt {
        MirStmt::ConstInt { dst, .. }
        | MirStmt::ConstBool { dst, .. }
        | MirStmt::ConstTrit { dst, .. } => Some(*dst),
        MirStmt::Copy { dst, src }
            if !matches!(
                src.root,
                PlaceRoot::IndirectLocal(_) | PlaceRoot::IndirectParam(_) | PlaceRoot::SretPtr
            ) =>
        {
            Some(*dst)
        }
        _ => None,
    }
}

fn eliminate_intra_block_dead_writes(
    bb: &mut BasicBlock,
    addr_taken: &HashSet<LocalId>,
    ranges: &[(i64, i64)],
) {
    // Only safe within the block before any terminator/read; a write overwritten later
    // in the exact same block before any intervening read cannot be observed elsewhere.
    let mut overwritten: HashSet<LocalId> = HashSet::new();
    let mut keep = vec![true; bb.stmts.len()];

    for (idx, stmt) in bb.stmts.iter().enumerate().rev() {
        if matches!(stmt, MirStmt::AsmBlock { .. }) {
            overwritten.clear();
            continue;
        }
        if let Some(dst) = is_pure_removable_write(stmt) {
            if let Some(id) = trackable(dst, addr_taken) {
                if overwritten.contains(&id) {
                    keep[idx] = false;
                    continue;
                }
            }
        }
        let mut self_read = false;
        let pure_dst = is_pure_removable_write(stmt);
        visit_stmt_places(stmt, |p, is_write| {
            // An IndirectLocal place always reads the pointer local, even when written through.
            let read_local = match p.root {
                PlaceRoot::Local(id) if !is_write => Some(id),
                PlaceRoot::IndirectLocal(id) => Some(id),
                _ => None,
            };
            if let Some(rid) = read_local {
                if let Some(dst) = pure_dst {
                    if matches!(dst.root, PlaceRoot::Local(did) if locals_overlap(did, rid, ranges))
                    {
                        self_read = true;
                    }
                }
                overwritten.retain(|&oid| !locals_overlap(oid, rid, ranges));
            }
            // Any read or write to a non-tracked physical location clears overlapping scalar slots
            // (conservative guard for partial field/alias writes).
            if is_write {
                if let PlaceRoot::Local(wid) = p.root {
                    if trackable(p, addr_taken).is_none() {
                        overwritten.retain(|&oid| !locals_overlap(oid, wid, ranges));
                    }
                }
            }
        });
        if !self_read {
            if let Some(dst) = pure_dst {
                if let Some(id) = trackable(dst, addr_taken) {
                    overwritten.insert(id);
                }
            }
        }
        if matches!(
            stmt,
            MirStmt::Call { .. }
                | MirStmt::IfaceCall { .. }
                | MirStmt::CopyDynamic { .. }
                | MirStmt::SysMemMap { .. }
                | MirStmt::SysMemUnmap { .. }
        ) {
            // Calls/syscalls may trap or diverge before the later overwrite executes.
            overwritten.clear();
        }
        if matches!(
            stmt,
            MirStmt::BoundsCheck { .. } | MirStmt::DynamicBoundsCheck { .. }
        ) || matches!(
            stmt,
            MirStmt::Binary {
                op: BinaryOp::Div | BinaryOp::Mod,
                ..
            }
        ) {
            // Trapping statements abort before subsequent writes execute.
            overwritten.clear();
        }
    }

    if keep.iter().any(|&k| !k) {
        let mut iter = keep.into_iter();
        bb.stmts.retain(|_| iter.next().unwrap());
    }
}

fn compact_unreachable_blocks(func: &mut MirFunc) {
    if func.blocks.is_empty() {
        return;
    }
    let mut reachable = vec![false; func.blocks.len()];
    let mut queue = VecDeque::new();
    reachable[0] = true;
    queue.push_back(0usize);
    while let Some(idx) = queue.pop_front() {
        let succs = match &func.blocks[idx].term {
            MirTerm::Goto(t) => vec![t.0],
            MirTerm::BranchBool {
                true_bb, false_bb, ..
            } => vec![true_bb.0, false_bb.0],
            MirTerm::BranchTrit {
                neg_bb,
                zero_bb,
                pos_bb,
                ..
            } => vec![neg_bb.0, zero_bb.0, pos_bb.0],
            MirTerm::Return => Vec::new(),
        };
        for s in succs {
            if !reachable[s] {
                reachable[s] = true;
                queue.push_back(s);
            }
        }
    }
    if reachable.iter().all(|&r| r) {
        return;
    }

    let mut remap = vec![BlockId(0); func.blocks.len()];
    let mut new_blocks = Vec::new();
    for (old_idx, bb) in std::mem::take(&mut func.blocks).into_iter().enumerate() {
        if reachable[old_idx] {
            remap[old_idx] = BlockId(new_blocks.len());
            new_blocks.push(bb);
        }
    }
    for (idx, bb) in new_blocks.iter_mut().enumerate() {
        bb.id = BlockId(idx);
        match &mut bb.term {
            MirTerm::Goto(t) => *t = remap[t.0],
            MirTerm::BranchBool {
                true_bb, false_bb, ..
            } => {
                *true_bb = remap[true_bb.0];
                *false_bb = remap[false_bb.0];
            }
            MirTerm::BranchTrit {
                neg_bb,
                zero_bb,
                pos_bb,
                ..
            } => {
                *neg_bb = remap[neg_bb.0];
                *zero_bb = remap[zero_bb.0];
                *pos_bb = remap[pos_bb.0];
            }
            MirTerm::Return => {}
        }
    }
    func.blocks = new_blocks;
}

fn merge_linear_gotos(func: &mut MirFunc) -> bool {
    let mut merged_any = false;
    loop {
        let mut preds = vec![0usize; func.blocks.len()];
        for bb in &func.blocks {
            match bb.term {
                MirTerm::Goto(t) => preds[t.0] += 1,
                MirTerm::BranchBool {
                    true_bb, false_bb, ..
                } => {
                    preds[true_bb.0] += 1;
                    preds[false_bb.0] += 1;
                }
                MirTerm::BranchTrit {
                    neg_bb,
                    zero_bb,
                    pos_bb,
                    ..
                } => {
                    preds[neg_bb.0] += 1;
                    preds[zero_bb.0] += 1;
                    preds[pos_bb.0] += 1;
                }
                MirTerm::Return => {}
            }
        }
        let mut changed = false;
        for idx in 0..func.blocks.len() {
            let MirTerm::Goto(target) = func.blocks[idx].term else {
                continue;
            };
            if target.0 == 0 || target.0 == idx || preds[target.0] != 1 {
                continue;
            }
            let stmts = std::mem::take(&mut func.blocks[target.0].stmts);
            let term = std::mem::replace(&mut func.blocks[target.0].term, MirTerm::Return);
            func.blocks[idx].stmts.extend(stmts);
            func.blocks[idx].term = term;
            preds[target.0] = 0;
            changed = true;
            merged_any = true;
            break;
        }
        if !changed {
            break;
        }
    }
    merged_any
}

fn visit_stmt_places(stmt: &MirStmt, mut visit: impl FnMut(Place, bool)) {
    match stmt {
        MirStmt::ConstString { dst, .. }
        | MirStmt::ConstInt { dst, .. }
        | MirStmt::ConstTrit { dst, .. }
        | MirStmt::ConstBool { dst, .. }
        | MirStmt::ConstFloat { dst, .. }
        | MirStmt::ZeroRange { dst, .. }
        | MirStmt::VtableAddr { dst, .. }
        | MirStmt::VecFillConstInt { dst, .. }
        | MirStmt::VecFillConstTrit { dst, .. }
        | MirStmt::VecFillConstBool { dst, .. } => visit(*dst, true),
        MirStmt::Copy { dst, src }
        | MirStmt::WidenInt { dst, src }
        | MirStmt::NarrowInt { dst, src }
        | MirStmt::IntToFloat { dst, src }
        | MirStmt::FloatToInt { dst, src }
        | MirStmt::FloatCvt { dst, src }
        | MirStmt::BoolToTrit { dst, src }
        | MirStmt::Unary { dst, src, .. }
        | MirStmt::AddrOf { dst, src }
        | MirStmt::VecRepeatCopy { dst, elem: src, .. }
        | MirStmt::VecUnary { dst, src, .. }
        | MirStmt::VecSum { dst, src, .. } => {
            visit(*src, false);
            visit(*dst, true);
        }
        MirStmt::Cmp3 { dst, lhs, rhs }
        | MirStmt::Binary { dst, lhs, rhs, .. }
        | MirStmt::VecBinary { dst, lhs, rhs, .. }
        | MirStmt::VecDot { dst, lhs, rhs, .. } => {
            visit(*lhs, false);
            visit(*rhs, false);
            visit(*dst, true);
        }
        MirStmt::VecTDot {
            dst,
            int_vec,
            trit_vec,
            ..
        } => {
            visit(*int_vec, false);
            visit(*trit_vec, false);
            visit(*dst, true);
        }
        MirStmt::VecSelect3 {
            dst,
            mask,
            neg,
            zero,
            pos,
            ..
        } => {
            visit(*mask, false);
            visit(*neg, false);
            visit(*zero, false);
            visit(*pos, false);
            visit(*dst, true);
        }
        MirStmt::BoundsCheck { index, .. } => visit(*index, false),
        MirStmt::DynamicBoundsCheck { index, len } => {
            visit(*index, false);
            visit(*len, false);
        }
        MirStmt::IndexAddr {
            dst_ptr,
            base,
            index,
            ..
        } => {
            visit(*base, false);
            visit(*index, false);
            visit(*dst_ptr, true);
        }
        MirStmt::DynamicIndexAddr {
            dst_ptr,
            data_addr,
            index,
            ..
        } => {
            visit(*data_addr, false);
            visit(*index, false);
            visit(*dst_ptr, true);
        }
        MirStmt::PtrOffset {
            dst, ptr, count, ..
        } => {
            visit(*ptr, false);
            visit(*count, false);
            visit(*dst, true);
        }
        MirStmt::ListSum {
            dst,
            data_addr,
            len,
            ..
        } => {
            visit(*data_addr, false);
            visit(*len, false);
            visit(*dst, true);
        }
        MirStmt::CopyDynamic {
            dst_addr,
            src_addr,
            len_trits,
        } => {
            visit(*dst_addr, false);
            visit(*src_addr, false);
            visit(*len_trits, false);
        }
        MirStmt::SysMemMap {
            sys_buf,
            dst_addr,
            dst_status,
            len_trits,
        } => {
            visit(*len_trits, false);
            visit(*sys_buf, true);
            visit(*dst_addr, true);
            visit(*dst_status, true);
        }
        MirStmt::SysMemUnmap {
            sys_buf,
            addr,
            len_trits,
        } => {
            visit(*addr, false);
            visit(*len_trits, false);
            visit(*sys_buf, true);
        }
        MirStmt::AsmBlock {
            parts,
            touched_places,
        } => {
            for part in parts {
                if let MirAsmPart::PlaceAddr(p) | MirAsmPart::IndirectPtrPlace(p) = part {
                    visit(*p, true);
                }
            }
            for &p in touched_places {
                visit(p, true);
            }
        }
        MirStmt::IfaceCall {
            dst,
            receiver,
            args,
            ..
        } => {
            visit(*receiver, false);
            for arg in args {
                match arg {
                    CallArg::ByValue(p) => visit(*p, false),
                    CallArg::ByAddr(p) => visit(*p, true),
                }
            }
            if let Some(d) = dst {
                visit(*d, true);
            }
        }
        MirStmt::Call { dst, args, .. } => {
            for arg in args {
                match arg {
                    CallArg::ByValue(p) => visit(*p, false),
                    CallArg::ByAddr(p) => visit(*p, true),
                }
            }
            if let Some(d) = dst {
                visit(*d, true);
            }
        }
        MirStmt::LifetimeStart(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{compile_to_mir, compile_to_tef};
    use btvm::vm::{ExecState, Vm};

    #[test]
    fn folds_constants_identities_and_unreachable_branches() {
        let src = r#"
            func main() -> i27 {
                val a: i27 = 3 * 4 + 5
                val b: i27 = a - 0
                if true {
                    return b * 1 + 0
                } else {
                    return 1 / 0
                }
            }
        "#;
        let mir = compile_to_mir(src).unwrap();
        let main = &mir.funcs[mir.main_id.0];
        assert_eq!(main.blocks.len(), 1);
        assert!(matches!(main.blocks[0].term, MirTerm::Return));
        let tef = compile_to_tef(src).unwrap();
        let mut vm = Vm::load(&tef).unwrap();
        assert_eq!(vm.run(), ExecState::Halted);
        assert_eq!(vm.exit_code(), Some(17));
    }

    #[test]
    fn preserves_trapping_div_and_asm_barriers() {
        let div_zero = r#"
            func main() -> i27 {
                val x = 10
                val y = x - 10
                return x / y
            }
        "#;
        let tef = compile_to_tef(div_zero).unwrap();
        let mut vm = Vm::load(&tef).unwrap();
        assert_eq!(vm.run(), ExecState::Faulted);

        let asm_src = r#"
            func main() -> i27 {
                var x: i27 = 5
                unsafe {
                    asm { ADD.27 [x], [x], [x], 1 }
                }
                return x + 1
            }
        "#;
        let tef = compile_to_tef(asm_src).unwrap();
        let mut vm = Vm::load(&tef).unwrap();
        assert_eq!(vm.run(), ExecState::Halted);
        assert_eq!(vm.exit_code(), Some(11));
    }

    #[test]
    fn preserves_reused_stack_slots_and_string_from_raw_parts() {
        let src = r#"
            func main() -> i27 {
                val a = "Hello, Tril!"
                val view = unsafe { string.from_raw_parts(a.data_addr(), a.len(), -1) }
                if view != a { return 4 }
                return 0
            }
        "#;
        let tef = compile_to_tef(src).unwrap();
        let mut vm = Vm::load(&tef).unwrap();
        assert_eq!(vm.run(), ExecState::Halted);
        assert_eq!(vm.exit_code(), Some(0));
    }
}
